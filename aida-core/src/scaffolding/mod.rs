// trace:FR-0152,FR-0226 | ai:claude:high
//! AI Project Scaffolding Module
//!
//! Provides functionality to generate AI coding agent integration artifacts:
//! - CLAUDE.md project instructions
//! - AGENTS.md project instructions
//! - .claude/commands/ directory with project-specific slash commands
//! - .claude/skills/ directory with requirements-driven development skills
//! - .agents/skills/ directory with the portable skill pack Codex and
//!   Antigravity read (derived from the Claude skill set; see [`inventory`])
//! - .git/hooks/ directory with traceability validation hooks
//! - Code traceability configuration

/// Render, check, and synchronize the working-tree portable skill pack.
// trace:TASK-1520 | ai:codex
pub mod agent_pack;
mod aida_md;
mod claude_md;
pub mod codex_hooks;
mod codex_md;
pub mod codex_prompts;
mod hooks;
pub mod inventory;
pub mod launch_profile;
mod managed_merge;
pub mod mcp_translate;
pub mod refresh;
mod settings;

// Shared by core and CLI scaffold writers. trace:TASK-3112 | ai:codex
pub fn is_executable_artifact(rel_path: &std::path::Path) -> bool {
    let s = rel_path.to_string_lossy();
    s.starts_with(".git/hooks/")
        || s.starts_with(".claude/hooks/")
        || rel_path.starts_with(codex_hooks::HOOKS_DIR_REL)
        || s.ends_with(".sh")
}

pub use aida_md::{
    aida_md_matches, extract_aida_block, extract_memory_reflex_block, merge_agents_md_aida_block,
    merge_memory_reflex_block, AgentsMdBlockMerge, MemoryReflexBlockMerge,
};
pub use claude_md::{claude_md_has_import, insert_claude_md_import, CLAUDE_AIDA_IMPORT};
// trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
pub use managed_merge::{
    managed_slot_matches, managed_slot_merge, slot_merge, slot_value_matches, slots_for_file,
    SlotChange, SlotChangeKind,
};
pub use settings::{
    is_aida_repository, scaffold_permissions_allow, template_contained_allowed_hosts,
    AIDA_DEV_ALLOW_ENTRIES, CONTAINED_CONFIG_TEMPLATE, REVIEWER_ALLOW_ENTRIES,
};

/// Slot-level diff for ManagedMerge files. Parses both sides as JSON, walks
/// the AIDA-owned slot list, and reports only slots whose parsed sub-value
/// differs. Falls back to a full-text diff if either side fails to parse.
///
/// JSON object key ordering is invisible at the parsed-value level, so this
/// path treats `{"a":1,"b":2}` and `{"b":2,"a":1}` as identical regardless
/// of how they look in serialized form.
/// trace:BUG-1-066 | ai:claude
fn diff_slice_managed_merge(
    path: &Path,
    expected: &str,
    actual: &str,
    slots: &[&str],
) -> DiffSlice {
    let expected_v: serde_json::Value = match serde_json::from_str(expected) {
        Ok(v) => v,
        Err(_) => {
            return DiffSlice::FullDiff {
                expected: expected.to_string(),
                actual: actual.to_string(),
            };
        }
    };
    let actual_v: serde_json::Value = match serde_json::from_str(actual) {
        Ok(v) => v,
        Err(_) => {
            return DiffSlice::FullDiff {
                expected: expected.to_string(),
                actual: actual.to_string(),
            };
        }
    };

    // Find which slots actually differ (by parsed value, not text).
    let mut differing: Vec<&str> = Vec::new();
    for slot in slots {
        // trace:BUG-2395 | ai:claude
        if !managed_merge::managed_slot_matches(
            path,
            slot,
            actual_v.pointer(slot),
            expected_v.pointer(slot),
        ) {
            differing.push(slot);
        }
    }
    if differing.is_empty() {
        return DiffSlice::Match;
    }

    // Render only the affected slots, pretty-printed, on both sides.
    let render = |doc: &serde_json::Value| -> String {
        let mut s = String::new();
        for slot in &differing {
            s.push_str(&format!("slot: {}\n", slot));
            let v = doc
                .pointer(slot)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let pretty =
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| "<unrenderable>".to_string());
            for line in pretty.lines() {
                s.push_str("  ");
                s.push_str(line);
                s.push('\n');
            }
            s.push('\n');
        }
        s
    };

    DiffSlice::SliceDiff {
        expected: render(&expected_v),
        actual: render(&actual_v),
        note: format!(
            "diff scoped to AIDA-managed JSON slots ({} differ; key-ordering noise hidden)",
            differing.len()
        ),
    }
}

/// Result of computing what to diff for a scaffold artifact, given its
/// AIDA-managed scope. trace:FR-1-027 | ai:claude
#[derive(Debug, Clone)]
pub enum DiffSlice {
    /// AIDA-managed portion matches on-disk content — nothing to show.
    Match,
    /// Full content differs — render `expected` vs `actual` as-is.
    FullDiff { expected: String, actual: String },
    /// Only a sub-slice differs (CLAUDE.md presence-check or AGENTS.md
    /// AUTOGEN block). The renderer should diff `expected` vs `actual`,
    /// and the (optional) `note` shown above the diff explains scope.
    SliceDiff {
        expected: String,
        actual: String,
        note: String,
    },
    /// Required marker / line is missing entirely from the on-disk file.
    /// Surfaced as a one-line warning (no diff body) so the user knows
    /// to restore it. trace:FR-1-027 | ai:claude
    MarkerMissing { message: String },
}

/// Compute the diff slice for a scaffold artifact. Three files have AIDA-
/// managed sub-portions; full-content drift on these is mostly noise:
///
/// - `CLAUDE.md` (Seed): only the `@.claude/AIDA.md` import line is AIDA-
///   managed; everything else is user-owned.
/// - `AGENTS.md` (Seed): only the content between AIDA-AUTOGEN markers.
/// - `.claude/settings.json` and `.mcp.json` (ManagedMerge): only the
///   declared JSON Pointer slots from `slots_for_file`. JSON-key-order
///   differences are not drift.
///
/// Existing seeds with no managed portion (README.md) are user-owned and
/// omitted. Other files are diffed whole.
/// trace:FR-1-027 | ai:claude
pub fn aida_managed_diff_slice(path: &Path, expected: &str, actual: &str) -> DiffSlice {
    // trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
    if is_user_owned_seed(path) {
        return DiffSlice::Match;
    }
    // ManagedMerge files (slot-shared JSON): compare only declared slots,
    // ignore user-owned keys and JSON object-key ordering noise.
    // trace:BUG-1-066 | ai:claude
    let slots = managed_merge::slots_for_file(path);
    if !slots.is_empty() {
        return diff_slice_managed_merge(path, expected, actual, slots);
    }

    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    match name {
        "CLAUDE.md" => {
            // CLAUDE.md is mostly user-owned; the only thing AIDA cares
            // about is the `@.claude/AIDA.md` import line and, when present,
            // the marker-guarded memory reflex block.
            // trace:STORY-1094 | ai:codex
            const KEY: &str = "@.claude/AIDA.md";
            if !actual.contains(KEY) {
                return DiffSlice::MarkerMissing {
                    message: format!(
                        "CLAUDE.md does not import `{}`. Add the line to pull in AIDA conventions, or run `aida scaffold upgrade`.",
                        KEY
                    ),
                };
            }
            match (
                extract_memory_reflex_block(actual),
                extract_memory_reflex_block(expected),
            ) {
                (Some(actual_block), Some(expected_block))
                    if !generated_text_matches(actual_block, expected_block) =>
                {
                    DiffSlice::SliceDiff {
                        expected: expected_block.to_string(),
                        actual: actual_block.to_string(),
                        note: "diff scoped to <!-- AIDA-MEMORY-REFLEX-BEGIN --> ... <!-- AIDA-MEMORY-REFLEX-END --> block".to_string(),
                    }
                }
                _ => DiffSlice::Match,
            }
        }
        "AGENTS.md" => {
            // AGENTS.md: compare only what's between AIDA-AUTOGEN markers.
            // If markers are absent on disk, the user opted out — treat as
            // matching (consistent with `seed_matches` in report.rs).
            match extract_aida_block(actual) {
                None => DiffSlice::Match,
                Some(actual_block) => match extract_aida_block(expected) {
                    None => DiffSlice::Match,
                    Some(expected_block) => {
                        if generated_text_matches(actual_block, expected_block) {
                            DiffSlice::Match
                        } else {
                            DiffSlice::SliceDiff {
                                expected: expected_block.to_string(),
                                actual: actual_block.to_string(),
                                note: "diff scoped to <!-- AIDA-AUTOGEN-BEGIN --> ... <!-- AIDA-AUTOGEN-END --> block".to_string(),
                            }
                        }
                    }
                },
            }
        }
        "AIDA.md" => {
            // .claude/AIDA.md's "Claude Code skills" section is gated by
            // generate_skills; an `aida init --no-skills` project drops it,
            // but the status path always regenerates with skills on. Compare
            // tolerant of that section so a clean --no-skills init doesn't
            // report STALE-on-arrival. trace:TASK-125 | ai:claude
            if aida_md_matches(actual, expected) {
                DiffSlice::Match
            } else {
                DiffSlice::FullDiff {
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                }
            }
        }
        _ => {
            if generated_text_matches(actual, expected) {
                DiffSlice::Match
            } else {
                DiffSlice::FullDiff {
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                }
            }
        }
    }
}

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::RequirementsStore;
use crate::templates::TemplateLoader;

/// Current scaffolding version - increment when templates change significantly
pub const SCAFFOLD_VERSION: &str = "2.0.0";

/// BUG-718 guard: never write a scaffold artifact *through* a symlink.
///
/// The AIDA dev repo dogfoods its own templates by making `.claude/skills/*`,
/// `.claude/commands/*`, `.claude/hooks/*`, and `.claude/settings.json`
/// per-file symlinks into `aida-core/templates/` (the source-of-truth
/// masters). `fs::write` follows a symlink and writes the *target*, so a
/// `scaffold apply`/`upgrade` that overwrites a drifted template would
/// silently corrupt the master it was rendered from. Any downstream project
/// that intentionally symlinks a scaffold file into another source of truth
/// has the same exposure.
///
/// Returns `Some(link_target)` when `path` is a symlink (the caller must skip
/// the write and warn), or `None` when `path` is absent or a regular file and
/// is therefore safe to write. Uses `symlink_metadata` so the check does not
/// follow the link.
// trace:BUG-718 | ai:claude
pub fn symlink_target(path: &Path) -> Option<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Some(fs::read_link(path).unwrap_or_else(|_| path.to_path_buf()))
        }
        _ => None,
    }
}

/// Remedy clause appended to every "skipped a symlink" warning.
// trace:BUG-1645 | ai:claude
pub const SYMLINK_SKIP_REMEDY: &str =
    "to let AIDA manage it, replace the link with a real file or directory";

/// The symlink that a write of the scaffold artifact `rel` (on disk at
/// `full_path`) would go through, as `(link, link_target)`: the file itself
/// (BUG-718), or, for a file inside a skill directory, any directory between
/// the project root and the file (`.claude`, the skill pack, the skill
/// directory, a folder-skill subdirectory such as `examples/`), outermost
/// first. A user-owned symlinked skill directory counts as an installed skill
/// (TASK-1503) and is never written through, matching the manifest write that
/// refuses a symlinked pack directory.
///
/// Known gap: for files outside a skill pack (CLAUDE.md, hooks, docs) only
/// the file itself is checked, not its parent directories.
// trace:BUG-1645 | ai:claude
pub fn symlink_blocking_write(
    project_root: &Path,
    rel: &Path,
    full_path: &Path,
) -> Option<(PathBuf, PathBuf)> {
    if refresh::skill_dirs_of(rel).is_some() {
        let mut dir = project_root.to_path_buf();
        let parent = rel.parent()?;
        for comp in parent.components() {
            dir.push(comp);
            if let Some(target) = symlink_target(&dir) {
                return Some((dir, target));
            }
        }
    }
    symlink_target(full_path).map(|target| (full_path.to_path_buf(), target))
}

/// Group the skill artifacts in `artifacts` by pack directory and plan each
/// pack's deliveries (TASK-1503).
// trace:TASK-1503 | ai:claude
pub fn plan_skill_packs(
    project_root: &Path,
    artifacts: &[ScaffoldArtifact],
    mode: refresh::ManifestMode,
) -> Vec<refresh::SkillPackPlan> {
    let mut packs: std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    for artifact in artifacts {
        if let Some((pack, name)) = refresh::skill_in_pack(&artifact.path) {
            packs.entry(pack).or_default().insert(name);
        }
    }
    packs
        .into_iter()
        .map(|(pack, shipped)| refresh::plan_skill_pack(project_root, &pack, shipped, mode))
        .collect()
}

/// After `aida init` / `scaffold apply` / `scaffold upgrade` wrote a
/// preview, record in each skill pack's manifest which skills it now holds
/// (and which delivered ones the user deleted). Returns warnings to print;
/// a failure here never blocks the install, and a pack left without a
/// manifest is later treated as legacy, which creates nothing.
// trace:TASK-1503 | ai:claude
pub fn record_skill_deliveries(project_root: &Path, preview: &ScaffoldPreview) -> Vec<String> {
    let mut warnings = Vec::new();
    for plan in &preview.skill_packs {
        if let Some(w) = &plan.warning {
            warnings.push(w.clone());
            continue;
        }
        if !project_root.join(&plan.pack).is_dir() {
            continue;
        }
        if let Err(e) = plan.record(project_root, &std::collections::BTreeSet::new()) {
            warnings.push(format!(
                "could not record delivered skills in {} ({e})",
                plan.pack.display()
            ));
        }
    }
    warnings
}

/// Records skill deliveries (see [`record_skill_deliveries`]) when dropped,
/// so an install that fails partway still records whatever it wrote instead
/// of stranding the pack without a manifest. Warnings go to stderr.
// trace:TASK-1503 | ai:claude
pub struct SkillDeliveryRecorder<'a> {
    project_root: &'a Path,
    preview: &'a ScaffoldPreview,
    armed: bool,
}

impl<'a> SkillDeliveryRecorder<'a> {
    /// Arm a recorder; `armed = false` (a dry run) records nothing.
    pub fn new(project_root: &'a Path, preview: &'a ScaffoldPreview, armed: bool) -> Self {
        Self {
            project_root,
            preview,
            armed,
        }
    }
}

impl Drop for SkillDeliveryRecorder<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for warning in record_skill_deliveries(self.project_root, self.preview) {
            eprintln!("warning: {warning}");
        }
    }
}

/// Resolve where a scaffold artifact actually lives on disk.
///
/// Git hook artifacts are displayed as `.git/hooks/<name>` because that is the
/// stable project-facing scaffold identity, but linked worktrees and submodules
/// store hooks under Git's resolved admin directory rather than under the
/// `.git` pointer file. Use `git rev-parse --git-path ...` for those paths and
/// fall back to the project-relative path for non-hook artifacts.
// trace:BUG-1094 | ai:codex
pub fn resolve_artifact_path(project_root: &Path, artifact_path: &Path) -> PathBuf {
    let s = artifact_path.to_string_lossy();
    let Some(git_rel) = s.strip_prefix(".git/") else {
        return project_root.join(artifact_path);
    };
    if git_rel != "hooks" && !git_rel.starts_with("hooks/") {
        return project_root.join(artifact_path);
    }

    let output = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", git_rel])
        .current_dir(project_root)
        .output();
    let Ok(output) = output else {
        return project_root.join(artifact_path);
    };
    if !output.status.success() {
        return project_root.join(artifact_path);
    }
    let resolved = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if resolved.is_empty() {
        return project_root.join(artifact_path);
    }
    let resolved_path = PathBuf::from(resolved);
    if resolved_path.is_absolute() {
        resolved_path
    } else {
        project_root.join(resolved_path)
    }
}

/// Normalize CRLF/CR line endings to LF. Scaffold files are written with LF;
/// a Windows checkout (or an editor that rewrote the file) must not read as a
/// user edit just because the newlines changed.
// trace:TASK-1170 | ai:claude
pub fn normalize_lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Compare generated text after applying the same platform-independent
/// newline and trailing-whitespace contract to both inputs.
// trace:BUG-1555 | ai:codex
pub fn generated_text_matches(actual: &str, expected: &str) -> bool {
    normalize_lf(actual).trim_end() == normalize_lf(expected).trim_end()
}

/// Compare generated text after newline normalization while preserving every
/// other byte distinction. Use this for canonical formats whose external-writer
/// contract requires whitespace drift to be repaired rather than tolerated.
// trace:BUG-1555 | ai:codex
pub fn generated_text_matches_exact(actual: &str, expected: &str) -> bool {
    normalize_lf(actual) == normalize_lf(expected)
}

/// Rewrite a FLAT `.claude/skills/<name>.md` artifact path to the directory
/// form `.claude/skills/<name>/SKILL.md`.
///
/// Antigravity CLI 1.2.2 only recognizes skills in directory form
/// (`.claude/skills/<name>/SKILL.md`) — a flat `<name>.md` file directly
/// under `.claude/skills/` is invisible to it, so only the matching
/// `.claude/commands/<name>.md` twin shows up, rendered as an ugly
/// `/source-command-<name>`. Claude Code itself accepts both forms, so
/// normalizing here (the single chokepoint every skill artifact passes
/// through) fixes Antigravity without touching Claude Code behavior.
///
/// The guard is intentionally narrow: only a path whose parent is exactly
/// `.claude/skills` (one segment below it) and which is not already in
/// directory form is rewritten. This leaves untouched:
/// - `.claude/commands/*.md` (twins, not skills)
/// - `.codex/skills/**`, `.antigravity/skills/**` (already dir-form or a
///   different vendor's tree)
/// - `.claude/skills/local/**` (project-owned extensions, STORY-305 —
///   `local/README.md` and any project skill under `local/` pass through
///   as-is; this function is never called with a `<name>.local.md` sibling
///   path either, since AIDA never scaffolds those)
/// - `.claude/skills/<name>/SKILL.md` (already dir-form, e.g. aida-pr)
// trace:BUG-1135 | ai:claude
fn normalize_claude_skill_path(path: &Path) -> PathBuf {
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    if parent != Path::new(".claude/skills") {
        return path.to_path_buf();
    }
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return path.to_path_buf();
    };
    let Some(stem) = file_name.strip_suffix(".md") else {
        return path.to_path_buf();
    };
    if stem.is_empty() {
        return path.to_path_buf();
    }
    PathBuf::from(".claude/skills").join(stem).join("SKILL.md")
}

/// Shipped skill files at their scaffold destinations, including optional skills.
// trace:TASK-3578 | ai:codex
pub fn shipped_claude_skill_paths() -> impl Iterator<Item = PathBuf> {
    use crate::templates::{classify_skill_key, EMBEDDED_TEMPLATES};

    EMBEDDED_TEMPLATES
        .keys()
        .filter_map(|key| classify_skill_key(key))
        .filter(|skill| skill.rel_path.ends_with(".md") && !inventory::is_not_a_skill(skill.name))
        .map(|skill| normalize_claude_skill_path(&Path::new(".claude/skills").join(skill.rel_path)))
}

#[cfg(test)]
mod normalize_claude_skill_path_tests {
    use super::*;

    #[test]
    fn rewrites_flat_skill_to_dir_form() {
        assert_eq!(
            normalize_claude_skill_path(Path::new(".claude/skills/aida-req.md")),
            PathBuf::from(".claude/skills/aida-req/SKILL.md")
        );
    }

    #[test]
    fn leaves_already_dir_form_untouched() {
        assert_eq!(
            normalize_claude_skill_path(Path::new(".claude/skills/aida-pr/SKILL.md")),
            PathBuf::from(".claude/skills/aida-pr/SKILL.md")
        );
    }

    #[test]
    fn leaves_local_extensions_untouched() {
        assert_eq!(
            normalize_claude_skill_path(Path::new(".claude/skills/local/README.md")),
            PathBuf::from(".claude/skills/local/README.md")
        );
        assert_eq!(
            normalize_claude_skill_path(Path::new(".claude/skills/local/my-deploy.md")),
            PathBuf::from(".claude/skills/local/my-deploy.md")
        );
    }

    #[test]
    fn leaves_commands_untouched() {
        assert_eq!(
            normalize_claude_skill_path(Path::new(".claude/commands/aida-req.md")),
            PathBuf::from(".claude/commands/aida-req.md")
        );
    }

    #[test]
    fn leaves_other_vendor_trees_untouched() {
        assert_eq!(
            normalize_claude_skill_path(Path::new(".codex/skills/aida-req.md")),
            PathBuf::from(".codex/skills/aida-req.md")
        );
        assert_eq!(
            normalize_claude_skill_path(Path::new(".antigravity/skills/aida-req/SKILL.md")),
            PathBuf::from(".antigravity/skills/aida-req/SKILL.md")
        );
    }
}

/// Compute a simple checksum for content (first 8 chars of hex-encoded hash)
fn compute_checksum(content: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    format!("{:016x}", hasher.finish())[..8].to_string()
}

/// Generate the AIDA header for a markdown file
fn generate_aida_header(content: &str) -> String {
    let checksum = compute_checksum(content);
    format!(
        "<!-- AIDA Generated: v{} | checksum:{} | DO NOT EDIT DIRECTLY -->\n\
         <!-- To customize: copy this file and modify the copy -->\n\n",
        SCAFFOLD_VERSION, checksum
    )
}

/// Generate the AIDA header for a shell script file
fn generate_aida_header_shell(content: &str) -> String {
    let checksum = compute_checksum(content);
    format!(
        "# AIDA Generated: v{} | checksum:{}\n\
         # To customize: copy this file and modify the copy\n",
        SCAFFOLD_VERSION, checksum
    )
}

/// Wrap raw embedded-template bytes with the appropriate AIDA-Generated
/// header so the result matches what `scaffold apply` would write to disk.
/// Public so callers like `aida scaffold extract` can produce files that
/// round-trip cleanly through `scaffold status` (BUG-1-034).
///
/// Header form depends on file type:
/// - `.json`             → no header (JSON has no comment syntax; an HTML
///   comment breaks parsers like Claude Code's settings reader).
/// - shell scripts (`.sh`) and TOML files → `# AIDA Generated: ...`
///   prepended.
/// - markdown with YAML frontmatter (starts with `---\n` and has a
///   closing `---\n`) → header inserted *after* the frontmatter so YAML
///   parsers still work.
/// - everything else (plain markdown, HTML) → `<!-- ... -->` HTML-comment
///   header at the top.
///
/// trace:BUG-1-034 | ai:claude
pub fn wrap_with_aida_header(path: &std::path::Path, raw_content: &str) -> String {
    // Recognize shell scripts by .sh extension, by living under
    // .git/hooks/ or .claude/hooks/ (extensionless hook files), or by
    // a `#!` shebang at line 1. The shebang must remain line 1 or the
    // OS won't honor it. trace:BUG-21 | ai:claude
    let path_str = path.to_string_lossy();
    let is_shell = path.extension().and_then(|e| e.to_str()) == Some("sh")
        || path_str.starts_with(".git/hooks/")
        || path_str.starts_with(".claude/hooks/")
        // trace:BUG-2395 | ai:claude
        || path_str.starts_with(".codex/hooks/")
        || raw_content.starts_with("#!");
    let is_json = path.extension().and_then(|e| e.to_str()) == Some("json");
    let is_toml = path.extension().and_then(|e| e.to_str()) == Some("toml");

    if is_json {
        raw_content.to_string()
    } else if is_shell || is_toml {
        // The shebang (if present) must remain on line 1 or the OS won't
        // honor it. Inject the AIDA-Generated comment block AFTER the
        // shebang line. trace:BUG-21 | ai:claude
        let header = generate_aida_header_shell(raw_content);
        if raw_content.starts_with("#!") {
            // First line is a shebang; preserve it as-is, inject header after.
            let split = raw_content
                .find('\n')
                .map(|nl| nl + 1)
                .unwrap_or(raw_content.len());
            let (shebang_line, body) = raw_content.split_at(split);
            format!("{}{}{}", shebang_line, header, body)
        } else {
            format!("{}{}", header, raw_content)
        }
    } else if raw_content.starts_with("---\n") {
        // Markdown with YAML frontmatter: insert the AIDA-Generated comment
        // *after* the frontmatter. Two reasons: (1) Codex/agents expect `---`
        // at byte 0 (BUG-375), and (2) Claude Code derives a slash-command's
        // displayed description from its frontmatter `description:` (or, absent
        // that, the first paragraph of the body) — so keeping the marker out of
        // both positions stops the `<!-- AIDA Generated: ... -->` line leaking
        // into the visible command help. The command templates therefore carry
        // a `description:` frontmatter precisely so this marker stays a
        // non-displayed artifact. trace:BUG-580 | ai:claude
        let after_open = 4; // past "---\n"
        if let Some(close_pos) = raw_content[after_open..].find("\n---\n") {
            let fm_end = after_open + close_pos + 5; // past "\n---\n"
            let (frontmatter, body) = raw_content.split_at(fm_end);
            format!("{}{}{}", frontmatter, generate_aida_header(body), body)
        } else {
            format!("{}{}", generate_aida_header(raw_content), raw_content)
        }
    } else {
        format!("{}{}", generate_aida_header(raw_content), raw_content)
    }
}

/// Compute the checksum that `wrap_with_aida_header` would have stored in
/// the AIDA header for `expected_content`. Mirrors the frontmatter-aware
/// scope rule used at write time so `check_file_status` compares apples to
/// apples — at write we hash the post-frontmatter body, at read we must
/// hash the same thing. Without this, every YAML-frontmatter file (skills,
/// commands) reports `Modified` even when byte-identical on disk.
/// trace:BUG-29 | ai:claude
fn checksum_for_stored_header(expected_content: &str) -> String {
    if expected_content.starts_with("---\n") {
        let after_open = 4;
        if let Some(close_pos) = expected_content[after_open..].find("\n---\n") {
            let fm_end = after_open + close_pos + 5;
            return compute_checksum(&expected_content[fm_end..]);
        }
    }
    compute_checksum(expected_content)
}

/// Find the AIDA header line in file content, skipping YAML frontmatter if present
fn find_aida_header_line(content: &str) -> Option<&str> {
    // If content starts with YAML frontmatter, skip past it
    if content.starts_with("---\n") || content.starts_with("---\r\n") {
        // Find the closing --- after the opening one
        let after_open = if content.starts_with("---\r\n") { 5 } else { 4 };
        if let Some(close_pos) = content[after_open..].find("\n---") {
            let after_close = after_open + close_pos + 4; // past "\n---"
                                                          // Skip the newline after closing ---
            let rest = content[after_close..]
                .trim_start_matches('\r')
                .trim_start_matches('\n');
            return rest.lines().next();
        }
    }

    // A shell script keeps its `#!` shebang on line 1 and the writer puts the
    // header right after it (`wrap_with_aida_header`), so read it there too.
    // Without this every shebang handler reads as NoHeader drift.
    // trace:BUG-2395 | ai:claude
    let mut lines = content.lines();
    let first = lines.next();
    if first.is_some_and(|line| line.starts_with("#!")) {
        return lines.next();
    }

    // No frontmatter - header should be on the first line
    first
}

/// Parse an existing file to determine its status relative to expected content
fn check_file_status(file_path: &PathBuf, expected_content: &str) -> FileStatus {
    let content = match fs::read_to_string(file_path) {
        Ok(c) => c,
        Err(_) => return FileStatus::New,
    };

    // JSON files are headerless (JSON has no comment syntax). Compare by
    // raw content equality. trace:EPIC-1-001 | ai:claude
    if file_path.extension().and_then(|e| e.to_str()) == Some("json") {
        if generated_text_matches(&content, expected_content) {
            return FileStatus::Unmodified;
        }
        return FileStatus::Modified {
            expected_checksum: compute_checksum(expected_content),
            actual_checksum: compute_checksum(&content),
        };
    }

    // Try to parse AIDA header (markdown format)
    // Format: <!-- AIDA Generated: v{version} | checksum:{hash} | DO NOT EDIT DIRECTLY -->
    let md_header_pattern = regex::Regex::new(
        r"^<!-- AIDA Generated: v([0-9.]+) \| checksum:([a-f0-9]+) \| DO NOT EDIT DIRECTLY -->",
    )
    .unwrap();

    // Try to parse AIDA header (shell format)
    // Format: # AIDA Generated: v{version} | checksum:{hash}
    let shell_header_pattern =
        regex::Regex::new(r"^# AIDA Generated: v([0-9.]+) \| checksum:([a-f0-9]+)").unwrap();

    // Find the header line, skipping frontmatter if present
    let header_line = find_aida_header_line(&content).unwrap_or("");

    // Check markdown header
    if let Some(caps) = md_header_pattern.captures(header_line) {
        let file_version = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let stored_checksum = caps.get(2).map(|m| m.as_str()).unwrap_or("");

        // Check version first
        if file_version != SCAFFOLD_VERSION {
            return FileStatus::OlderVersion {
                file_version: file_version.to_string(),
            };
        }

        // Compute checksum of the expected content using the same scope
        // (post-frontmatter body when applicable) the writer used. Without
        // this, every YAML-frontmatter file reports false Modified.
        // trace:BUG-29 | ai:claude
        let expected_checksum = checksum_for_stored_header(expected_content);

        if stored_checksum == expected_checksum {
            return FileStatus::Unmodified;
        } else {
            return FileStatus::Modified {
                expected_checksum,
                actual_checksum: stored_checksum.to_string(),
            };
        }
    }

    // Check shell header
    if let Some(caps) = shell_header_pattern.captures(header_line) {
        let file_version = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let stored_checksum = caps.get(2).map(|m| m.as_str()).unwrap_or("");

        // Check version first
        if file_version != SCAFFOLD_VERSION {
            return FileStatus::OlderVersion {
                file_version: file_version.to_string(),
            };
        }

        // Shell scripts don't have YAML frontmatter, so checksum_for_stored_header
        // collapses to compute_checksum(expected_content) — matching the writer.
        let expected_checksum = checksum_for_stored_header(expected_content);

        if stored_checksum == expected_checksum {
            return FileStatus::Unmodified;
        } else {
            return FileStatus::Modified {
                expected_checksum,
                actual_checksum: stored_checksum.to_string(),
            };
        }
    }

    // No AIDA header found - file exists but wasn't generated by AIDA
    FileStatus::NoHeader
}

/// Status of an existing scaffolded file
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatus {
    /// File doesn't exist yet
    New,
    /// File exists and matches expected checksum (safe to overwrite)
    Unmodified,
    /// File exists but checksum differs (user modified)
    Modified {
        expected_checksum: String,
        actual_checksum: String,
    },
    /// File exists but has no AIDA header (unknown origin)
    NoHeader,
    /// File exists with older version (can be upgraded)
    OlderVersion { file_version: String },
}

/// Configuration for what scaffolding artifacts to generate
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScaffoldConfig {
    /// Generate a root README.md starter document. Seed-class: project-owned
    /// after init, skipped when present unless --force.
    // trace:STORY-827 | ai:codex
    pub generate_readme_md: bool,
    /// Generate CLAUDE.md project instructions
    pub generate_claude_md: bool,
    /// Generate CLAUDE.local.md — per-machine, gitignored companion to
    /// CLAUDE.md. Scaffolded with a two-section template (project
    /// review feedback + personal habits to correct). Never overwrites
    /// an existing CLAUDE.local.md. trace:TASK-572 | ai:claude
    pub generate_claude_local_md: bool,
    /// Generate AGENTS.md project instructions for Codex-compatible agents
    pub generate_agents_md: bool,
    /// Generate .claude/commands/ directory with slash commands
    pub generate_commands: bool,
    /// Generate .claude/skills/ directory with skills
    pub generate_skills: bool,
    /// Codex is selected: write the portable `.agents/skills/` pack, and keep
    /// an existing legacy `.codex/skills/` pack level with it.
    // trace:BUG-1639 | ai:claude
    pub generate_codex_skills: bool,
    /// Generate .codex/config.toml registering AIDA's MCP server with Codex
    /// CLI. This is opt-in for CLI-capable agents; the token-efficient
    /// CLI/TOON lane is the default.
    // trace:TASK-0424 STORY-1129 | ai:claude,codex
    pub generate_codex_config: bool,
    /// Antigravity is selected: write the portable `.agents/skills/` pack,
    /// and keep an existing legacy `.antigravity/skills/` pack level with it.
    // trace:TASK-457 | ai:claude
    // trace:BUG-1639 | ai:claude
    pub generate_antigravity_skills: bool,
    /// Generate .mcp.json for Claude Code MCP server discovery. Opt-in for
    /// CLI-capable agents via `aida init --with-mcp`.
    // trace:STORY-807 STORY-1129 | ai:codex
    pub generate_mcp_json: bool,
    /// Include aida-req skill for requirement creation
    pub include_aida_req_skill: bool,
    /// Include aida-plan skill for implementation planning
    pub include_aida_plan_skill: bool,
    /// Include aida-implement skill for requirement implementation
    pub include_aida_implement_skill: bool,
    /// Include aida-capture skill for session review
    pub include_aida_capture_skill: bool,
    /// Include aida-learn skill for capturing durable rules and lessons
    // trace:STORY-1093 | ai:codex
    pub include_aida_learn_skill: bool,
    /// Include the slim memory-lane query skill.
    // trace:STORY-1094 | ai:codex
    pub include_aida_memory_query_skill: bool,
    /// Include the slim memory-lane capture-as-you-go skill.
    // trace:STORY-1094 | ai:codex
    pub include_aida_memory_capture_skill: bool,
    /// Include aida-docs skill for documentation management
    pub include_aida_docs_skill: bool,
    /// Include aida-docs-review skill for exhaustive documentation quality review
    pub include_aida_docs_review_skill: bool,
    /// Include aida-release skill for release management
    pub include_aida_release_skill: bool,
    /// Include aida-evaluate skill for requirement quality evaluation
    pub include_aida_evaluate_skill: bool,
    /// Include aida-commit skill for commit with requirement linking
    pub include_aida_commit_skill: bool,
    /// Include aida-sync skill for template synchronization
    pub include_aida_sync_skill: bool,
    /// Include aida-test skill for test generation linked to requirements
    pub include_aida_test_skill: bool,
    /// Include aida-review skill for code review against specs
    pub include_aida_review_skill: bool,
    /// Include aida-onboard skill for project onboarding
    pub include_aida_onboard_skill: bool,
    /// Include aida-sprint skill for sprint planning
    pub include_aida_sprint_skill: bool,
    /// Include aida-search skill for unified search
    pub include_aida_search_skill: bool,
    /// Include aida-standup skill for daily standup generation
    pub include_aida_standup_skill: bool,
    /// Include aida-import-plan skill for importing saved planner output
    pub include_aida_import_plan_skill: bool,
    /// Include aida-digest skill for advisor-curated narrative work reports.
    /// trace:STORY-252
    pub include_aida_digest_skill: bool,
    /// Include aida-backlog-groom skill for curating Approved work onto the
    /// queue with risk + conflict heuristics. trace:STORY-444
    pub include_aida_backlog_groom_skill: bool,
    /// Include the vendor-neutral aida-orchestrate skill in the portable
    /// packs. The Claude pack keeps its own subagent-tool version.
    // trace:STORY-1475 | ai:claude
    pub include_aida_orchestrate_skill: bool,
    /// Generate git hooks for traceability validation
    pub generate_git_hooks: bool,
    /// Include commit-msg hook for AI attribution validation
    pub include_commit_msg_hook: bool,
    /// Include pre-commit hook for trace comment validation
    pub include_pre_commit_hook: bool,
    // trace:TASK-917
    /// Include the post-commit hook that DIRECTLY detects a `git commit
    /// --no-verify` bypass (the pre-commit hook was skipped) and records it to
    /// the field-study rule-violation log. Default true; observe-only and inert
    /// unless `AIDA_FIELD_STUDY=1`.
    pub include_post_commit_hook: bool,
    /// Include prepare-commit-msg hook that pins the orphan-store HEAD
    /// SHA into every code commit's `Aida-Store:` trailer. Default true
    /// — enables `aida store status` time-travel semantics.
    /// trace:EPIC-21 | ai:claude
    pub include_store_pair_hook: bool,
    /// Generate Claude Code hooks for AIDA integration
    pub generate_claude_code_hooks: bool,
    /// Include commit validation hook (PreToolUse)
    pub include_validate_commit_hook: bool,
    /// Include commit tracking hook (PostToolUse)
    pub include_track_commits_hook: bool,
    /// Include role-context hook (SessionStart) — surfaces `(role:<name>)`
    /// state to Claude when a session starts. The hook itself is a no-op
    /// when AIDA_SESSION_ROLE is unset, so it's safe even for users who
    /// don't run roles. trace:TASK-20 | ai:claude
    pub include_role_context_hook: bool,
    /// Include git-guardrails hook (PreToolUse) — blocks risky git commands
    /// like `push --force` to main without explicit confirmation.
    /// trace:TASK-27 | ai:claude
    pub include_git_guardrails_hook: bool,
    /// Include the cargo time-budget hook (PreToolUse on Bash) — warns, never
    /// blocks, when cargo or make is wrapped in an outer `timeout <N>`, and
    /// suggests `AIDA_CARGO_TIMEOUT=<N>` plus background mode instead.
    // trace:STORY-1854 | ai:claude
    pub include_cargo_timeout_hook: bool,
    /// Include advisor-code-guard hook (PreToolUse on Write|Edit|MultiEdit) —
    /// soft-blocks the first code edit in an advisor session, routing to
    /// switch-role / route-work / solo. Makes the advisor=specs-not-code
    /// boundary a tripwire instead of fine print. trace:STORY-670 | ai:claude
    pub include_advisor_code_guard_hook: bool,
    /// Include the pending-approval marker hooks — Notification
    /// (`permission_prompt`) writes the marker, UserPromptSubmit +
    /// PostToolUse clear it — so `aida ps` / `aida awaiting` can say a seat
    /// is BLOCKED on the human right now instead of guessing from a
    /// time/process heuristic.
    // trace:TASK-1454 trace:TASK-1461 | ai:claude
    pub include_pending_approval_hooks: bool,
    /// Custom project type for specialized scaffolding
    pub project_type: ProjectType,
    /// Tech stack hints for context generation
    pub tech_stack: Vec<String>,
}

impl Default for ScaffoldConfig {
    fn default() -> Self {
        Self {
            generate_readme_md: true,
            generate_claude_md: true,
            // trace:TASK-572 | ai:claude
            generate_claude_local_md: true,
            generate_agents_md: true,
            generate_commands: true,
            generate_skills: true,
            generate_codex_skills: true,
            // trace:TASK-0424 STORY-1129 | ai:claude,codex
            generate_codex_config: false,
            // trace:TASK-457 | ai:claude
            generate_antigravity_skills: true,
            generate_mcp_json: false,
            include_aida_req_skill: true,
            include_aida_plan_skill: true,
            include_aida_implement_skill: true,
            include_aida_capture_skill: true,
            include_aida_learn_skill: true,
            include_aida_memory_query_skill: true,
            include_aida_memory_capture_skill: true,
            include_aida_docs_skill: true,
            include_aida_docs_review_skill: true,
            include_aida_release_skill: true,
            include_aida_evaluate_skill: true,
            include_aida_commit_skill: true,
            include_aida_sync_skill: true,
            include_aida_test_skill: true,
            include_aida_review_skill: true,
            include_aida_onboard_skill: true,
            include_aida_sprint_skill: true,
            include_aida_search_skill: true,
            include_aida_standup_skill: true,
            include_aida_import_plan_skill: true,
            // trace:STORY-252
            include_aida_digest_skill: true,
            // trace:STORY-444
            include_aida_backlog_groom_skill: true,
            // trace:STORY-1475 | ai:claude
            include_aida_orchestrate_skill: true,
            generate_git_hooks: true,
            include_commit_msg_hook: true,
            include_pre_commit_hook: true,  // Enabled by default
            include_post_commit_hook: true, // TASK-917: direct --no-verify detection
            include_store_pair_hook: true,
            generate_claude_code_hooks: true,
            include_validate_commit_hook: true,
            include_track_commits_hook: true,
            include_role_context_hook: true,
            include_git_guardrails_hook: true,
            include_cargo_timeout_hook: true,
            include_advisor_code_guard_hook: true,
            include_pending_approval_hooks: true,
            project_type: ProjectType::Generic,
            tech_stack: Vec::new(),
        }
    }
}

/// Project type for specialized scaffolding
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ProjectType {
    #[default]
    Generic,
    Rust,
    Python,
    TypeScript,
    Web,
    Api,
    Cli,
}

impl ProjectType {
    /// Get all project types for UI selection
    pub fn all() -> &'static [ProjectType] {
        &[
            ProjectType::Generic,
            ProjectType::Rust,
            ProjectType::Python,
            ProjectType::TypeScript,
            ProjectType::Web,
            ProjectType::Api,
            ProjectType::Cli,
        ]
    }

    /// Get display label for the project type
    pub fn label(&self) -> &'static str {
        match self {
            ProjectType::Generic => "Generic",
            ProjectType::Rust => "Rust",
            ProjectType::Python => "Python",
            ProjectType::TypeScript => "TypeScript",
            ProjectType::Web => "Web Application",
            ProjectType::Api => "API/Backend",
            ProjectType::Cli => "CLI Tool",
        }
    }
}

/// Ownership category for a scaffolded file. Determines per-file upgrade
/// semantics for `aida scaffold upgrade` — the design rationale is
/// `docs/plans/2026-05-04-scaffold-categorization.md` (SPIKE-1-029).
///
/// trace:FR-1-028 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCategory {
    /// Pure embedded tooling (skills, commands, hooks, .claude/AIDA.md).
    /// AIDA owns these; drift = stale on-disk copy. `upgrade` overwrites
    /// without prompting.
    Template,
    /// Scaffolded once at `init`, then user-owned (README.md, CLAUDE.md,
    /// AGENTS.md). Existing content is left alone except for managed portions.
    /// AGENTS.md is special-cased: a delimited AIDA-AUTOGEN block inside
    /// the seed file IS auto-upgraded (see FR-1-035 + report.rs).
    Seed,
    /// Slot-shared (settings.json, .mcp.json). AIDA owns specific JSONPath
    /// slots, user owns the rest. v1 of `upgrade` treats this like Seed
    /// (don't touch existing files); slot-merge semantics are deferred
    /// — see SPIKE-1-029 §Q3 for the design.
    ManagedMerge,
}

impl FileCategory {
    /// Path-based categorization. Hard-coded today; the spike's
    /// `manifest.toml` design (Q2) is the long-term home but adding it
    /// would dwarf the actual upgrade-behavior work for v1.
    /// trace:FR-1-028 | ai:claude
    pub fn from_path(path: &Path) -> FileCategory {
        let s = path.to_string_lossy();
        // ManagedMerge: JSON config files where AIDA + user share keys.
        // settings.local.json is the per-user, gitignored MCP-trust override
        // (AIDA owns /enabledMcpjsonServers). trace:BUG-484
        // `.codex/hooks.json` is entry-owned: AIDA owns its own hook entries
        // inside each event, the user owns the rest. trace:BUG-2395 | ai:claude
        if s == ".claude/settings.json"
            || s == ".mcp.json"
            || s == ".claude/settings.local.json"
            || s == codex_hooks::HOOKS_JSON_REL
        {
            return FileCategory::ManagedMerge;
        }
        // Seed: top-level project docs the user is expected to tailor.
        if s == "README.md" || s == "CLAUDE.md" || s == "AGENTS.md" {
            return FileCategory::Seed;
        }
        // Everything else under templates/ control surfaces is Template.
        // That's `.claude/AIDA.md`, all `.claude/skills/*`, `.claude/commands/*`,
        // `.claude/hooks/*`, `.agents/skills/aida-*/**` (and a legacy
        // `.codex/skills/**` or `.antigravity/skills/**`), and the git
        // commit-msg hook.
        FileCategory::Template
    }

    pub fn label(self) -> &'static str {
        match self {
            FileCategory::Template => "template",
            FileCategory::Seed => "seed",
            FileCategory::ManagedMerge => "managed-merge",
        }
    }
}

/// A seed whose existing contents contain no AIDA-managed portion.
/// Missing seeds still need creation; CLAUDE.md and AGENTS.md retain their
/// import/managed-block checks. Nested README files remain template-owned.
// trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
pub fn is_user_owned_seed(path: &Path) -> bool {
    FileCategory::from_path(path) == FileCategory::Seed
        && !matches!(path.to_str(), Some("CLAUDE.md" | "AGENTS.md"))
}

/// Represents a scaffolding artifact to be generated
#[derive(Debug, Clone)]
pub struct ScaffoldArtifact {
    /// Relative path from project root
    pub path: PathBuf,
    /// Content of the artifact (with AIDA header)
    pub content: String,
    /// Description of what this artifact does
    pub description: String,
    /// Whether the file already exists
    pub exists: bool,
    /// Status of existing file (if any)
    pub file_status: FileStatus,
}

impl ScaffoldArtifact {
    /// Ownership category for this file (Template / Seed / ManagedMerge).
    /// Drives `aida scaffold upgrade`'s per-file strategy.
    /// trace:FR-1-028 | ai:claude
    pub fn category(&self) -> FileCategory {
        FileCategory::from_path(&self.path)
    }
}

/// Result of scaffolding preview
#[derive(Debug, Clone)]
pub struct ScaffoldPreview {
    /// Artifacts to be generated
    pub artifacts: Vec<ScaffoldArtifact>,
    /// Files that would be overwritten
    pub overwrites: Vec<PathBuf>,
    /// New files that would be created
    pub new_files: Vec<PathBuf>,
    /// Directories that would be created
    pub new_dirs: Vec<PathBuf>,
    /// Files that have been modified by user (need confirmation to overwrite)
    pub modified_files: Vec<PathBuf>,
    /// Files with older AIDA versions (safe to upgrade)
    pub upgradeable_files: Vec<PathBuf>,
    /// Per skill-pack delivery plans. Skills a plan withholds (delivered
    /// then deleted, or unknowable in a legacy pack) are already filtered
    /// out of `artifacts` / `new_files`, so no writer can resurrect them.
    // trace:TASK-1503 | ai:claude
    pub skill_packs: Vec<refresh::SkillPackPlan>,
}

/// Options for applying scaffolding
#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    /// Force overwrite of modified files (ignores user modifications)
    pub force: bool,
}

/// Scaffolding generator
pub struct Scaffolder {
    /// Project root directory
    project_root: PathBuf,
    /// Scaffolding configuration
    config: ScaffoldConfig,
    /// Database path (to determine backend type)
    database_path: Option<PathBuf>,
    /// Template loader for external/embedded templates (used for customization fallback chain)
    #[allow(dead_code)]
    template_loader: TemplateLoader,
}

impl Scaffolder {
    /// Create a new scaffolder for the given project directory
    pub fn new(project_root: PathBuf, config: ScaffoldConfig) -> Self {
        let template_loader = TemplateLoader::with_project_root(&project_root);
        Self {
            project_root,
            config,
            database_path: None,
            template_loader,
        }
    }

    /// Create a new scaffolder with database path for backend-aware scaffolding
    pub fn with_database(
        project_root: PathBuf,
        config: ScaffoldConfig,
        database_path: PathBuf,
    ) -> Self {
        let template_loader = TemplateLoader::with_project_root(&project_root);
        Self {
            project_root,
            config,
            database_path: Some(database_path),
            template_loader,
        }
    }

    /// Check if the database is SQLite based on path extension
    fn is_sqlite_database(&self) -> bool {
        self.database_path
            .as_ref()
            .map(|p| p.extension().map(|e| e == "db").unwrap_or(false))
            .unwrap_or(false)
    }

    /// Get the database filename for display
    fn database_filename(&self) -> String {
        self.database_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "requirements.yaml".to_string())
    }

    /// Generate the seed root README.md. This is intentionally small and
    /// project-owned after init, matching CLAUDE.md/AGENTS.md seed semantics.
    // trace:STORY-827 | ai:codex
    fn generate_readme_md(&self, store: &RequirementsStore) -> String {
        let name = if !store.title.trim().is_empty() {
            store.title.trim().to_string()
        } else if !store.name.trim().is_empty() {
            store.name.trim().to_string()
        } else {
            self.project_root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "Project".to_string())
        };
        let quickstart = if self.project_root.join("Cargo.toml").exists() {
            "cargo run"
        } else if self.project_root.join("pyproject.toml").exists() {
            "uv run"
        } else if self.project_root.join("package.json").exists() {
            "npm start"
        } else {
            "Add your project-specific setup and run commands here."
        };

        format!(
            r#"# {name}

One-line project description.

## Quickstart

```bash
{quickstart}
```

## Requirements

Requirements are tracked with AIDA:

```bash
aida list
aida show <SPEC-ID>
```
"#
        )
    }

    /// Load a template from external sources or embedded, with fallback chain
    #[allow(dead_code)]
    fn load_template(&mut self, key: &str) -> Option<String> {
        self.template_loader.load(key)
    }

    /// Helper to create an artifact with version/checksum header and file status checking
    fn create_artifact(
        &self,
        path: PathBuf,
        raw_content: String,
        description: String,
        is_shell: bool,
    ) -> ScaffoldArtifact {
        // BUG-1135: a flat `.claude/skills/<name>.md` artifact is rewritten
        // to the directory form `.claude/skills/<name>/SKILL.md` here, the
        // single chokepoint every skill artifact passes through, so
        // Antigravity (which only recognizes the directory form) can see it.
        // `apply()` create_dir_all's each artifact's parent, so the per-skill
        // directory is created automatically.
        let path = normalize_claude_skill_path(&path);
        let full_path = resolve_artifact_path(&self.project_root, &path);
        let exists = full_path.exists();

        // Check file status against the raw content (what we're comparing against)
        let file_status = if exists {
            check_file_status(&full_path, &raw_content)
        } else {
            FileStatus::New
        };

        // Wrap with the appropriate AIDA-Generated header. The same helper
        // is used by `aida scaffold extract` so the two paths can't drift
        // apart again (BUG-1-034). The `is_shell` parameter is now ignored
        // here — wrap_with_aida_header derives it from the file extension.
        // trace:BUG-1-034 | ai:claude
        let _ = is_shell; // silence unused-arg warning; semantic is in helper
        let content = wrap_with_aida_header(&path, &raw_content);

        ScaffoldArtifact {
            path,
            content,
            description,
            exists,
            file_status,
        }
    }

    /// The preview a scaffold WRITER works from: every path that puts
    /// scaffold files on disk (apply, upgrade, refresh, profile enable)
    /// takes its artifacts from here, so the adopted-worktree refusal is
    /// shared rather than repeated per writer. Read-only callers
    /// (preview, status, diff) keep using [`Scaffolder::preview`].
    // trace:STORY-1741 | ai:claude
    pub fn preview_for_write(
        &mut self,
        store: &RequirementsStore,
    ) -> Result<ScaffoldPreview, ScaffoldError> {
        refuse_in_adopted_worktree(&self.project_root)?;
        Ok(self.preview(store))
    }

    /// Generate a preview of what would be scaffolded
    pub fn preview(&mut self, store: &RequirementsStore) -> ScaffoldPreview {
        let mut artifacts = Vec::new();
        let mut overwrites = Vec::new();
        let mut new_files = Vec::new();
        let mut new_dirs = HashSet::new();
        let mut modified_files = Vec::new();
        let mut upgradeable_files = Vec::new();

        // A declaration only: never translated into vendor approval exemptions.
        // trace:STORY-1486 | ai:codex
        let path = PathBuf::from(launch_profile::PROFILE_PATH);
        let artifact = self.create_artifact(
            path.clone(),
            launch_profile::RECIPE.to_string(),
            "Portable agent launch root and Git policy declaration".to_string(),
            false,
        );
        match &artifact.file_status {
            FileStatus::New => new_files.push(path),
            FileStatus::Modified { .. } | FileStatus::NoHeader => {
                modified_files.push(artifact.path.clone())
            }
            FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
            FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
        }
        new_dirs.insert(PathBuf::from(".aida"));
        artifacts.push(artifact);

        // README.md - Seed-class project starter. It is intentionally plain
        // markdown with no AIDA header, like CLAUDE.md/AGENTS.md.
        // trace:STORY-827 | ai:codex
        if self.config.generate_readme_md {
            let path = PathBuf::from("README.md");
            let full_path = self.project_root.join(&path);
            let exists = full_path.exists();
            let content = self.generate_readme_md(store);

            if exists {
                overwrites.push(path.clone());
            } else {
                new_files.push(path.clone());
            }

            artifacts.push(ScaffoldArtifact {
                path,
                content,
                description: "Project README starter".to_string(),
                exists,
                file_status: if exists {
                    FileStatus::NoHeader
                } else {
                    FileStatus::New
                },
            });
        }

        // CLAUDE.md - Note: CLAUDE.md is user-edited, so no AIDA header
        if self.config.generate_claude_md {
            let path = PathBuf::from("CLAUDE.md");
            let full_path = self.project_root.join(&path);
            let exists = full_path.exists();
            let content = self.generate_claude_md(store);

            if exists {
                overwrites.push(path.clone());
            } else {
                new_files.push(path.clone());
            }

            artifacts.push(ScaffoldArtifact {
                path,
                content,
                description: "Project instructions for Claude Code".to_string(),
                exists,
                file_status: if exists {
                    FileStatus::NoHeader
                } else {
                    FileStatus::New
                },
            });
        }

        // CLAUDE.local.md — per-machine, gitignored. Two-section starter
        // template (project review feedback + personal habits). NEVER
        // overwrites an existing file — it's personal notes accumulated
        // over time. Operator can delete to re-scaffold or use --force
        // (the global ScaffoldConfig.force isn't plumbed for this file
        // since the protection is the whole point — personal notes
        // shouldn't be silently overwritten). trace:TASK-572 | ai:claude
        if self.config.generate_claude_local_md {
            let path = PathBuf::from("CLAUDE.local.md");
            let full_path = self.project_root.join(&path);
            let exists = full_path.exists();
            if !exists {
                let content = generate_claude_local_md();
                new_files.push(path.clone());
                artifacts.push(ScaffoldArtifact {
                    path,
                    content,
                    description: "Personal Claude Code notes (gitignored, per-machine)".to_string(),
                    exists: false,
                    file_status: FileStatus::New,
                });
            }
        }

        // AGENTS.md - Note: AGENTS.md is user-edited, so no AIDA header
        if self.config.generate_agents_md {
            let path = PathBuf::from("AGENTS.md");
            let full_path = self.project_root.join(&path);
            let exists = full_path.exists();
            let content = self.generate_agents_md(store);

            if exists {
                overwrites.push(path.clone());
            } else {
                new_files.push(path.clone());
            }

            artifacts.push(ScaffoldArtifact {
                path,
                content,
                description: "Project instructions for Codex-compatible agents".to_string(),
                exists,
                file_status: if exists {
                    FileStatus::NoHeader
                } else {
                    FileStatus::New
                },
            });
        }

        // .aida/reserved-paths.toml — hand-curated project reservations
        // injected into `aida ultraplan` prompts. trace:TASK-517 | ai:codex
        if let Some(body) = crate::templates::EMBEDDED_TEMPLATES.get("reserved-paths.toml") {
            new_dirs.insert(PathBuf::from(".aida"));
            let path = PathBuf::from(".aida/reserved-paths.toml");
            let artifact = self.create_artifact(
                path.clone(),
                body.to_string(),
                "Project reserved namespaces for /ultraplan collision avoidance".to_string(),
                false,
            );
            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }
            artifacts.push(artifact);
        }

        // .aida/agents.toml — commented per-agent launch defaults for
        // `aida agent new`. trace:TASK-557 | ai:codex
        if let Some(body) = crate::templates::EMBEDDED_TEMPLATES.get("agents.toml") {
            new_dirs.insert(PathBuf::from(".aida"));
            let path = PathBuf::from(".aida/agents.toml");
            let artifact = self.create_artifact(
                path.clone(),
                body.to_string(),
                "Per-agent launch defaults for supervised AIDA agents".to_string(),
                false,
            );
            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }
            artifacts.push(artifact);
        }

        // .claude/AIDA.md — single source of truth for AIDA conventions.
        // Imported by CLAUDE.md via `@.claude/AIDA.md`, inlined into
        // AGENTS.md inside AIDA-AUTOGEN delimiters. Template-class:
        // auto-upgrades on `scaffold apply`, AIDA-Generated header
        // attached so drift detection works.
        // trace:FR-1-035 | ai:claude
        if self.config.generate_claude_md {
            new_dirs.insert(PathBuf::from(".claude"));
            let path = PathBuf::from(".claude/AIDA.md");
            let artifact = self.create_artifact(
                path.clone(),
                self.generate_aida_md(store),
                "AIDA conventions (single source of truth, imported by CLAUDE.md)".to_string(),
                false,
            );

            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }
            artifacts.push(artifact);
        }

        // .claude/commands/ directory
        if self.config.generate_commands {
            new_dirs.insert(PathBuf::from(".claude/commands"));

            // Add default commands
            let commands = self.generate_commands(store);
            for (name, content, desc) in commands {
                let path = PathBuf::from(format!(".claude/commands/{}.md", name));
                let artifact = self.create_artifact(path.clone(), content, desc, false);

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }
        }

        // .claude/skills/ directory
        if self.config.generate_skills {
            new_dirs.insert(PathBuf::from(".claude/skills"));

            // Add aida-req skill
            if self.config.include_aida_req_skill {
                let path = PathBuf::from(".claude/skills/aida-req.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_req_skill(),
                    "Skill for adding requirements with AI evaluation".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-plan skill
            if self.config.include_aida_plan_skill {
                let path = PathBuf::from(".claude/skills/aida-plan.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_plan_skill(),
                    "Skill for planning requirement implementation".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-implement skill
            if self.config.include_aida_implement_skill {
                let path = PathBuf::from(".claude/skills/aida-implement.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_implement_skill(),
                    "Skill for implementing requirements with traceability".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-capture skill
            if self.config.include_aida_capture_skill {
                let path = PathBuf::from(".claude/skills/aida-capture.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_capture_skill(),
                    "Skill for capturing missed requirements from session".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-learn skill
            if self.config.include_aida_learn_skill {
                let path = PathBuf::from(".claude/skills/aida-learn.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_learn_skill(),
                    "Skill for capturing durable rules and lessons".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-docs skill
            if self.config.include_aida_docs_skill {
                let path = PathBuf::from(".claude/skills/aida-docs.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_docs_skill(),
                    "Skill for documentation management and generation".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-docs-review skill
            if self.config.include_aida_docs_review_skill {
                let path = PathBuf::from(".claude/skills/aida-docs-review.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_docs_review_skill(),
                    "Skill for exhaustive documentation quality review".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-release skill
            if self.config.include_aida_release_skill {
                let path = PathBuf::from(".claude/skills/aida-release.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_release_skill(),
                    "Skill for release management and version bumping".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-evaluate skill
            if self.config.include_aida_evaluate_skill {
                let path = PathBuf::from(".claude/skills/aida-evaluate.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_evaluate_skill(),
                    "Skill for evaluating requirement quality".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-commit skill
            if self.config.include_aida_commit_skill {
                let path = PathBuf::from(".claude/skills/aida-commit.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_commit_skill(),
                    "Skill for committing with requirement linking".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-sync skill
            if self.config.include_aida_sync_skill {
                let path = PathBuf::from(".claude/skills/aida-sync.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_sync_skill(),
                    "Skill for template synchronization".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-test skill
            if self.config.include_aida_test_skill {
                let path = PathBuf::from(".claude/skills/aida-test.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_test_skill(),
                    "Skill for generating tests linked to requirements".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-review skill
            if self.config.include_aida_review_skill {
                let path = PathBuf::from(".claude/skills/aida-review.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_review_skill(),
                    "Skill for reviewing code changes against specs".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-onboard skill
            if self.config.include_aida_onboard_skill {
                let path = PathBuf::from(".claude/skills/aida-onboard.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_onboard_skill(),
                    "Skill for project onboarding".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-sprint skill
            if self.config.include_aida_sprint_skill {
                let path = PathBuf::from(".claude/skills/aida-sprint.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_sprint_skill(),
                    "Skill for sprint planning".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-search skill
            if self.config.include_aida_search_skill {
                let path = PathBuf::from(".claude/skills/aida-search.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_search_skill(),
                    "Skill for unified search across requirements and code".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-standup skill
            if self.config.include_aida_standup_skill {
                let path = PathBuf::from(".claude/skills/aida-standup.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_standup_skill(),
                    "Skill for daily standup generation".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-import-plan skill. trace:TASK-114 | ai:claude
            if self.config.include_aida_import_plan_skill {
                let path = PathBuf::from(".claude/skills/aida-import-plan.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_import_plan_skill(),
                    "Skill for importing saved planner output files into AIDA".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-digest skill. trace:STORY-252
            if self.config.include_aida_digest_skill {
                let path = PathBuf::from(".claude/skills/aida-digest.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_digest_skill(),
                    "Skill for curated narrative work digests".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Add aida-backlog-groom skill. trace:STORY-444
            if self.config.include_aida_backlog_groom_skill {
                let path = PathBuf::from(".claude/skills/aida-backlog-groom.md");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_aida_backlog_groom_skill(),
                    "Skill for curating the Approved backlog onto the queue".to_string(),
                    false,
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(artifact.path.clone()),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // .claude/skills/local/README.md — per-project skill extensions
            // (STORY-305). The `local/` directory hosts project-owned skills
            // AIDA never manages; sibling `<skill>.local.md` files extend a
            // stock skill via append-merge. Both survive `aida scaffold
            // apply` and `make sync-templates` because neither path enters
            // `local/` and no stock skill's filename ends in `.local.md`.
            // The README is template-class so its explanation stays
            // canonical across upgrades. trace:STORY-305 | ai:claude
            new_dirs.insert(PathBuf::from(".claude/skills/local"));
            let local_readme_path = PathBuf::from(".claude/skills/local/README.md");
            let local_readme_artifact = self.create_artifact(
                local_readme_path.clone(),
                generate_local_skills_readme(),
                "Per-project skill extensions (STORY-305)".to_string(),
                false,
            );
            match &local_readme_artifact.file_status {
                FileStatus::New => new_files.push(local_readme_path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(local_readme_artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => {
                    upgradeable_files.push(local_readme_artifact.path.clone())
                }
                FileStatus::Unmodified => overwrites.push(local_readme_artifact.path.clone()),
            }
            artifacts.push(local_readme_artifact);

            // BUG-386: catch-all loop for skill templates that don't have a
            // dedicated `include_aida_<name>_skill` flag + handwritten block
            // above. Without this, new templates added to
            // `aida-core/templates/skills/` never reach .claude/skills/ until
            // someone adds matching boilerplate. The handwritten flag-gated
            // blocks above still control the original 20 daily-driver skills
            // for backward compat; this loop fills in anything else
            // (aida-pickup, aida-pr, aida-doctor, aida-drain-queue, etc.)
            // trace:BUG-386 | ai:claude
            {
                use crate::templates::{classify_skill_key, EMBEDDED_TEMPLATES};
                // Sort for deterministic artifact ordering across calls
                let mut keys: Vec<&&str> = EMBEDDED_TEMPLATES.keys().collect();
                keys.sort();
                for key in keys {
                    // Folder-form skills (`<name>/SKILL.md` plus `templates/` and
                    // `examples/` helpers) and flat skills (`<name>.md`) both flow
                    // through here. The relative path is preserved so the whole
                    // subfolder tree lands under `.claude/skills/`; apply()
                    // create_dir_all's parents. trace:TASK-574
                    let skill = match classify_skill_key(key) {
                        Some(s) if s.rel_path.ends_with(".md") => s,
                        _ => continue,
                    };
                    // trace:TASK-1441 | ai:codex
                    // The not-a-skill list and every per-skill include flag
                    // come from the shared inventory, so a skill whose
                    // handwritten block above was switched off is not
                    // re-added here. trace:BUG-1639 | ai:claude
                    if inventory::is_not_a_skill(skill.name)
                        || !inventory::skill_enabled(
                            &self.config,
                            skill.name,
                            inventory::PackKind::Claude,
                        )
                    {
                        continue;
                    }
                    let path = PathBuf::from(format!(".claude/skills/{}", skill.rel_path));
                    // Skip if a handwritten block already scaffolded this skill.
                    // Compare against the NORMALIZED form (BUG-1135): a flat
                    // master like `aida-req.md` lands at
                    // `.claude/skills/aida-req/SKILL.md` once normalized, which
                    // is what the 20 handwritten blocks' `artifact.path` now
                    // holds too — comparing raw `path` against that would never
                    // match and double-scaffold the skill.
                    let normalized_path = normalize_claude_skill_path(&path);
                    if artifacts.iter().any(|a| a.path == normalized_path) {
                        continue;
                    }
                    let content = EMBEDDED_TEMPLATES
                        .get(key as &str)
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    let desc = if skill.is_prompt {
                        format!("AIDA skill: {}", skill.name)
                    } else {
                        format!("AIDA skill helper: {}", skill.rel_path)
                    };
                    let artifact = self.create_artifact(path.clone(), content, desc, false);
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(artifact.path.clone()),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }
        }

        // Portable skill packs for Codex and Antigravity. ONE derived
        // inventory (the Claude skill set minus a commented Claude-only list,
        // with every include flag honoured) feeds every pack, so a new skill
        // can no longer miss a vendor. New installs get only `.agents/skills`,
        // which Codex 0.157 and Antigravity 1.2.11 both discover; SKILL.md is
        // always a regular file because Codex skips a symlinked one. A legacy
        // `.codex/skills` / `.antigravity/skills` pack is kept level with the
        // same list, but only when it already exists as a real directory.
        // Only `aida-*` names are ever planned in these shared directories.
        // trace:BUG-1639 | ai:claude
        let portable_packs = self.portable_skill_packs();
        if !portable_packs.is_empty() {
            let skills = inventory::portable_skill_inventory(&self.config);
            for (pack, label) in portable_packs {
                new_dirs.insert(PathBuf::from(pack));
                for skill in skills.values() {
                    for file in &skill.files {
                        let path = PathBuf::from(pack).join(&skill.name).join(&file.rel_path);
                        let desc = if file.rel_path == "SKILL.md" {
                            format!("{label} skill {}", skill.name)
                        } else {
                            format!("{label} skill helper {}/{}", skill.name, file.rel_path)
                        };
                        let artifact = self.create_artifact(
                            path.clone(),
                            self.generate_portable_skill(file),
                            desc,
                            false,
                        );
                        match &artifact.file_status {
                            FileStatus::New => new_files.push(path),
                            FileStatus::Modified { .. } | FileStatus::NoHeader => {
                                modified_files.push(artifact.path.clone())
                            }
                            FileStatus::OlderVersion { .. } => {
                                upgradeable_files.push(artifact.path.clone())
                            }
                            FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                        }
                        artifacts.push(artifact);
                    }
                }
            }
        }

        // .mcp.json — MCP server configuration for Claude Code
        if self.config.generate_mcp_json {
            let mcp_content = r#"{
  "mcpServers": {
    "aida": {
      "type": "stdio",
      "command": "aida",
      "args": ["mcp-serve"]
    }
  }
}"#
            .to_string();
            let path = PathBuf::from(".mcp.json");
            let artifact = self.create_artifact(
                path.clone(),
                mcp_content,
                "MCP server configuration for Claude Code".to_string(),
                false,
            );

            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }

            artifacts.push(artifact);
        }

        // .codex/config.toml — registers AIDA's MCP server with Codex CLI,
        // the Codex-side parallel to the `.mcp.json` above. A project that
        // uses Codex instead of Claude Code is therefore MCP-ready out of the
        // box: a Codex session started from the project root discovers AIDA's
        // tools without anyone running `codex mcp add aida ...` by hand.
        // Template-class (carries an AIDA-Generated header, auto-upgrades on
        // `scaffold apply`). trace:TASK-0424 | ai:claude
        if self.config.generate_codex_config {
            new_dirs.insert(PathBuf::from(".codex"));
            let path = PathBuf::from(".codex/config.toml");
            let artifact = self.create_artifact(
                path.clone(),
                self.generate_codex_config(),
                "MCP server registration for Codex CLI".to_string(),
                false,
            );

            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }

            artifacts.push(artifact);
        }

        // Cross-agent onboarding docs. These are template-class files:
        // new AIDA projects inherit the current MCP setup and discipline
        // guidance for non-Claude agents. trace:TASK-485 | ai:codex
        {
            let agent_docs = [
                (
                    "cross-agent-onboarding.md",
                    "Cross-agent MCP onboarding guide",
                ),
                ("codex-brief-pickup.md", "Codex brief pickup guide"),
                ("codex-mcp-setup.md", "Codex MCP setup guide"),
                (
                    "codex-mcp-roundtrip-verdict.md",
                    "Codex MCP roundtrip verdict",
                ),
                ("antigravity-mcp-setup.md", "Antigravity MCP setup guide"),
                (
                    "antigravity-brief-pickup.md",
                    "Antigravity brief pickup guide",
                ),
                ("per-agent-config.md", "Per-agent launch config guide"),
                (
                    "aida-mcp-install-matrix.md",
                    "AIDA MCP client install matrix",
                ),
                (
                    "session-communication.md",
                    "Agent session communication guide",
                ),
            ];
            for (name, desc) in agent_docs {
                let key = format!("docs/agents/{name}");
                let Some(body) = crate::templates::EMBEDDED_TEMPLATES.get(key.as_str()) else {
                    continue;
                };
                let path = PathBuf::from(format!("docs/agents/{name}"));
                let artifact =
                    self.create_artifact(path.clone(), body.to_string(), desc.to_string(), false);
                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }
                artifacts.push(artifact);
            }
        }

        // Per-project skill extension guide referenced by scaffolded
        // skill-local guidance. trace:TASK-482 | ai:codex
        if let Some(body) = crate::templates::EMBEDDED_TEMPLATES.get("docs/extending-skills.md") {
            let path = PathBuf::from("docs/extending-skills.md");
            let artifact = self.create_artifact(
                path.clone(),
                body.to_string(),
                "Guide for extending AIDA skills per project".to_string(),
                false,
            );
            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }
            artifacts.push(artifact);
        }

        // .git/hooks/ directory (only if .git exists)
        if self.config.generate_git_hooks && self.project_root.join(".git").exists() {
            new_dirs.insert(PathBuf::from(".git/hooks"));

            // commit-msg hook
            if self.config.include_commit_msg_hook {
                let path = PathBuf::from(".git/hooks/commit-msg");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_commit_msg_hook(),
                    "Git hook for validating AI attribution in commit messages".to_string(),
                    true, // shell script
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // pre-commit hook
            if self.config.include_pre_commit_hook {
                let path = PathBuf::from(".git/hooks/pre-commit");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_pre_commit_hook(),
                    "Git hook for validating trace comments before commit".to_string(),
                    true, // shell script
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // post-commit hook — direct `--no-verify` bypass detection: notices
            // (via the pre-commit sentinel) when a commit skipped the pre-commit
            // hook and records it to the field-study rule-violation log.
            // Observe-only; inert unless AIDA_FIELD_STUDY=1. trace:TASK-917
            if self.config.include_post_commit_hook {
                let path = PathBuf::from(".git/hooks/post-commit");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_post_commit_hook(),
                    "Git hook detecting --no-verify pre-commit bypass (field study)".to_string(),
                    true, // shell script
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // prepare-commit-msg hook — pins the orphan store SHA into
            // every code commit's `Aida-Store:` trailer. Pairs with
            // `aida store status`. trace:EPIC-21 | ai:claude
            // trace:BUG-1810 | ai:antigravity
            if self.config.include_store_pair_hook {
                let body = crate::templates::EMBEDDED_TEMPLATES
                    .get("hooks/aida-store-pair.sh")
                    .copied()
                    .unwrap_or("")
                    .to_string();
                if !body.is_empty() {
                    let path = PathBuf::from(".git/hooks/prepare-commit-msg");
                    let artifact = self.create_artifact(
                        path.clone(),
                        body,
                        "Git hook pinning orphan-store HEAD into commit trailer".to_string(),
                        true, // shell script
                    );
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(path),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }
        }

        // Claude Code hooks (in .claude/hooks/)
        if self.config.generate_claude_code_hooks {
            new_dirs.insert(PathBuf::from(".claude/hooks"));

            // Validate commit hook (PreToolUse)
            if self.config.include_validate_commit_hook {
                let path = PathBuf::from(".claude/hooks/aida-validate-commit.sh");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_validate_commit_hook(),
                    "Claude Code hook for validating commit messages reference requirements"
                        .to_string(),
                    true, // shell script
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Track commits hook (PostToolUse)
            if self.config.include_track_commits_hook {
                let path = PathBuf::from(".claude/hooks/aida-track-commits.sh");
                let artifact = self.create_artifact(
                    path.clone(),
                    self.generate_track_commits_hook(),
                    "Claude Code hook for updating requirement status after commits".to_string(),
                    true, // shell script
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }

            // Role-context hook (SessionStart) — sourced from embedded
            // template. trace:TASK-27 | ai:claude
            if self.config.include_role_context_hook {
                let path = PathBuf::from(".claude/hooks/aida-role-context.sh");
                let body = self.generate_role_context_hook();
                if !body.is_empty() {
                    let artifact = self.create_artifact(
                        path.clone(),
                        body,
                        "Claude Code SessionStart hook surfacing AIDA role context".to_string(),
                        true, // shell script
                    );
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(path),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }

            // Git-guardrails hook (PreToolUse) — sourced from embedded
            // template. trace:TASK-27 | ai:claude
            if self.config.include_git_guardrails_hook {
                let path = PathBuf::from(".claude/hooks/aida-git-guardrails.sh");
                let body = self.generate_git_guardrails_hook();
                if !body.is_empty() {
                    let artifact = self.create_artifact(
                        path.clone(),
                        body,
                        "Claude Code PreToolUse hook blocking risky git commands".to_string(),
                        true, // shell script
                    );
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(path),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }

            // Cargo time-budget hook (PreToolUse on Bash) — sourced from
            // embedded template. trace:STORY-1854 | ai:claude
            if self.config.include_cargo_timeout_hook {
                let path = PathBuf::from(".claude/hooks/aida-cargo-timeout-guard.sh");
                let body = self.generate_cargo_timeout_hook();
                if !body.is_empty() {
                    let artifact = self.create_artifact(
                        path.clone(),
                        body,
                        "Claude Code PreToolUse hook warning on outer cargo timeouts".to_string(),
                        true, // shell script
                    );
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(path),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }

            // Advisor-code-guard hook (PreToolUse on Write|Edit|MultiEdit) —
            // sourced from embedded template. trace:STORY-670 | ai:claude
            if self.config.include_advisor_code_guard_hook {
                let path = PathBuf::from(".claude/hooks/aida-advisor-code-guard.sh");
                let body = self.generate_advisor_code_guard_hook();
                if !body.is_empty() {
                    let artifact = self.create_artifact(
                        path.clone(),
                        body,
                        "Claude Code PreToolUse hook: advisor role-boundary tripwire".to_string(),
                        true, // shell script
                    );
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(path),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }

            // Subagent harness worktree lease hooks (SubagentStart/SubagentStop).
            // trace:TASK-702 | ai:claude
            for (path, body, description) in [
                // trace:STORY-2748 | ai:codex
                (
                    PathBuf::from(".claude/hooks/aida-activity-heartbeat.sh"),
                    include_str!("../../templates/hooks/aida-activity-heartbeat.sh")
                        .trim_end()
                        .to_string(),
                    "Claude Code local activity heartbeat hook".to_string(),
                ),
                // trace:STORY-2662 | ai:codex
                (
                    PathBuf::from(".claude/hooks/aida-precompact-handoff.sh"),
                    include_str!("../../templates/hooks/aida-precompact-handoff.sh")
                        .trim_end()
                        .to_string(),
                    "Claude PreCompact bounded session handoff".to_string(),
                ),
                (
                    PathBuf::from(".claude/hooks/aida-subagent-start.sh"),
                    self.generate_subagent_start_hook(),
                    "Claude Code SubagentStart hook registering AIDA harness worktree leases"
                        .to_string(),
                ),
                (
                    PathBuf::from(".claude/hooks/aida-subagent-stop.sh"),
                    self.generate_subagent_stop_hook(),
                    "Claude Code SubagentStop hook releasing AIDA harness worktree leases"
                        .to_string(),
                ),
            ] {
                if !body.is_empty() {
                    let artifact = self.create_artifact(
                        path.clone(),
                        body,
                        description,
                        true, // shell script
                    );
                    match &artifact.file_status {
                        FileStatus::New => new_files.push(path),
                        FileStatus::Modified { .. } | FileStatus::NoHeader => {
                            modified_files.push(artifact.path.clone())
                        }
                        FileStatus::OlderVersion { .. } => {
                            upgradeable_files.push(artifact.path.clone())
                        }
                        FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                    }
                    artifacts.push(artifact);
                }
            }

            // Pending-approval hooks: Notification(permission_prompt) writes
            // the marker, aida-clear-pending-approval.sh clears it on
            // UserPromptSubmit/PostToolUse. TASK-1454 wired these into THIS
            // repo only; this scaffolds them for downstream `aida init`
            // projects too. trace:TASK-1461 | ai:claude
            if self.config.include_pending_approval_hooks {
                for (path, body, description) in [
                    (
                        PathBuf::from(".claude/hooks/aida-notification.sh"),
                        self.generate_notification_hook(),
                        "Claude Code Notification hook recording a pending-approval marker"
                            .to_string(),
                    ),
                    (
                        PathBuf::from(".claude/hooks/aida-clear-pending-approval.sh"),
                        self.generate_clear_pending_approval_hook(),
                        "Claude Code hook clearing the pending-approval marker once resolved"
                            .to_string(),
                    ),
                ] {
                    if !body.is_empty() {
                        let artifact = self.create_artifact(
                            path.clone(),
                            body,
                            description,
                            true, // shell script
                        );
                        match &artifact.file_status {
                            FileStatus::New => new_files.push(path),
                            FileStatus::Modified { .. } | FileStatus::NoHeader => {
                                modified_files.push(artifact.path.clone())
                            }
                            FileStatus::OlderVersion { .. } => {
                                upgradeable_files.push(artifact.path.clone())
                            }
                            FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                        }
                        artifacts.push(artifact);
                    }
                }
            }

            // Generate settings.json with hook configuration
            let path = PathBuf::from(".claude/settings.json");
            let artifact = self.create_artifact(
                path.clone(),
                self.generate_claude_settings_json(),
                "Claude Code settings with AIDA hook configuration".to_string(),
                false, // JSON file
            );

            match &artifact.file_status {
                FileStatus::New => new_files.push(path),
                FileStatus::Modified { .. } | FileStatus::NoHeader => {
                    modified_files.push(artifact.path.clone())
                }
                FileStatus::OlderVersion { .. } => upgradeable_files.push(artifact.path.clone()),
                FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
            }

            artifacts.push(artifact);

            if self.config.generate_mcp_json {
                // settings.local.json — per-user, gitignored MCP pre-approval so
                // an explicit `aida init --with-mcp` trusts its own scaffolded
                // .mcp.json server without a first-launch setup warning.
                // trace:BUG-484 STORY-1129 | ai:claude,codex
                let path = PathBuf::from(".claude/settings.local.json");
                let artifact = self.create_artifact(
                    path.clone(),
                    "{\n  \"enabledMcpjsonServers\": [\n    \"aida\"\n  ]\n}\n".to_string(),
                    "Per-user MCP pre-approval for the scaffolded aida server".to_string(),
                    false, // JSON file
                );

                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }

                artifacts.push(artifact);
            }
        }

        // Codex hooks (in .codex/hooks/ + .codex/hooks.json). `aida init`
        // does the first wiring; once a project carries it, status / diff /
        // apply / upgrade keep it current like the Claude hooks above. A
        // project without Codex wiring never grows a `.codex/` tree.
        // trace:BUG-2395 | ai:claude
        if codex_hooks::codex_hooks_wired(&self.project_root) {
            new_dirs.insert(PathBuf::from(codex_hooks::HOOKS_DIR_REL));
            let embedded = &crate::templates::EMBEDDED_TEMPLATES;
            let mut codex_files: Vec<(PathBuf, String, String)> = codex_hooks::handler_names()
                .into_iter()
                .filter_map(|name| {
                    let body = codex_hooks::handler_raw_body(&name)?;
                    Some((
                        PathBuf::from(codex_hooks::HOOKS_DIR_REL).join(&name),
                        body,
                        format!("Codex hook handler {name}"),
                    ))
                })
                .collect();
            if let Some(wiring) = embedded.get("codex-hooks.json") {
                codex_files.push((
                    PathBuf::from(codex_hooks::HOOKS_JSON_REL),
                    format!("{}\n", wiring.trim_end()),
                    "Codex hook wiring for the AIDA handlers".to_string(),
                ));
            }
            for (path, body, description) in codex_files {
                let artifact = self.create_artifact(path.clone(), body, description, true);
                match &artifact.file_status {
                    FileStatus::New => new_files.push(path),
                    FileStatus::Modified { .. } | FileStatus::NoHeader => {
                        modified_files.push(artifact.path.clone())
                    }
                    FileStatus::OlderVersion { .. } => {
                        upgradeable_files.push(artifact.path.clone())
                    }
                    FileStatus::Unmodified => overwrites.push(artifact.path.clone()),
                }
                artifacts.push(artifact);
            }
        }

        // Filter new_dirs to only include those that don't exist
        let new_dirs: Vec<PathBuf> = new_dirs
            .into_iter()
            .filter(|d| !self.project_root.join(d).exists())
            .collect();

        // TASK-1503: never (re-)create a skill the pack's delivered-skills
        // manifest says was delivered and then deleted.
        // trace:TASK-1503 | ai:claude
        let skill_packs = plan_skill_packs(
            &self.project_root,
            &artifacts,
            refresh::ManifestMode::Install,
        );
        // Every file of a withheld skill is held back, not just SKILL.md: a
        // supporting file (e.g. `aida-pr/examples/`) written into a deleted
        // skill's directory would otherwise re-create that directory.
        let withheld = |path: &Path| {
            skill_packs.iter().any(|p| {
                p.withheld
                    .iter()
                    .any(|name| refresh::is_file_of_skill(path, &p.pack, name))
            })
        };
        artifacts.retain(|a| !withheld(&a.path));
        new_files.retain(|p| !withheld(p));

        ScaffoldPreview {
            artifacts,
            overwrites,
            new_files,
            new_dirs,
            modified_files,
            upgradeable_files,
            skill_packs,
        }
    }

    /// Apply the scaffolding (write files) - writes all files regardless of status
    /// For more control, use `apply_with_options`
    pub fn apply(&self, preview: &ScaffoldPreview) -> Result<Vec<PathBuf>, ScaffoldError> {
        self.apply_with_options(preview, &ApplyOptions::default())
    }

    /// Apply the scaffolding with options to control behavior for modified files
    pub fn apply_with_options(
        &self,
        preview: &ScaffoldPreview,
        options: &ApplyOptions,
    ) -> Result<Vec<PathBuf>, ScaffoldError> {
        // An adopted worktree takes its guidance from the shared plane's
        // ignored projection; scaffolding would write product files.
        // trace:STORY-1741 | ai:claude
        refuse_in_adopted_worktree(&self.project_root)?;
        let mut written_files = Vec::new();
        let mut skipped_files = Vec::new();
        let mut warned_links = std::collections::BTreeSet::new();
        // Record deliveries on every exit, including an early IO error.
        // trace:TASK-1503 | ai:claude
        let _recorder = SkillDeliveryRecorder::new(&self.project_root, preview, true);

        // Create directories first
        for dir in &preview.new_dirs {
            let full_path = resolve_artifact_path(&self.project_root, dir);
            // trace:BUG-1645 | ai:claude
            if symlink_blocking_write(&self.project_root, dir, &full_path).is_some() {
                continue;
            }
            fs::create_dir_all(&full_path).map_err(|e| ScaffoldError::IoError {
                path: full_path.clone(),
                message: e.to_string(),
            })?;
        }

        // Also ensure parent directories exist for all artifacts
        for artifact in &preview.artifacts {
            if let Some(parent) = artifact.path.parent() {
                let full_parent = resolve_artifact_path(&self.project_root, parent);
                // trace:BUG-1645 | ai:claude
                if symlink_blocking_write(&self.project_root, parent, &full_parent).is_some() {
                    continue;
                }
                if !full_parent.exists() {
                    fs::create_dir_all(&full_parent).map_err(|e| ScaffoldError::IoError {
                        path: full_parent.clone(),
                        message: e.to_string(),
                    })?;
                }
            }
        }

        // Write artifacts based on their status, category, and options.
        // BUG-43: Template-category files (.claude/AIDA.md, skills,
        // commands, hooks) are AIDA-owned — drift on disk means a stale
        // copy left over from a previous binary version, not a user
        // customization. Always overwrite for that category. Seed +
        // ManagedMerge keep the prior "respect user edits unless --force"
        // semantics. trace:BUG-43 | ai:claude
        for artifact in &preview.artifacts {
            let category = FileCategory::from_path(&artifact.path);
            let should_write = match &artifact.file_status {
                FileStatus::New => true,
                FileStatus::Unmodified => true,
                FileStatus::OlderVersion { .. } => true, // Always upgrade
                FileStatus::Modified { .. } => match category {
                    FileCategory::Template => true,
                    FileCategory::Seed if artifact.path == Path::new("CLAUDE.md") => true,
                    FileCategory::Seed if artifact.path == Path::new("AGENTS.md") => true,
                    FileCategory::Seed | FileCategory::ManagedMerge => options.force,
                },
                FileStatus::NoHeader => match category {
                    FileCategory::Template => true,
                    FileCategory::Seed if artifact.path == Path::new("CLAUDE.md") => true,
                    FileCategory::Seed if artifact.path == Path::new("AGENTS.md") => true,
                    FileCategory::Seed | FileCategory::ManagedMerge => options.force,
                },
            };

            if !should_write {
                skipped_files.push(artifact.path.clone());
                continue;
            }

            let full_path = resolve_artifact_path(&self.project_root, &artifact.path);
            // BUG-718: never write through a symlink. In the AIDA dev repo (and
            // any project that symlinks a scaffold file into a source-of-truth
            // dir) fs::write would follow the link and corrupt the master.
            // Skip + record instead. trace:BUG-718 | ai:claude
            // BUG-1645: nor through a symlinked skill (or skill pack)
            // directory the user owns; say so once per directory.
            // trace:BUG-1645 | ai:claude
            if let Some((link, target)) =
                symlink_blocking_write(&self.project_root, &artifact.path, &full_path)
            {
                if link != full_path && warned_links.insert(link.clone()) {
                    eprintln!(
                        "warning: {} is a symlink to {}; not writing AIDA skill files through it ({SYMLINK_SKIP_REMEDY})",
                        link.display(),
                        target.display()
                    );
                }
                skipped_files.push(artifact.path.clone());
                continue;
            }
            if artifact.path == Path::new("CLAUDE.md") && full_path.exists() && !options.force {
                let existing =
                    fs::read_to_string(&full_path).map_err(|e| ScaffoldError::IoError {
                        path: full_path.clone(),
                        message: e.to_string(),
                    })?;
                let with_import = insert_claude_md_import(&existing);
                let (merged, _) = merge_memory_reflex_block(&with_import, &artifact.content);
                fs::write(&full_path, merged).map_err(|e| ScaffoldError::IoError {
                    path: full_path.clone(),
                    message: e.to_string(),
                })?;
                written_files.push(artifact.path.clone());
                continue;
            }
            if artifact.path == Path::new("AGENTS.md") && full_path.exists() && !options.force {
                let existing =
                    fs::read_to_string(&full_path).map_err(|e| ScaffoldError::IoError {
                        path: full_path.clone(),
                        message: e.to_string(),
                    })?;
                let (merged, _) = merge_agents_md_aida_block(&existing, &artifact.content);
                fs::write(&full_path, merged).map_err(|e| ScaffoldError::IoError {
                    path: full_path.clone(),
                    message: e.to_string(),
                })?;
                written_files.push(artifact.path.clone());
                continue;
            }
            // Executable artifacts are staged, fsynced, set 0755 and renamed
            // into place so hook runners never see a partial executable.
            // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
            let written = if is_executable_artifact(&artifact.path) {
                crate::git_ops::write_hook_file(&full_path, artifact.content.as_bytes())
            } else {
                fs::write(&full_path, &artifact.content)
            };
            written.map_err(|e| ScaffoldError::IoError {
                path: full_path.clone(),
                message: e.to_string(),
            })?;

            written_files.push(artifact.path.clone());
        }

        Ok(written_files)
    }

    /// Generate slash commands
    fn generate_commands(&self, _store: &RequirementsStore) -> Vec<(String, String, String)> {
        use crate::templates::EMBEDDED_TEMPLATES;

        // Command definitions: (template_key, output_name, description)
        let command_defs = [
            (
                "commands/aida-status.md",
                "aida-status",
                "Show project requirements status",
            ),
            (
                "commands/aida-review.md",
                "aida-review",
                "Review a requirement for quality",
            ),
            (
                "commands/aida-req.md",
                "aida-req",
                "Add a new requirement with AI evaluation",
            ),
            (
                "commands/aida-implement.md",
                "aida-implement",
                "Implement a requirement with traceability",
            ),
            (
                "commands/aida-capture.md",
                "aida-capture",
                "Capture missed requirements from session",
            ),
            (
                "commands/aida-evaluate.md",
                "aida-evaluate",
                "Evaluate requirement quality with AI",
            ),
            (
                "commands/aida-commit.md",
                "aida-commit",
                "Commit with requirement linking",
            ),
            (
                "commands/aida-sync.md",
                "aida-sync",
                "Sync templates and scaffolding",
            ),
            (
                "commands/aida-test.md",
                "aida-test",
                "Generate tests linked to requirements",
            ),
            (
                "commands/aida-onboard.md",
                "aida-onboard",
                "Project onboarding for new team members",
            ),
            (
                "commands/aida-sprint.md",
                "aida-sprint",
                "Sprint planning from approved requirements",
            ),
            (
                "commands/aida-search.md",
                "aida-search",
                "Unified search across requirements and code",
            ),
            (
                "commands/aida-standup.md",
                "aida-standup",
                "Daily standup summary from recent activity",
            ),
            (
                "commands/aida-docs-review.md",
                "aida-docs-review",
                "Exhaustive documentation quality review",
            ),
            (
                "commands/aida-import-plan.md",
                "aida-import-plan",
                "Import a saved planner output file into AIDA conventions",
            ),
            // trace:STORY-252
            (
                "commands/aida-digest.md",
                "aida-digest",
                "Curated narrative work digest for a time window",
            ),
            // trace:STORY-444
            (
                "commands/aida-backlog-groom.md",
                "aida-backlog-groom",
                "Curate Approved backlog into the queue with risk + conflict analysis",
            ),
        ];

        let mut commands: Vec<(String, String, String)> = command_defs
            .iter()
            .filter_map(|(key, name, desc)| {
                EMBEDDED_TEMPLATES
                    .get(key)
                    .map(|content| (name.to_string(), content.to_string(), desc.to_string()))
            })
            .collect();

        // BUG-386: append any command templates not in the hand-written
        // command_defs list. Without this, new templates added to
        // `aida-core/templates/commands/` never reach .claude/commands/
        // until someone adds matching entries above. The hand-written
        // entries retain their curated descriptions for backward-compat;
        // this catch-all fills in /aida-pickup, /aida-pr, /aida-doctor, etc.
        // with auto-generated descriptions.
        // trace:BUG-386 | ai:claude
        let already_listed: std::collections::HashSet<String> =
            commands.iter().map(|(name, _, _)| name.clone()).collect();
        let mut catch_all_keys: Vec<&&str> = EMBEDDED_TEMPLATES.keys().collect();
        catch_all_keys.sort();
        for key in catch_all_keys {
            let filename = match key.strip_prefix("commands/") {
                Some(f) if f.ends_with(".md") => f,
                _ => continue,
            };
            let name = filename.trim_end_matches(".md").to_string();
            // trace:TASK-1441 | ai:codex
            if matches!(name.as_str(), "aida-advise" | "aida-assess" | "aida-intent") {
                continue;
            }
            if already_listed.contains(&name) {
                continue;
            }
            if let Some(content) = EMBEDDED_TEMPLATES.get(key as &str) {
                let desc = format!("AIDA slash command: /{}", name);
                commands.push((name, content.to_string(), desc));
            }
        }

        commands
    }

    /// Generate aida-req skill content (loads from embedded template)
    fn generate_aida_req_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-req.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                "# AIDA Requirement Creation Skill\n\n(template not found)".to_string()
            })
    }

    /// Generate aida-implement skill content (loads from embedded template)
    fn generate_aida_implement_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-implement.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Implementation Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-plan skill content (loads from embedded template)
    fn generate_aida_plan_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-plan.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Planning Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-capture skill content (loads from embedded template)
    fn generate_aida_capture_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-capture.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Session Capture Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-learn skill content (loads from embedded template)
    // trace:STORY-1093 | ai:codex
    fn generate_aida_learn_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-learn.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Learn Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-docs skill content (loads from embedded template)
    fn generate_aida_docs_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-docs.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Documentation Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-docs-review skill content (loads from embedded template)
    fn generate_aida_docs_review_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-docs-review.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                "# AIDA Documentation Review Skill\n\n(template not found)".to_string()
            })
    }

    /// Generate aida-release skill content (loads from embedded template)
    fn generate_aida_release_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-release.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                "# AIDA Release Management Skill\n\n(template not found)".to_string()
            })
    }

    /// Generate aida-evaluate skill content (loads from embedded template)
    fn generate_aida_evaluate_skill(&self) -> String {
        // Load from embedded templates at compile time
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-evaluate.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                r#"# AIDA Requirement Evaluation Skill

## Purpose

Evaluate a requirement's quality using AI analysis.

## When to Use

Use this skill when:
- User wants to evaluate a specific requirement's quality
- User asks to "evaluate", "assess", or "review" a requirement

## Workflow

1. Load the requirement from database: `aida show <SPEC-ID>`
2. Run AI evaluation for clarity, testability, completeness, consistency
3. Display quality score and issues found
4. Offer follow-up actions: improve, split, or accept
"#
                .to_string()
            })
    }

    /// Generate aida-commit skill content (loads from embedded template)
    fn generate_aida_commit_skill(&self) -> String {
        // Load from embedded templates at compile time
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-commit.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                r#"# AIDA Commit Skill

## Purpose

Create git commits with automatic requirement linkage.

## When to Use

Use this skill when:
- User wants to commit changes with requirement traceability
- User says "commit" after implementing features

## Workflow

1. Analyze staged changes and extract requirement traces
2. Check for untraced implementation code
3. Offer to create requirements for untraced work
4. Create commit with requirement links
5. Update linked requirement statuses
"#
                .to_string()
            })
    }

    /// Generate aida-sync skill content (loads from embedded template)
    fn generate_aida_sync_skill(&self) -> String {
        // Load from embedded templates at compile time
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-sync.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                r#"# AIDA Sync Skill

## Purpose

Maintain consistency between AIDA templates and scaffolded projects.

## When to Use

Use this skill when:
- You've modified templates in `aida-core/templates/`
- You want to check scaffold status
- At the end of an AIDA development session

## Workflow

1. Detect environment (AIDA repo vs scaffolded project)
2. For AIDA repo: Check template integrity
3. For other projects: Check scaffold status
4. Ensure templates and skills are consistent
"#
                .to_string()
            })
    }

    /// Generate aida-test skill content (loads from embedded template)
    fn generate_aida_test_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-test.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Test Generation Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-review skill content (loads from embedded template)
    fn generate_aida_review_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-review.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Code Review Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-onboard skill content (loads from embedded template)
    fn generate_aida_onboard_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-onboard.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                "# AIDA Project Onboarding Skill\n\n(template not found)".to_string()
            })
    }

    /// Generate aida-sprint skill content (loads from embedded template)
    fn generate_aida_sprint_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-sprint.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Sprint Planning Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-search skill content (loads from embedded template)
    fn generate_aida_search_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-search.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Unified Search Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-standup skill content (loads from embedded template)
    fn generate_aida_standup_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-standup.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Standup Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-import-plan skill content (loads from embedded
    /// template). trace:TASK-114 | ai:claude
    fn generate_aida_import_plan_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-import-plan.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Import Plan Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-digest skill content (loads from embedded template).
    /// trace:STORY-252
    fn generate_aida_digest_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-digest.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Digest Skill\n\n(template not found)".to_string())
    }

    /// Generate aida-backlog-groom skill content (loads from embedded
    /// template). trace:STORY-444
    fn generate_aida_backlog_groom_skill(&self) -> String {
        use crate::templates::EMBEDDED_TEMPLATES;
        EMBEDDED_TEMPLATES
            .get("skills/aida-backlog-groom.md")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "# AIDA Backlog Groom Skill\n\n(template not found)".to_string())
    }

    /// The portable skill packs this config writes, as `(pack, label)`:
    /// `.agents/skills` when Codex or Antigravity is selected, plus each
    /// legacy per-vendor pack that already exists as a real (non-symlink)
    /// directory for a selected vendor. A legacy pack is never created.
    // trace:BUG-1639 | ai:claude
    fn portable_skill_packs(&self) -> Vec<(&'static str, &'static str)> {
        let mut packs = Vec::new();
        if self.config.generate_codex_skills || self.config.generate_antigravity_skills {
            packs.push((inventory::PORTABLE_PACK, "Portable"));
        }
        let real_dir = |rel: &str| {
            let path = self.project_root.join(rel);
            let parent_real = Path::new(rel)
                .parent()
                .is_none_or(|p| symlink_target(&self.project_root.join(p)).is_none());
            parent_real && fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir())
        };
        if self.config.generate_codex_skills && real_dir(inventory::LEGACY_CODEX_PACK) {
            packs.push((inventory::LEGACY_CODEX_PACK, "Codex-compatible"));
        }
        if self.config.generate_antigravity_skills && real_dir(inventory::LEGACY_ANTIGRAVITY_PACK) {
            packs.push((inventory::LEGACY_ANTIGRAVITY_PACK, "Antigravity-compatible"));
        }
        packs
    }

    /// The body of one portable skill file. Codex requires YAML frontmatter
    /// in SKILL.md; the embedded template's frontmatter is kept intact (the
    /// AIDA header lands after it). A vendor-neutral body under
    /// `skills-portable/` has already been chosen by the inventory.
    // trace:BUG-375 | ai:codex
    // trace:STORY-1475 | ai:claude
    // trace:BUG-1639 | ai:claude
    // trace:TASK-1520 | ai:codex
    fn generate_portable_skill(&self, file: &inventory::PortableSkillFile) -> String {
        embedded_template_or_placeholder(&file.source_key)
    }
}

/// Raw (pre-header) body of a portable (`.agents/skills`, or legacy
/// `.codex/skills` / `.antigravity/skills`) pack skill: the template the
/// portable inventory picks, so the scaffold and partial installers share
/// one source (`skills-portable/<name>.md` wins over the master).
// trace:STORY-1475 | ai:claude
// trace:BUG-1639 | ai:claude
fn portable_skill_raw(skill_name: &str) -> String {
    inventory::portable_skill_md_source(skill_name)
        .and_then(|key| crate::templates::EMBEDDED_TEMPLATES.get(key))
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("# {}\n\n(template not found)", skill_name))
}

/// The embedded body for template key `key`, or the placeholder the scaffolder
/// substitutes when a key is missing. One rule, so the scaffolder's pack writer
/// and the dev-repo pack sync cannot disagree about a missing template.
// trace:TASK-1520 | ai:codex
pub(crate) fn embedded_template_or_placeholder(key: &str) -> String {
    crate::templates::EMBEDDED_TEMPLATES
        .get(key)
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("# {}\n\n(template not found)", key))
}

/// The exact bytes the full scaffold writes for skill `name` in skill pack
/// `pack` (`.claude/skills`, `.agents/skills`, or a legacy `.codex/skills` /
/// `.antigravity/skills`): the pack's template body wrapped with the AIDA-Generated header at
/// `<pack>/<name>/SKILL.md`. Partial installers (the memory-lane footprint)
/// write this so `scaffold status`, doctor and refresh recognise the file as
/// pristine AIDA output instead of drift.
// trace:BUG-1653 | ai:claude
pub fn rendered_pack_skill(pack: &str, name: &str) -> String {
    let path = Path::new(pack).join(name).join("SKILL.md");
    wrap_with_aida_header(&path, &pack_skill_raw(pack, name))
}

/// Raw (pre-header) body of a Claude pack skill: the `skills/<name>.md` master.
// trace:BUG-1653 | ai:claude
fn claude_skill_raw(name: &str) -> String {
    crate::templates::EMBEDDED_TEMPLATES
        .get(format!("skills/{name}.md").as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("# {name}\n\n(template not found)"))
}

/// Raw (pre-header) body the full scaffold wraps for skill `name` in `pack`.
// trace:BUG-1653 | ai:claude
fn pack_skill_raw(pack: &str, name: &str) -> String {
    if pack.trim_end_matches('/') == ".claude/skills" {
        claude_skill_raw(name)
    } else {
        portable_skill_raw(name)
    }
}

/// True when `on_disk` is a header-less copy of an embedded template for skill
/// `name` in `pack`: the pack's raw body, or the Claude master (older partial
/// installers wrote the Claude master into every pack). Line endings and
/// trailing newlines are ignored. Such a file is unedited AIDA output written
/// without its header, so refresh may safely replace it with the wrapped form.
// trace:BUG-1653 | ai:claude
pub fn is_unwrapped_pack_skill(pack: &str, name: &str, on_disk: &str) -> bool {
    if refresh::refresh_disposition(on_disk) != refresh::RefreshDisposition::Unmarked {
        return false;
    }
    let pack_raw = pack_skill_raw(pack, name);
    let claude_raw = claude_skill_raw(name);
    [pack_raw, claude_raw]
        .iter()
        .filter(|raw| !raw.ends_with("(template not found)"))
        .any(|raw| generated_text_matches(on_disk, raw))
}

/// README scaffolded into `.claude/skills/local/` so a new project sees the
/// per-project skill-extension contract the first time it pokes around in
/// `.claude/skills/`. Kept verbatim in sync with `docs/extending-skills.md`
/// so the README is a TL;DR pointer, not a competing source of truth.
/// trace:STORY-305 | ai:claude
fn generate_local_skills_readme() -> String {
    String::from(
        "# Per-project skill extensions\n\
         \n\
         This directory and the `*.local.md` convention let a project extend\n\
         AIDA's stock skills without forking them. AIDA never writes inside\n\
         `local/`, never writes a `*.local.md` file, and `make sync-templates`\n\
         never touches either — both survive every upgrade and re-scaffold.\n\
         \n\
         ## Two mechanisms, one rule\n\
         \n\
         1. **New skill** — drop `local/<my-skill>.md` here. Claude Code\n\
            discovers it the same way it discovers stock skills. AIDA will\n\
            never overwrite it.\n\
         2. **Extend a stock skill** — alongside `.claude/skills/<name>.md`\n\
            (one level up from this directory), add `<name>.local.md`. When\n\
            `/aida-<name>` is invoked, the stock skill runs first and the\n\
            `.local.md` content is **appended** as project-specific guidance\n\
            with last-word authority — later instructions override earlier\n\
            ones in normal markdown precedence.\n\
         \n\
         ## Tracked, not ignored\n\
         \n\
         Both `local/<my-skill>.md` and `<name>.local.md` are project assets:\n\
         they are intentionally **checked into git** so the whole team picks\n\
         up the project's skill customizations on `git pull`. The scaffolded\n\
         `.gitignore` makes no exception for them; they fall under `.claude/`\n\
         which is tracked by default.\n\
         \n\
         ## Worked example\n\
         \n\
         See `docs/extending-skills.md` for two end-to-end examples (a\n\
         brand-new project-owned skill, and a `<skill>.local.md` extension\n\
         to `/aida-pr`). trace:STORY-305\n",
    )
}

/// Errors that can occur during scaffolding
#[derive(Debug)]
pub enum ScaffoldError {
    /// IO error while reading/writing files
    IoError { path: PathBuf, message: String },
}

impl std::fmt::Display for ScaffoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScaffoldError::IoError { path, message } => {
                write!(f, "IO error at {}: {}", path.display(), message)
            }
        }
    }
}

impl std::error::Error for ScaffoldError {}

/// Refuse a scaffold write in an adopted worktree, projected yet or not:
/// adoption keeps AIDA scaffolding off the product branch. Fails closed: a
/// plane that cannot be discovered refuses too, naming the discovery error.
// trace:STORY-1741 | ai:claude
pub fn refuse_in_adopted_worktree(project_root: &Path) -> Result<(), ScaffoldError> {
    #[cfg(all(unix, feature = "native"))]
    {
        use crate::adoption_projection::{adoption_state, AdoptionState};
        let message = match adoption_state(project_root) {
            AdoptionState::NotAdopted => None,
            AdoptionState::Adopted => Some(
                "this worktree is adopted from a shared AIDA plane, so scaffolding \
                 would write product files; refused. Shared guidance comes from \
                 adoption/ on the aida-store plane."
                    .to_string(),
            ),
            AdoptionState::Unknown(error) => Some(format!(
                "could not tell whether this worktree is adopted from a shared AIDA plane \
                 ({error}), so scaffolding was refused rather than risk writing product \
                 files. Fix the adoption locator or the aida-store refs, then retry."
            )),
        };
        if let Some(message) = message {
            return Err(ScaffoldError::IoError {
                path: project_root.to_path_buf(),
                message,
            });
        }
    }
    let _ = project_root;
    Ok(())
}

/// Generate the starter CLAUDE.local.md template. Two sections (project
/// review feedback + personal habits) with brief inline guidance so the
/// operator sees the shape. Inspired by Arpan Patel's "Beyond the
/// Prompt: Claude Code" article (2026-05-26). trace:TASK-572 | ai:claude
pub(crate) fn generate_claude_local_md() -> String {
    r#"# CLAUDE.local.md — Personal notes for Claude Code

This file is **per-machine** and **gitignored**. It loads at the start of every
Claude Code session in this project, just like `CLAUDE.md`, but it never leaves
your machine. Use it for project-specific rules and personal-habit reminders
that belong to you, not the team.

If you're new to this file: the pattern comes from the Claude Code
community. After every PR review, dump the feedback here. Over time it
becomes a personalized rule file capturing exactly the kind of mistakes
you make most often. Reviewer nits drop noticeably within a couple
weeks of consistent use.

---

## Project review feedback (private)

Rules you've learned from reviewer comments on YOUR PRs in this repo.
Add new lines as you see the feedback. Phrase each as an imperative rule.

<!-- Examples — replace with your own:
- New SQS consumers need a DLQ and alarms in the same PR
- Use `Optional<T>` over null returns
- Tests for new endpoints must include the auth-failure case
- Prefer named tuples over plain dicts for return types with 3+ fields
-->

## Personal habits to correct

Things YOU keep doing that you want Claude to remind you about (or just
do for you). These are about your interaction style and shortcuts, not
project conventions.

<!-- Examples — replace with your own:
- Stop using `console.log`; use the project logger instead
- Always update the OpenAPI spec when adding endpoints
- Run `bun run typecheck` before claiming done (Claude does this for you)
-->

---

## Tips for maintaining this file

- **Keep sections clearly separated.** Project feedback ≠ personal habits.
- **Prune every few weeks.** Things that have become muscle memory can go.
  The file should capture what you're still learning, not what you already
  do automatically.
- **For PROJECT-WIDE rules** (everyone on the team needs them) — those
  belong in `CLAUDE.md` (which is committed), not here.
- **For GENERAL AIDA patterns** that apply across all your AIDA projects —
  those belong in `~/.claude/projects/<slug>/memory/feedback_*.md`, not
  here.
- **`aida findings add`** is the right verb for a pattern observation that
  hasn't earned its rule status yet. Let recurrence promote it.

The `/aida-learn` skill (scaffolded by `aida init`) walks through the
routing decision when you don't know which substrate a rule belongs in.
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_text_comparison_erases_only_platform_newlines() {
        // This is the shared boundary used by scaffold status, upgrade, and
        // managed diff surfaces. Before BUG-1555 these raw/trim comparisons
        // reported a clean Windows checkout as drift.
        // trace:BUG-1555 | ai:codex
        assert!(generated_text_matches("one\r\ntwo\r\n", "one\ntwo\n"));
        assert!(generated_text_matches("one\rtwo\r", "one\ntwo\n"));
        assert!(!generated_text_matches("one\r\nchanged\r\n", "one\ntwo\n"));
    }

    #[test]
    fn exact_generated_text_comparison_preserves_terminal_whitespace() {
        assert!(generated_text_matches_exact("one\r\ntwo\r\n", "one\ntwo\n"));
        assert!(!generated_text_matches_exact(
            "one\r\ntwo  \r\n",
            "one\ntwo\n"
        ));
        assert!(!generated_text_matches_exact("one\ntwo\n\n", "one\ntwo\n"));
    }
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    #[test]
    fn yaml_frontmatter_round_trips_through_check_file_status() {
        // trace:BUG-29 | ai:claude
        // Regression test: at write time wrap_with_aida_header hashes only
        // the post-frontmatter body; check_file_status must use the same
        // scope when re-hashing expected content. Otherwise byte-identical
        // skill files always report `Modified`.
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("aida-req.md");
        let raw = "---\nname: aida-req\ndescription: file a requirement\n---\n\
                   # File a requirement\n\nBody text.\n";
        let wrapped = wrap_with_aida_header(std::path::Path::new("aida-req.md"), raw);
        std::fs::write(&file_path, &wrapped).unwrap();
        // The expected content the scaffolder hands to check_file_status is
        // the embedded template (the *raw* form, no header).
        let status = check_file_status(&file_path, raw);
        assert_eq!(
            status,
            FileStatus::Unmodified,
            "byte-identical YAML-frontmatter file should report Unmodified, got {:?}",
            status
        );
    }

    #[test]
    fn checksum_for_stored_header_matches_writer_scope() {
        // trace:BUG-29 | ai:claude
        // With frontmatter: must hash post-frontmatter body only.
        let with_fm = "---\nname: x\n---\n\nbody text\n";
        let body_only = "\nbody text\n";
        assert_eq!(
            checksum_for_stored_header(with_fm),
            compute_checksum(body_only)
        );
        // Without frontmatter: must hash the whole content.
        let no_fm = "# heading\n\nbody\n";
        assert_eq!(checksum_for_stored_header(no_fm), compute_checksum(no_fm));
    }

    #[test]
    fn generated_marker_never_leaks_into_slash_command_help() {
        // trace:BUG-580 | ai:claude
        // Regression: the `<!-- AIDA Generated: ... DO NOT EDIT DIRECTLY -->`
        // marker must never be the first paragraph (or the frontmatter
        // `description:`) of a scaffolded slash command, or Claude Code
        // surfaces it as the command's visible help line. Every embedded
        // command template therefore carries YAML frontmatter so the marker
        // lands AFTER it. This walks every embedded command template, wraps it
        // exactly as `apply` would, and asserts the marker is not on line 1.
        use crate::templates::EMBEDDED_TEMPLATES;
        let mut checked = 0;
        for key in EMBEDDED_TEMPLATES.keys() {
            let filename = match key.strip_prefix("commands/") {
                Some(f) if f.ends_with(".md") => f,
                _ => continue,
            };
            let raw = EMBEDDED_TEMPLATES.get(key).unwrap();
            assert!(
                raw.starts_with("---\n"),
                "command template {} must start with YAML frontmatter so the \
                 AIDA-Generated marker can be hidden after it",
                filename
            );
            let path = PathBuf::from(format!(".claude/commands/{}", filename));
            let wrapped = wrap_with_aida_header(&path, raw);
            let first_line = wrapped.lines().next().unwrap_or("");
            assert!(
                !first_line.contains("AIDA Generated"),
                "scaffolded {} must not put the AIDA-Generated marker on line 1 \
                 (it leaks into slash-command help); first line was: {}",
                filename,
                first_line
            );
            // The frontmatter description (the help line Claude Code shows)
            // must not be the marker either.
            let mut in_fm = false;
            for line in wrapped.lines() {
                if line == "---" {
                    in_fm = !in_fm;
                    continue;
                }
                if in_fm && line.starts_with("description:") {
                    assert!(
                        !line.contains("AIDA Generated"),
                        "{}: frontmatter description must not contain the marker",
                        filename
                    );
                }
            }
            checked += 1;
        }
        assert!(
            checked > 0,
            "expected to check at least one command template"
        );
    }

    #[test]
    fn aida_scaffold_does_not_recreate_prompt_history_discipline() {
        // trace:TASK-1202 | ai:codex
        // AIDA's session record is the substrate (`aida history events`,
        // `aida digest`, specs, PRs, and commits), not a per-session log file.
        use crate::templates::EMBEDDED_TEMPLATES;

        for (key, raw) in EMBEDDED_TEMPLATES.iter() {
            assert!(
                !raw.contains("PROMPT_HISTORY"),
                "{} must not scaffold PROMPT_HISTORY.md guidance",
                key
            );
            assert!(
                !raw.to_lowercase().contains("prompt_history"),
                "{} must not scaffold prompt-history variants",
                key
            );
        }

        let discipline = EMBEDDED_TEMPLATES
            .get(".aida/discipline/session-discipline.md")
            .expect("session discipline template is embedded");
        assert!(
            discipline.contains("Session history lives in the substrate"),
            "session discipline should name the substrate as the session record"
        );
        assert!(
            discipline.contains("aida history events") && discipline.contains("aida digest"),
            "session discipline should point agents at substrate history and digest"
        );

        let temp_dir = TempDir::new().unwrap();
        let mut scaffolder =
            Scaffolder::new(temp_dir.path().to_path_buf(), ScaffoldConfig::default());
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        assert!(
            !preview
                .artifacts
                .iter()
                .any(|a| a.path == Path::new("PROMPT_HISTORY.md")),
            "preview must not include PROMPT_HISTORY.md"
        );
        scaffolder.apply(&preview).expect("scaffolding apply");
        assert!(
            !temp_dir.path().join("PROMPT_HISTORY.md").exists(),
            "scaffold apply must not create PROMPT_HISTORY.md"
        );
    }

    fn create_test_store() -> RequirementsStore {
        RequirementsStore {
            name: "test-project".to_string(),
            title: "Test Project".to_string(),
            description: "A test project for scaffolding".to_string(),
            ..Default::default()
        }
    }

    /// BUG-2395: once a project carries Codex hook wiring, the scaffold
    /// pipeline owns `.codex/hooks/*` and `.codex/hooks.json` like the Claude
    /// hooks: a stale handler is drift, apply rewrites it executable with the
    /// header after the shebang, and the wiring is managed-merge. A project
    /// without the wiring never grows a `.codex/` tree.
    // trace:BUG-2395 | ai:claude
    #[test]
    fn bug_2395_scaffold_covers_codex_hooks_only_when_wired() {
        let store = create_test_store();
        let claude_only = TempDir::new().unwrap();
        let preview = Scaffolder::new(claude_only.path().to_path_buf(), ScaffoldConfig::default())
            .preview(&store);
        assert!(
            !preview
                .artifacts
                .iter()
                .any(|a| a.path.starts_with(".codex")),
            "a Claude-only repo must not sprout .codex/"
        );

        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        codex_hooks::scaffold_codex_hooks(root, false).unwrap();
        let stale = root.join(".codex/hooks/aida-session-context.sh");
        fs::write(&stale, "#!/usr/bin/env bash\necho stale\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let mut scaffolder = Scaffolder::new(root.to_path_buf(), ScaffoldConfig::default());
        let preview = scaffolder.preview(&store);
        let handler = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".codex/hooks/aida-session-context.sh"))
            .expect("wired Codex handler is a scaffold artifact");
        assert_eq!(handler.category(), FileCategory::Template);
        assert!(handler.content.starts_with("#!"), "shebang stays on line 1");
        assert!(
            handler
                .content
                .lines()
                .nth(1)
                .unwrap_or("")
                .starts_with("# AIDA Generated:"),
            "AIDA header goes right after the shebang"
        );
        assert!(
            preview
                .modified_files
                .contains(&PathBuf::from(".codex/hooks/aida-session-context.sh")),
            "a stale Codex handler is reported as drift"
        );
        let wiring = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(codex_hooks::HOOKS_JSON_REL))
            .expect("Codex wiring is a scaffold artifact");
        assert_eq!(wiring.category(), FileCategory::ManagedMerge);
        for name in codex_hooks::handler_names() {
            assert!(
                preview
                    .artifacts
                    .iter()
                    .any(|a| a.path == Path::new(codex_hooks::HOOKS_DIR_REL).join(&name)),
                "handler {name} missing from preview"
            );
        }

        scaffolder.apply(&preview).expect("scaffold apply");
        let body = fs::read_to_string(&stale).unwrap();
        assert!(
            !body.contains("echo stale"),
            "apply rewrites the stale handler"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&stale).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    /// BUG-2395 (review round 1): `aida init --agent codex` writes the Codex
    /// handlers through `scaffold_codex_hooks`, and the scaffold preview then
    /// owns them. The two writers must agree on one on-disk form, or every
    /// fresh Codex init reports `.codex/hooks/aida-*` as modified.
    // trace:BUG-2395 | ai:claude
    #[test]
    fn bug_2395_fresh_codex_init_is_not_scaffold_drift() {
        let store = create_test_store();
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        codex_hooks::scaffold_codex_hooks(root, false).unwrap();

        let preview =
            Scaffolder::new(root.to_path_buf(), ScaffoldConfig::default()).preview(&store);
        let codex: Vec<&ScaffoldArtifact> = preview
            .artifacts
            .iter()
            .filter(|a| a.path.starts_with(".codex"))
            .collect();
        assert_eq!(
            codex.len(),
            codex_hooks::handler_names().len() + 1,
            "every handler plus the wiring is a scaffold artifact"
        );
        let drift: Vec<&PathBuf> = preview
            .modified_files
            .iter()
            .chain(preview.upgradeable_files.iter())
            .filter(|p| p.starts_with(".codex"))
            .collect();
        assert!(
            drift.is_empty(),
            "fresh Codex init reported as drift: {drift:?}"
        );
        for artifact in codex {
            assert_eq!(
                artifact.file_status,
                FileStatus::Unmodified,
                "{} is not current after a fresh init",
                artifact.path.display()
            );
            // The same comparison `aida scaffold status` makes.
            let on_disk = fs::read_to_string(root.join(&artifact.path)).unwrap();
            assert!(
                generated_text_matches(&on_disk, &artifact.content),
                "{} differs from the scaffold's expected content",
                artifact.path.display()
            );
        }
    }

    /// A fresh scaffold writes BOTH pending-approval hook files and wires
    /// both into `.claude/settings.json` — the Notification(permission_prompt)
    /// marker writer, and the UserPromptSubmit/PostToolUse clear. Downstream
    /// `aida init` projects previously got neither: `settings.rs` had no
    /// generator call and `hooks.rs` had no `include_str!` for either script,
    /// so only THIS dev repo (hand-wired by TASK-1454) had the feature.
    // trace:TASK-1461 | ai:claude
    #[test]
    fn fresh_scaffold_contains_pending_approval_hooks_and_settings() {
        let temp_dir = TempDir::new().unwrap();
        let mut scaffolder =
            Scaffolder::new(temp_dir.path().to_path_buf(), ScaffoldConfig::default());
        let store = create_test_store();
        let preview = scaffolder.preview(&store);

        let notification = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".claude/hooks/aida-notification.sh"))
            .expect("aida-notification.sh must be scaffolded");
        assert!(
            notification.content.contains("pending-approval-set"),
            "scaffolded notification hook must call the marker-set verb"
        );

        let clear = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".claude/hooks/aida-clear-pending-approval.sh"))
            .expect("aida-clear-pending-approval.sh must be scaffolded");
        assert!(
            clear.content.contains("pending-approval-clear"),
            "scaffolded clear hook must call the marker-clear verb"
        );

        let settings = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".claude/settings.json"))
            .expect("settings.json must be scaffolded");
        let v: serde_json::Value =
            serde_json::from_str(&settings.content).expect("settings.json parses");

        let notif_cmd = v["hooks"]["Notification"][0]["hooks"][0]["command"]
            .as_str()
            .expect("Notification hook command");
        assert!(notif_cmd.ends_with("/aida-notification.sh"));
        assert_eq!(
            v["hooks"]["Notification"][0]["matcher"],
            "permission_prompt"
        );

        let ups_cmd = v["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
            .as_str()
            .expect("UserPromptSubmit hook command");
        assert!(ups_cmd.ends_with("/aida-clear-pending-approval.sh"));

        let post_matchers = v["hooks"]["PostToolUse"]
            .as_array()
            .expect("PostToolUse array");
        let clear_entry = post_matchers
            .iter()
            .find(|m| {
                m["hooks"][0]["command"]
                    .as_str()
                    .map(|c| c.ends_with("/aida-clear-pending-approval.sh"))
                    .unwrap_or(false)
            })
            .expect("PostToolUse must include the no-matcher clear hook entry");
        assert!(
            clear_entry.get("matcher").is_none(),
            "the clear hook's PostToolUse entry must carry no matcher (every tool, not just Bash)"
        );

        // Actually apply the scaffold and confirm the files land on disk
        // executable, matching every other Claude Code hook.
        scaffolder.apply(&preview).expect("scaffolding apply");
        let notif_path = temp_dir.path().join(".claude/hooks/aida-notification.sh");
        let clear_path = temp_dir
            .path()
            .join(".claude/hooks/aida-clear-pending-approval.sh");
        assert!(notif_path.exists());
        assert!(clear_path.exists());
    }

    /// `include_pending_approval_hooks = false` drops both hook files AND
    /// every settings.json entry that wires them — no orphaned matcher block
    /// left behind pointing at a script that was never written.
    // trace:TASK-1461 | ai:claude
    #[test]
    fn pending_approval_hooks_omitted_when_disabled() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig {
            include_pending_approval_hooks: false,
            ..ScaffoldConfig::default()
        };
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);

        assert!(!preview
            .artifacts
            .iter()
            .any(|a| a.path == Path::new(".claude/hooks/aida-notification.sh")));
        assert!(!preview
            .artifacts
            .iter()
            .any(|a| a.path == Path::new(".claude/hooks/aida-clear-pending-approval.sh")));

        let settings = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".claude/settings.json"))
            .expect("settings.json must be scaffolded");
        let v: serde_json::Value =
            serde_json::from_str(&settings.content).expect("settings.json parses");
        assert!(v["hooks"]["Notification"].is_null());
        assert!(v["hooks"]["UserPromptSubmit"].is_null());
        // PostToolUse still exists (track-commits, Bash-matched) but must not
        // contain a no-matcher entry pointing at the clear hook.
        if let Some(entries) = v["hooks"]["PostToolUse"].as_array() {
            assert!(!entries.iter().any(|m| m["hooks"][0]["command"]
                .as_str()
                .map(|c| c.ends_with("/aida-clear-pending-approval.sh"))
                .unwrap_or(false)));
        }
    }

    fn run_git_in(dir: &Path, args: &[&str]) {
        let mut cmd = crate::test_git::git_command();
        cmd.args(args).current_dir(dir);
        for (key, _) in std::env::vars() {
            if key.starts_with("GIT_") {
                cmd.env_remove(&key);
            }
        }
        let status = cmd.status().unwrap();
        assert!(
            status.success(),
            "git command {:?} failed in {}",
            args,
            dir.display()
        );
    }

    fn git_stdout_in(dir: &Path, args: &[&str]) -> String {
        let mut cmd = crate::test_git::git_command();
        cmd.args(args).current_dir(dir);
        for (key, _) in std::env::vars() {
            if key.starts_with("GIT_") {
                cmd.env_remove(&key);
            }
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "git command {:?} failed in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn resolved_git_path(repo: &Path, git_path: &str) -> PathBuf {
        let path = PathBuf::from(git_stdout_in(repo, &["rev-parse", "--git-path", git_path]));
        if path.is_absolute() {
            path
        } else {
            repo.join(path)
        }
    }

    #[test]
    fn test_default_config() {
        let config = ScaffoldConfig::default();
        assert!(config.generate_readme_md);
        assert!(config.generate_claude_md);
        assert!(config.generate_agents_md);
        assert!(config.generate_commands);
        assert!(config.generate_skills);
        assert!(config.generate_codex_skills);
        assert!(config.include_aida_req_skill);
        assert!(config.include_aida_implement_skill);
        assert!(config.include_aida_capture_skill);
        assert!(config.include_aida_learn_skill);
        assert!(config.include_aida_memory_query_skill);
        assert!(config.include_aida_memory_capture_skill);
        assert_eq!(config.project_type, ProjectType::Generic);
    }

    #[test]
    fn test_preview_generates_expected_artifacts() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);

        // Should have CLAUDE.md, 2 commands, and 2 skills
        assert!(!preview.artifacts.is_empty());

        // Check that README.md is generated
        let readme_md = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new("README.md"));
        assert!(readme_md.is_some());
        assert!(readme_md.unwrap().content.contains("# Test Project"));
        assert!(readme_md.unwrap().content.contains("aida list"));

        // Check that CLAUDE.md is generated
        let claude_md = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new("CLAUDE.md"));
        assert!(claude_md.is_some());
        assert!(claude_md.unwrap().content.contains("Test Project"));
    }

    #[test]
    fn readme_seed_is_language_aware_and_respects_force() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        let readme = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new("README.md"))
            .expect("README.md should be scaffolded");
        assert!(readme.content.contains("cargo run"));

        scaffolder.apply(&preview).unwrap();
        let readme_path = temp_dir.path().join("README.md");
        fs::write(&readme_path, "# Custom\n").unwrap();

        let mut reapply = Scaffolder::new(temp_dir.path().to_path_buf(), ScaffoldConfig::default());
        let preview = reapply.preview(&store);
        reapply.apply(&preview).unwrap();
        assert_eq!(
            fs::read_to_string(&readme_path).unwrap(),
            "# Custom\n",
            "README.md is seed-class and must not overwrite without force"
        );

        reapply
            .apply_with_options(&preview, &ApplyOptions { force: true })
            .unwrap();
        assert!(
            fs::read_to_string(&readme_path)
                .unwrap()
                .contains("cargo run"),
            "--force should overwrite README.md like other seed files"
        );
    }

    // trace:BUG-484 STORY-1129 — when MCP registration is explicitly enabled,
    // init pre-approves its own scaffolded server so Claude Code doesn't show a
    // first-launch setup warning.
    #[test]
    fn test_settings_local_json_preapproves_mcp_server_when_mcp_enabled() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig {
            generate_mcp_json: true,
            ..Default::default()
        };
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);

        let local = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".claude/settings.local.json"))
            .expect(".claude/settings.local.json should be scaffolded");

        // Must be valid JSON (Claude Code parses it strictly — no AIDA header).
        let parsed: serde_json::Value = serde_json::from_str(&local.content)
            .expect("settings.local.json must be valid JSON with no comment header");
        let servers = parsed
            .get("enabledMcpjsonServers")
            .and_then(|v| v.as_array())
            .expect("enabledMcpjsonServers must be an array");
        assert!(
            servers.iter().any(|s| s == "aida"),
            "the scaffolded aida MCP server must be pre-approved"
        );

        // It's a ManagedMerge file (per-user override; AIDA owns the trust slot,
        // re-init never clobbers a user's own edits).
        assert_eq!(local.category(), FileCategory::ManagedMerge);
    }

    /// BUG-1645 L5: `apply` (the init / upgrade write path) never writes
    /// through a user-owned symlinked skill directory or skill pack
    /// directory: neither SKILL.md nor a missing supporting file lands in the
    /// link target.
    // trace:BUG-1645 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1645_apply_refuses_symlinked_skill_and_pack_dirs() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let store = RequirementsStore::new();
        let mut scaffolder = Scaffolder::new(root.to_path_buf(), ScaffoldConfig::default());
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        // A user-owned skill directory (folder-form aida-pr, whose
        // `examples/` is missing from the target).
        let mine = root.join("mine/aida-pr");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("SKILL.md"), "my own aida-pr\n").unwrap();
        let claude_pr = root.join(".claude/skills/aida-pr");
        std::fs::remove_dir_all(&claude_pr).unwrap();
        std::os::unix::fs::symlink(&mine, &claude_pr).unwrap();

        // A user-owned skill pack directory. trace:BUG-1639 | ai:claude
        let shared = root.join("shared-agent-skills");
        std::fs::create_dir_all(shared.join("aida-req")).unwrap();
        std::fs::write(shared.join("aida-req/SKILL.md"), "my own aida-req\n").unwrap();
        let agents = root.join(".agents/skills");
        std::fs::remove_dir_all(&agents).unwrap();
        std::os::unix::fs::symlink(&shared, &agents).unwrap();

        let mut scaffolder = Scaffolder::new(root.to_path_buf(), ScaffoldConfig::default());
        let preview = scaffolder.preview(&store);
        let written = scaffolder.apply(&preview).unwrap();

        assert_eq!(
            std::fs::read_to_string(mine.join("SKILL.md")).unwrap(),
            "my own aida-pr\n"
        );
        assert!(
            !mine.join("examples").exists(),
            "nothing created in the target"
        );
        let mut shared_entries: Vec<_> = std::fs::read_dir(&shared)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        shared_entries.sort();
        assert_eq!(
            shared_entries,
            ["aida-req"],
            "no skill written into the pack"
        );
        assert_eq!(
            std::fs::read_to_string(shared.join("aida-req/SKILL.md")).unwrap(),
            "my own aida-req\n"
        );
        assert!(written
            .iter()
            .all(|p| !p.starts_with(".agents/skills") && !p.starts_with(".claude/skills/aida-pr")));
        // Other skills in the real pack are still written.
        assert!(root.join(".claude/skills/aida-req/SKILL.md").is_file());
    }

    // trace:BUG-1645 | ai:claude
    #[test]
    fn bug_1645_skill_dirs_of_finds_pack_and_skill_dir() {
        use std::path::Path;
        assert_eq!(
            refresh::skill_dirs_of(Path::new(".claude/skills/aida-pr/examples/x.md")),
            Some((
                PathBuf::from(".claude/skills"),
                PathBuf::from(".claude/skills/aida-pr")
            ))
        );
        assert_eq!(
            refresh::skill_dirs_of(Path::new(".codex/skills/aida-req/SKILL.md")),
            Some((
                PathBuf::from(".codex/skills"),
                PathBuf::from(".codex/skills/aida-req")
            ))
        );
        assert_eq!(
            refresh::skill_dirs_of(Path::new(".claude/skills/aida-req.md")),
            None
        );
        assert_eq!(
            refresh::skill_dirs_of(Path::new(".claude/skills/.aida-delivered/x")),
            None
        );
        assert_eq!(refresh::skill_dirs_of(Path::new("CLAUDE.md")), None);
    }

    /// BUG-1645 review: every directory between the project root and a skill
    /// file is checked, so a symlinked `.claude` or a symlinked folder-skill
    /// subdirectory blocks the write too.
    // trace:BUG-1645 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1645_symlink_blocking_write_checks_every_skill_ancestor() {
        use std::path::Path;
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();

        // Symlinked folder-skill subdirectory.
        std::fs::create_dir_all(root.join(".codex/skills/aida-pr")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(".codex/skills/aida-pr/examples"))
            .unwrap();
        let rel = Path::new(".codex/skills/aida-pr/examples/x.md");
        let hit = symlink_blocking_write(root, rel, &root.join(rel)).expect("blocked");
        assert_eq!(hit.0, root.join(".codex/skills/aida-pr/examples"));
        let rel = Path::new(".codex/skills/aida-pr/SKILL.md");
        assert!(symlink_blocking_write(root, rel, &root.join(rel)).is_none());

        // Symlinked vendor parent.
        std::os::unix::fs::symlink(&elsewhere, root.join(".claude")).unwrap();
        let rel = Path::new(".claude/skills/aida-req/SKILL.md");
        let hit = symlink_blocking_write(root, rel, &root.join(rel)).expect("blocked");
        assert_eq!(hit.0, root.join(".claude"));
    }

    // trace:BUG-718 — symlink_target only fires for actual symlinks, so a
    // normal project (regular files) keeps the pre-existing overwrite behavior.
    #[test]
    fn symlink_target_detects_only_symlinks() {
        let temp_dir = TempDir::new().unwrap();
        let regular = temp_dir.path().join("regular.md");
        std::fs::write(&regular, "content").unwrap();
        assert!(
            symlink_target(&regular).is_none(),
            "a regular file is safe to write"
        );
        assert!(
            symlink_target(&temp_dir.path().join("missing.md")).is_none(),
            "an absent path is safe to write (it will be created)"
        );

        #[cfg(unix)]
        {
            let link = temp_dir.path().join("link.md");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            assert_eq!(
                symlink_target(&link),
                Some(regular.clone()),
                "a symlink resolves to its target so the caller can refuse"
            );
        }
    }

    // trace:BUG-718 — a scaffold file that is a symlink into a source-of-truth
    // master (how the AIDA dev repo dogfoods its templates) must NOT be written
    // through: fs::write would follow the link and corrupt the master. This
    // reproduces the 2026-07-11 corruption and proves the guard.
    #[cfg(unix)]
    #[test]
    fn apply_never_writes_through_a_symlinked_scaffold_file() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();

        // A first apply lays down the scaffold as regular files.
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(root.clone(), config.clone());
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).expect("first apply");

        // Pick a Template-category scaffold file and repoint it at an external
        // "master" carrying sentinel content, exactly like the dogfood symlinks.
        let scaffold_file = root.join(".claude/commands/aida-commit.md");
        assert!(scaffold_file.exists(), "aida-commit command must scaffold");
        let master = temp_dir.path().join("master-source.md");
        let sentinel = "SENTINEL MASTER — must never be overwritten\n";
        std::fs::write(&master, sentinel).unwrap();
        std::fs::remove_file(&scaffold_file).unwrap();
        std::os::unix::fs::symlink(&master, &scaffold_file).unwrap();

        // A forced re-apply would overwrite the (now drifted) template — but the
        // guard must skip it and leave the master byte-for-byte intact.
        let preview2 = scaffolder.preview(&store);
        let opts = ApplyOptions { force: true };
        scaffolder
            .apply_with_options(&preview2, &opts)
            .expect("second apply");

        assert_eq!(
            std::fs::read_to_string(&master).unwrap(),
            sentinel,
            "the symlinked master must not be written through (BUG-718)"
        );
    }

    // trace:BUG-484 STORY-1129 — the pre-approval file lands on disk on apply
    // only when MCP registration is enabled.
    #[test]
    fn test_apply_writes_settings_local_json_preapproval_when_mcp_enabled() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig {
            generate_mcp_json: true,
            ..Default::default()
        };
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let local_path = temp_dir.path().join(".claude/settings.local.json");
        assert!(
            local_path.exists(),
            ".claude/settings.local.json should be written on apply"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&local_path).unwrap()).unwrap();
        assert_eq!(
            parsed["enabledMcpjsonServers"],
            serde_json::json!(["aida"]),
            "fresh init must pre-approve the aida MCP server"
        );
    }

    #[test]
    fn apply_appends_aida_block_to_existing_agents_md_without_force() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let original = "# AGENTS.md\n\nUser-owned setup.\n";
        std::fs::write(temp_dir.path().join("AGENTS.md"), original).unwrap();

        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let content = std::fs::read_to_string(temp_dir.path().join("AGENTS.md")).unwrap();
        assert!(content.starts_with(original));
        assert!(content.contains("<!-- AIDA-AUTOGEN-BEGIN -->"));
        assert!(content.contains("# AIDA Conventions"));
        assert!(content.contains("<!-- AIDA-AUTOGEN-END -->"));
    }

    #[test]
    fn apply_appends_memory_reflex_to_existing_claude_md_without_force() {
        // trace:STORY-1094 | ai:codex
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let original = "# CLAUDE.md\n\nUser-owned setup.\n\n## Project\n\nNotes.\n";
        std::fs::write(temp_dir.path().join("CLAUDE.md"), original).unwrap();

        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let content = std::fs::read_to_string(temp_dir.path().join("CLAUDE.md")).unwrap();
        assert!(content.starts_with("# CLAUDE.md\n\nUser-owned setup."));
        assert!(content.contains("@.claude/AIDA.md"));
        assert!(content.contains("<!-- AIDA-MEMORY-REFLEX-BEGIN -->"));
        assert!(content.contains("AIDA_AGENT_OUTPUT=toon aida search"));
        assert!(content.contains("<!-- AIDA-MEMORY-REFLEX-END -->"));
        assert!(content.contains("## Project\n\nNotes."));
    }

    // trace:TASK-3112 | ai:codex
    #[test]
    fn task3112_core_scaffold_atomically_replaces_all_executable_artifacts() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = TempDir::new().unwrap();
        assert!(crate::test_git::git_command()
            .args(["init", "-q"])
            .arg(dir.path())
            .status()
            .unwrap()
            .success());
        let mut scaffolder = Scaffolder::new(dir.path().to_path_buf(), ScaffoldConfig::default());
        let mut preview = scaffolder.preview(&create_test_store());
        preview.artifacts = [
            ".git/hooks/pre-commit",
            ".claude/hooks/custom",
            ".codex/hooks/custom",
            "scripts/custom.sh",
        ]
        .into_iter()
        .map(|name| ScaffoldArtifact {
            path: name.into(),
            content: "#!/bin/sh\nexit 0\n".into(),
            description: "fixture".into(),
            exists: true,
            file_status: FileStatus::Unmodified,
        })
        .collect();
        let mut old = Vec::new();
        for artifact in &preview.artifacts {
            let path = dir.path().join(&artifact.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            // Keep the old inode alive to exclude inode reuse after rename.
            old.push(fs::File::open(path).unwrap());
        }
        scaffolder.apply(&preview).unwrap();
        for (artifact, old) in preview.artifacts.iter().zip(old) {
            let path = dir.path().join(&artifact.path);
            let meta = fs::metadata(&path).unwrap();
            assert_ne!(meta.ino(), old.metadata().unwrap().ino());
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
            assert_eq!(fs::read_to_string(path).unwrap(), artifact.content);
        }
    }

    #[test]
    fn test_apply_creates_files() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);
        let result = scaffolder.apply(&preview);

        assert!(result.is_ok());

        // Check that CLAUDE.md was created
        assert!(temp_dir.path().join("CLAUDE.md").exists());
        assert!(temp_dir.path().join("AGENTS.md").exists());
        // trace:TASK-572 | ai:claude — CLAUDE.local.md scaffolds the
        // structured personal-notes template.
        let claude_local = temp_dir.path().join("CLAUDE.local.md");
        assert!(
            claude_local.exists(),
            "CLAUDE.local.md should be scaffolded by default"
        );
        let claude_local_content = std::fs::read_to_string(&claude_local).unwrap();
        assert!(
            claude_local_content.contains("Project review feedback"),
            "CLAUDE.local.md should have the PR-feedback section"
        );
        assert!(
            claude_local_content.contains("Personal habits to correct"),
            "CLAUDE.local.md should have the personal-habits section"
        );
        assert!(temp_dir.path().join(".aida/reserved-paths.toml").exists());
        assert!(temp_dir.path().join(".aida/agents.toml").exists());
        let reserved_paths =
            std::fs::read_to_string(temp_dir.path().join(".aida/reserved-paths.toml")).unwrap();
        toml::from_str::<toml::Value>(&reserved_paths)
            .expect("scaffolded reserved-paths.toml must be valid TOML");
        let agents = std::fs::read_to_string(temp_dir.path().join(".aida/agents.toml")).unwrap();
        toml::from_str::<toml::Value>(&agents).expect("scaffolded agents.toml must be valid TOML");
        assert!(
            !agents.lines().any(|line| line.starts_with("default_flags")),
            "scaffolded agents.toml should not enable live defaults"
        );

        // Check that .claude directories were created
        assert!(temp_dir.path().join(".claude/commands").exists());
        assert!(temp_dir.path().join(".claude/skills").exists());
        // BUG-1639: one portable pack for Codex and Antigravity; the legacy
        // per-vendor packs are never created. trace:BUG-1639 | ai:claude
        assert!(temp_dir.path().join(".agents/skills").exists());
        assert!(!temp_dir.path().join(".codex/skills").exists());
        assert!(!temp_dir.path().join(".antigravity/skills").exists());
        // BUG-375: Codex skips scaffolded skills without YAML frontmatter.
        // The AIDA header must be inserted after the frontmatter, not before
        // it, so Codex sees `---` at byte 0 of SKILL.md.
        for entry in std::fs::read_dir(temp_dir.path().join(".agents/skills")).unwrap() {
            let entry = entry.unwrap();
            // The pack-local delivered-skills manifest is not a skill.
            // trace:STORY-1475 | ai:claude
            if !entry.path().is_dir() {
                continue;
            }
            let skill_path = entry.path().join("SKILL.md");
            let content = std::fs::read_to_string(&skill_path).unwrap();
            assert!(
                content.starts_with("---\nname:"),
                "{} should start with Codex-readable YAML frontmatter",
                skill_path.display()
            );
            assert!(
                content.contains("\n---\n<!-- AIDA Generated:"),
                "{} should keep the AIDA header after YAML frontmatter",
                skill_path.display()
            );
        }
        assert!(temp_dir
            .path()
            .join("docs/agents/cross-agent-onboarding.md")
            .exists());
        assert!(temp_dir
            .path()
            .join("docs/agents/codex-brief-pickup.md")
            .exists());
        assert!(temp_dir
            .path()
            .join("docs/agents/codex-mcp-setup.md")
            .exists());
        assert!(temp_dir
            .path()
            .join("docs/agents/antigravity-brief-pickup.md")
            .exists());
        assert!(temp_dir
            .path()
            .join("docs/agents/per-agent-config.md")
            .exists());
        assert!(temp_dir
            .path()
            .join("docs/agents/aida-mcp-install-matrix.md")
            .exists());
        assert!(temp_dir
            .path()
            .join("docs/agents/session-communication.md")
            .exists());
        assert!(temp_dir.path().join("docs/extending-skills.md").exists());
    }

    /// trace:TASK-572 | ai:claude — CLAUDE.local.md must never overwrite
    /// existing personal notes. The whole point of the file is that
    /// operators accumulate rules in it over time; silently dropping
    /// that on a re-run would be catastrophic.
    #[test]
    fn claude_local_md_never_overwrites_existing_personal_notes() {
        let temp_dir = TempDir::new().unwrap();
        let existing_path = temp_dir.path().join("CLAUDE.local.md");
        let personal_notes = "# My accumulated rules\n\n- One: never push to main directly\n";
        std::fs::write(&existing_path, personal_notes).unwrap();

        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        let result = scaffolder.apply(&preview);
        assert!(result.is_ok());

        // The existing CLAUDE.local.md should be UNCHANGED — the scaffold
        // path takes the not-exists branch only.
        let after = std::fs::read_to_string(&existing_path).unwrap();
        assert_eq!(
            after, personal_notes,
            "scaffold must not overwrite existing CLAUDE.local.md personal notes"
        );
    }

    #[test]
    fn preview_includes_cross_agent_onboarding_docs() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);
        let paths: Vec<PathBuf> = preview.artifacts.iter().map(|a| a.path.clone()).collect();

        assert!(paths.contains(&PathBuf::from("docs/agents/cross-agent-onboarding.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/codex-brief-pickup.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/codex-mcp-setup.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/antigravity-mcp-setup.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/antigravity-brief-pickup.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/per-agent-config.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/aida-mcp-install-matrix.md")));
        assert!(paths.contains(&PathBuf::from("docs/agents/session-communication.md")));
        assert!(paths.contains(&PathBuf::from("docs/extending-skills.md")));
        assert!(paths.contains(&PathBuf::from(".aida/reserved-paths.toml")));
        assert!(paths.contains(&PathBuf::from(".aida/agents.toml")));
        // BUG-1639: Codex and Antigravity share the portable pack.
        assert!(paths.contains(&PathBuf::from(".agents/skills/aida-req/SKILL.md")));
        assert!(!paths.iter().any(|p| p.starts_with(".antigravity")));
    }

    /// TASK-457: when `generate_antigravity_skills` is off (the `--no-skills`
    /// path turns it off alongside `.codex/skills/`), no `.antigravity/`
    /// artifacts are scaffolded.
    // trace:TASK-457 | ai:claude
    #[test]
    fn antigravity_skills_skipped_when_disabled() {
        let temp_dir = TempDir::new().unwrap();
        // Mirror what `--no-skills` does to both agent-skill dirs.
        let config = ScaffoldConfig {
            generate_skills: false,
            generate_commands: false,
            generate_codex_skills: false,
            // The Codex MCP registration is independent of skills, so disable
            // it explicitly here to assert a fully-Codex-disabled config emits
            // no `.codex/` artifacts at all. trace:TASK-0424 | ai:claude
            generate_codex_config: false,
            generate_antigravity_skills: false,
            ..Default::default()
        };
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);

        let paths: Vec<PathBuf> = preview.artifacts.iter().map(|a| a.path.clone()).collect();
        assert!(
            !paths.iter().any(|p| p.starts_with(".antigravity")),
            "no .antigravity artifacts should be scaffolded when disabled"
        );
        assert!(
            !paths.iter().any(|p| p.starts_with(".codex")),
            "no .codex artifacts should be scaffolded when disabled"
        );

        scaffolder.apply(&preview).expect("scaffolding apply");
        assert!(!temp_dir.path().join(".antigravity").exists());
    }

    /// The Codex and Antigravity packs ship the vendor-neutral
    /// aida-orchestrate body; the Claude pack keeps the subagent-tool master.
    // trace:STORY-1475 | ai:claude
    #[test]
    fn orchestrate_skill_is_portable_in_vendor_packs_and_claude_pack_unchanged() {
        use crate::templates::EMBEDDED_TEMPLATES;
        let portable = EMBEDDED_TEMPLATES
            .get("skills-portable/aida-orchestrate.md")
            .expect("portable aida-orchestrate body is embedded");
        let claude_master = EMBEDDED_TEMPLATES
            .get("skills/aida-orchestrate.md")
            .expect("claude aida-orchestrate master is embedded");
        assert_ne!(portable, claude_master);
        // The scaffold header lands inside the frontmatter, so compare bodies.
        let body_of = |s: &'static str| s.split_once("\n---\n").map_or(s, |(_, b)| b);
        let (portable, claude_master) = (body_of(portable), body_of(claude_master));

        let temp_dir = TempDir::new().unwrap();
        let mut scaffolder =
            Scaffolder::new(temp_dir.path().to_path_buf(), ScaffoldConfig::default());
        let preview = scaffolder.preview(&create_test_store());
        let content_of = |path: &str| {
            preview
                .artifacts
                .iter()
                .find(|a| a.path == Path::new(path))
                .unwrap_or_else(|| panic!("{path} should be scaffolded"))
                .content
                .clone()
        };

        for pack in [".agents/skills"] {
            let body = content_of(&format!("{pack}/aida-orchestrate/SKILL.md"));
            assert!(
                body.contains(portable),
                "{pack} must ship the portable body"
            );
            assert!(
                !body.contains("SendMessage"),
                "{pack} leaked the Claude body"
            );
        }

        let claude = content_of(".claude/skills/aida-orchestrate/SKILL.md");
        assert!(
            claude.contains(claude_master),
            "the Claude pack keeps the subagent-tool version"
        );
        assert!(!claude.contains(portable));
        assert!(
            !preview
                .artifacts
                .iter()
                .any(|a| a.path.to_string_lossy().contains("skills-portable")),
            "the portable source is never scaffolded as its own file"
        );
    }

    /// The include flag drops aida-orchestrate from both vendor packs and
    /// leaves the Claude pack alone.
    // trace:STORY-1475 | ai:claude
    #[test]
    fn orchestrate_skill_include_flag_gates_vendor_packs() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig {
            include_aida_orchestrate_skill: false,
            ..Default::default()
        };
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let preview = scaffolder.preview(&create_test_store());
        let paths: Vec<PathBuf> = preview.artifacts.iter().map(|a| a.path.clone()).collect();
        // Retargeted to the portable pack; the flag still gates it (and an
        // existing legacy pack) while the Claude pack keeps its version.
        // trace:BUG-1639 | ai:claude
        assert!(paths.contains(&PathBuf::from(".agents/skills/aida-req/SKILL.md")));
        assert!(!paths.contains(&PathBuf::from(".agents/skills/aida-orchestrate/SKILL.md")));
        assert!(paths.contains(&PathBuf::from(".claude/skills/aida-orchestrate/SKILL.md")));

        std::fs::create_dir_all(temp_dir.path().join(".codex/skills")).unwrap();
        std::fs::create_dir_all(temp_dir.path().join(".antigravity/skills")).unwrap();
        let preview = scaffolder.preview(&create_test_store());
        let paths: Vec<PathBuf> = preview.artifacts.iter().map(|a| a.path.clone()).collect();
        assert!(paths.contains(&PathBuf::from(".codex/skills/aida-req/SKILL.md")));
        assert!(!paths.contains(&PathBuf::from(".codex/skills/aida-orchestrate/SKILL.md")));
        assert!(!paths.contains(&PathBuf::from(
            ".antigravity/skills/aida-orchestrate/SKILL.md"
        )));
    }

    fn preview_paths(root: &Path, config: ScaffoldConfig) -> Vec<PathBuf> {
        let mut scaffolder = Scaffolder::new(root.to_path_buf(), config);
        scaffolder
            .preview(&create_test_store())
            .artifacts
            .into_iter()
            .map(|a| a.path)
            .collect()
    }

    fn vendor_config(codex: bool, antigravity: bool) -> ScaffoldConfig {
        ScaffoldConfig {
            generate_codex_skills: codex,
            generate_antigravity_skills: antigravity,
            ..Default::default()
        }
    }

    /// Selecting Codex or Antigravity writes the one shared `.agents/skills`
    /// pack with the whole derived inventory (aida-handoff included), and
    /// never a legacy per-vendor pack.
    // trace:BUG-1639 | ai:claude
    #[test]
    fn codex_or_antigravity_selection_writes_agents_skills_only() {
        for (codex, antigravity) in [(true, false), (false, true), (true, true)] {
            let temp_dir = TempDir::new().unwrap();
            let paths = preview_paths(temp_dir.path(), vendor_config(codex, antigravity));
            let agents: BTreeSet<String> = paths
                .iter()
                .filter_map(|p| refresh::skill_in_pack(p))
                .filter(|(pack, _)| pack == Path::new(".agents/skills"))
                .map(|(_, name)| name)
                .collect();
            let expected: BTreeSet<String> =
                inventory::portable_skill_inventory(&ScaffoldConfig::default())
                    .into_keys()
                    .collect();
            assert_eq!(agents, expected, "codex={codex} agy={antigravity}");
            assert!(agents.contains("aida-handoff"));
            assert!(agents.iter().all(|n| n.starts_with("aida-")));
            assert!(
                !paths
                    .iter()
                    .any(|p| p.starts_with(".codex/skills") || p.starts_with(".antigravity")),
                "codex={codex} agy={antigravity}"
            );
        }
    }

    // trace:BUG-1639 | ai:claude
    #[test]
    fn no_vendor_selected_writes_no_agents_pack() {
        let temp_dir = TempDir::new().unwrap();
        // Even an existing legacy pack is not written for an unselected vendor.
        std::fs::create_dir_all(temp_dir.path().join(".codex/skills")).unwrap();
        let paths = preview_paths(temp_dir.path(), vendor_config(false, false));
        assert!(!paths
            .iter()
            .any(|p| p.starts_with(".agents") || p.starts_with(".codex/skills")));
    }

    /// Codex silently skips a symlinked SKILL.md, so every file AIDA writes
    /// into `.agents/skills` is a regular file carrying the AIDA header
    /// (after the YAML frontmatter).
    // trace:BUG-1639 | ai:claude
    #[test]
    fn agents_pack_skill_md_is_regular_file_with_header() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let mut scaffolder = Scaffolder::new(root.to_path_buf(), vendor_config(true, false));
        let preview = scaffolder.preview(&create_test_store());
        scaffolder.apply(&preview).unwrap();
        let pack = root.join(".agents/skills");
        let mut seen = 0;
        for entry in std::fs::read_dir(&pack).unwrap().flatten() {
            let ft = entry.file_type().unwrap();
            if entry.file_name() == refresh::DELIVERED_MANIFEST {
                assert!(ft.is_file());
                continue;
            }
            assert!(ft.is_dir(), "{:?}", entry.path());
            let skill_md = entry.path().join("SKILL.md");
            let meta = std::fs::symlink_metadata(&skill_md).unwrap();
            assert!(meta.file_type().is_file(), "{}", skill_md.display());
            let body = std::fs::read_to_string(&skill_md).unwrap();
            assert!(body.starts_with("---\n"), "{}", skill_md.display());
            assert!(
                body.contains("<!-- AIDA Generated:"),
                "{}",
                skill_md.display()
            );
            seen += 1;
        }
        assert_eq!(
            seen,
            inventory::portable_skill_inventory(&ScaffoldConfig::default()).len()
        );
        assert!(pack.join("aida-handoff/SKILL.md").is_file());
        let m = refresh::read_skill_manifest(&pack).unwrap().unwrap();
        assert!(m.complete && m.delivered.contains("aida-handoff"));
    }

    // trace:BUG-1639 | ai:claude
    #[test]
    fn folder_form_skill_ships_helpers_to_agents_pack() {
        let temp_dir = TempDir::new().unwrap();
        let paths = preview_paths(temp_dir.path(), vendor_config(false, true));
        assert!(paths.contains(&PathBuf::from(".agents/skills/aida-pr/SKILL.md")));
        assert!(paths.contains(&PathBuf::from(
            ".agents/skills/aida-pr/examples/pr-description-template.md"
        )));
    }

    /// An existing legacy pack that is a real directory is kept level with
    /// the same derived list (so an existing install gains aida-handoff);
    /// a missing or symlinked legacy pack is never written.
    // trace:BUG-1639 | ai:claude
    #[cfg(unix)]
    #[test]
    fn legacy_pack_is_maintained_only_when_it_is_a_real_dir() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        std::fs::create_dir_all(root.join(".codex/skills")).unwrap();
        let shared = root.join("elsewhere");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(root.join(".antigravity")).unwrap();
        std::os::unix::fs::symlink(&shared, root.join(".antigravity/skills")).unwrap();
        let paths = preview_paths(root, vendor_config(true, true));
        let names_in = |pack: &str| -> BTreeSet<String> {
            paths
                .iter()
                .filter_map(|p| refresh::skill_in_pack(p))
                .filter(|(p, _)| p == Path::new(pack))
                .map(|(_, n)| n)
                .collect()
        };
        assert_eq!(names_in(".codex/skills"), names_in(".agents/skills"));
        assert!(names_in(".codex/skills").contains("aida-handoff"));
        assert!(names_in(".antigravity/skills").is_empty());
    }

    /// The Claude catch-all loop honours a per-skill include flag instead of
    /// re-adding the skill its handwritten block skipped.
    // trace:BUG-1639 | ai:claude
    #[test]
    fn claude_catch_all_honours_include_flags() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig {
            include_aida_req_skill: false,
            include_aida_digest_skill: false,
            ..Default::default()
        };
        let paths = preview_paths(temp_dir.path(), config);
        for gone in [
            ".claude/skills/aida-req/SKILL.md",
            ".claude/skills/aida-digest/SKILL.md",
            ".agents/skills/aida-req/SKILL.md",
            ".agents/skills/aida-digest/SKILL.md",
        ] {
            assert!(!paths.contains(&PathBuf::from(gone)), "{gone}");
        }
        assert!(paths.contains(&PathBuf::from(".claude/skills/aida-plan/SKILL.md")));
    }

    /// The portable body names no Claude-only harness tool, and keeps every
    /// gate and guardrail of the Claude version.
    // trace:STORY-1475 | ai:claude
    #[test]
    fn portable_orchestrate_body_has_no_claude_only_tools() {
        use crate::templates::EMBEDDED_TEMPLATES;
        let body = EMBEDDED_TEMPLATES
            .get("skills-portable/aida-orchestrate.md")
            .expect("portable body embedded");
        for tool in [
            "SendMessage",
            "TaskStop",
            "run_in_background",
            "PushNotification",
        ] {
            assert!(!body.contains(tool), "portable body names `{tool}`");
        }
        let has_word = |w: &str| {
            body.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|t| t == w)
        };
        assert!(!has_word("Agent"), "portable body names the `Agent` tool");
        assert!(!body.contains("allowed-tools"));
        for gate in [
            "PROXY DECISION",
            "aida queue add",
            "SKETCH (awaiting advisor signoff):",
            "ADVISOR SIGNOFF: APPROVED",
            "separate sessions",
            "Never review",
            // trace:STORY-1654 | ai:claude — review runs as a separate
            // reviewer process and ships through the approval gate.
            "aida queue work PR-<n> --role reviewer --no-human",
            "Never record a verdict yourself",
            "Batched integration",
            "aida pr ship N",
            "gh pr view N --json state",
            "Never merge as proxy",
            "--admin",
            "Deferral never counts",
            "Honest reporting",
            "aida session handoff --seat orchestrator --write",
            "--no-human",
        ] {
            assert!(body.contains(gate), "portable body lost `{gate}`");
        }
    }

    /// Both orchestrate bodies cap child concurrency, budget each child, make
    /// the child model explicit instead of assumed, and ask for targeted reads.
    // trace:BUG-1816 | ai:claude
    #[test]
    fn orchestrate_bodies_cap_concurrency_and_budget_children() {
        use crate::templates::EMBEDDED_TEMPLATES;
        for key in [
            "skills/aida-orchestrate.md",
            "skills-portable/aida-orchestrate.md",
        ] {
            let body = EMBEDDED_TEMPLATES
                .get(key)
                .expect("orchestrate body embedded");
            for guidance in [
                "Dispatch implementers (bounded parallel)",
                "at most 3 live child sessions",
                "Per-child budget.",
                "retry silently",
                "--max-runtime",
                "--max-tokens",
                "parent's model explicitly to inherit it",
                "`aida agent new codex`",
                "time budget is the one you enforce live",
                "Bounded check-ins.",
                "rg -n <term> <file>",
                "sed -n '<a>,<b>p' <file>",
            ] {
                assert!(body.contains(guidance), "{key} lacks `{guidance}`");
            }
        }
        // The command summary carries the same cap and budget sentence.
        let command = EMBEDDED_TEMPLATES
            .get("commands/aida-orchestrate.md")
            .expect("orchestrate command embedded");
        for guidance in [
            "Keep at most 3 child sessions live",
            "wall-clock and token budget",
            "state the\n   child's model explicitly",
            "never retried silently",
        ] {
            assert!(command.contains(guidance), "command lacks `{guidance}`");
        }
    }

    /// The marker that keeps a read-only research subagent line (Explore,
    /// Plan) legal in a seat template, on that line or the line above it.
    const SUBAGENT_RATCHET_ALLOW: &str = "aida:allow-research-subagent";

    /// Phrasings that launch implementer, fixer, architect or advisor work
    /// through the Agent tool. Matched case-insensitively, except the
    /// literal `Agent(` call.
    const AGENT_TOOL_LAUNCHES: &[&str] = &[
        "subagent_type",
        "isolation: \"worktree\"",
        "isolation:\"worktree\"",
        "implementer subagent",
        "fixer subagent",
        "architect subagent",
        "advisor subagent",
        "subagents implement",
        "subagent fan-out",
        "subagent fanout",
    ];

    /// Names of the in-session launcher that, on a line naming seat work
    /// with no negation, mean "run that seat as a subagent".
    // trace:TASK-2272 | ai:claude
    const AGENT_TOOL_NAMES: &[&str] = &["agent tool", "task tool", "via task", "with task"];

    /// Words that, BEFORE the tool name in its clause, turn the mention into
    /// a prohibition. "instead"/"rather" are not negations: "with the Agent
    /// tool instead of a process" is a launch.
    const AGENT_TOOL_NEGATIONS: &[&str] = &["never", "not", "no", "don't", "without", "nor"];

    /// `lower` names seat work, and a clause of it names the Agent/Task tool
    /// (as a whole word) with no negation word before the tool name in that
    /// clause: "launch the implementer with the Agent tool and no worktree"
    /// is a launch (the negation trails the tool), "the implementer runs as
    /// a process, not with the Agent tool" is not.
    // trace:TASK-2272 | ai:claude
    fn names_agent_tool_for_seat_work(lower: &str) -> bool {
        let seat = ["implementer", "fixer", "architect", "advisor"]
            .iter()
            .any(|w| lower.contains(w));
        let negated_before = |prefix: &str| {
            prefix
                .split(|c: char| !(c.is_alphanumeric() || c == '\''))
                .any(|w| AGENT_TOOL_NEGATIONS.contains(&w))
        };
        let names_tool_unnegated = |clause: &str| {
            AGENT_TOOL_NAMES.iter().any(|needle| {
                clause.match_indices(needle).any(|(at, _)| {
                    let before = clause[..at].chars().next_back();
                    let after = clause[at + needle.len()..].chars().next();
                    !before.is_some_and(|c| c.is_alphanumeric())
                        && !after.is_some_and(|c| c.is_alphanumeric() || c == '-')
                        && !negated_before(&clause[..at])
                })
            })
        };
        seat && lower
            .split([';', ',', '.', ':', '(', ')', '—'])
            .any(names_tool_unnegated)
    }

    /// Every `key:line: pattern` in `body` that launches seat work through
    /// the Agent tool, skipping lines the research marker covers.
    // trace:STORY-1662 | ai:claude
    fn agent_tool_launches(key: &str, body: &str) -> Vec<String> {
        let mut violations = Vec::new();
        let mut previous = "";
        for (idx, line) in body.lines().enumerate() {
            let allowed =
                line.contains(SUBAGENT_RATCHET_ALLOW) || previous.contains(SUBAGENT_RATCHET_ALLOW);
            previous = line;
            if allowed {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            if line.contains("Agent(") {
                violations.push(format!("{key}:{}: `Agent(`", idx + 1));
            }
            // Rework routed to an implementer or fixer through `SendMessage`
            // assumes an in-session subagent.
            if lower.contains("sendmessage")
                && (lower.contains("implementer") || lower.contains("fixer"))
            {
                violations.push(format!(
                    "{key}:{}: `SendMessage` to an implementer",
                    idx + 1
                ));
            }
            for pattern in AGENT_TOOL_LAUNCHES {
                if lower.contains(pattern) {
                    violations.push(format!("{key}:{}: `{pattern}`", idx + 1));
                }
            }
            if names_agent_tool_for_seat_work(&lower) {
                violations.push(format!(
                    "{key}:{}: seat work through the Agent tool",
                    idx + 1
                ));
            }
        }
        violations
    }

    /// The scan refuses each phrasing, ignoring case, and the research marker
    /// on the line or the line above exempts exactly that line.
    // trace:STORY-1662.AC4 | ai:claude
    #[test]
    fn agent_tool_launch_scan_refuses_each_phrasing_and_honours_the_marker() {
        let refused = [
            "> `Agent(subagent_type: \"general-purpose\", isolation: \"worktree\")`",
            "You coordinate and subagents implement.",
            "The Subagent fan-out is the harness primitive.",
            "an architect subagent writes the sketch",
            "a separate advisor subagent signs it off",
            "fan ONE worktree-isolated implementer subagent per spec",
            "every PR your fixer subagents wrote",
            "- `RequestChanges` → resume the same implementer (`SendMessage`) with the",
            "resume the same fixer (`SendMessage` to its agent id)",
        ];
        for line in refused {
            assert!(
                !agent_tool_launches("t.md", line).is_empty(),
                "not refused: {line}"
            );
        }
        let same_line =
            format!("Agent(subagent_type: \"Explore\") <!-- {SUBAGENT_RATCHET_ALLOW} -->");
        assert!(agent_tool_launches("t.md", &same_line).is_empty());
        let line_above =
            format!("<!-- {SUBAGENT_RATCHET_ALLOW} -->\nAgent(subagent_type: \"Plan\")\nAgent(x)");
        assert_eq!(
            agent_tool_launches("t.md", &line_above),
            vec!["t.md:3: `Agent(`"]
        );
        assert!(agent_tool_launches("t.md", "launch a separate implementer process").is_empty());
        // trace:TASK-2272 | ai:claude
        for line in [
            "launch the implementer with the Agent tool",
            "spawn each fixer via Task",
            "the advisor starts an architect with the Task tool",
            "launch the implementer with the Agent tool; no worktree needed",
            "launch the fixer with the Agent tool instead of a process",
            "launch the implementer with the Agent tool and no worktree",
        ] {
            assert!(
                !agent_tool_launches("t.md", line).is_empty(),
                "not refused: {line}"
            );
        }
        for line in [
            "Never fan implementers out through the Agent tool.",
            "launch the implementer as a process, not with the Agent tool",
            "the implementer works with task-specific notes",
            "use the Agent tool for read-only research",
        ] {
            assert!(agent_tool_launches("t.md", line).is_empty(), "{line}");
        }
        assert!(agent_tool_launches("t.md", "  - SendMessage").is_empty());
    }

    /// TASK-2272 (TASK-2297, TASK-2298): discipline prose describes the
    /// standalone implementer launch, not the retired Agent-tool brief.
    // trace:TASK-2272 | ai:claude
    #[test]
    fn discipline_prose_has_no_agent_tool_brief_residue() {
        let doc = |key: &str| {
            crate::templates::EMBEDDED_TEMPLATES
                .get(key)
                .unwrap_or_else(|| panic!("{key} embedded"))
        };
        let review = doc(".aida/discipline/git-sync-and-review.md");
        assert!(!review.contains("return ONLY the PR URL"));
        assert!(review.contains("takes no prompt from the caller"));
        assert!(review.contains("`implementer:` line"));
        let authoring = doc(".aida/discipline/spec-authoring.md");
        assert!(!authoring.contains("subagent, brief, or queue-work"));
    }

    /// TASK-2272 (TASK-2287): the advisor pre-creates the fixer's worktree,
    /// which creates its branch, so the fixer prompt must not STOP on it.
    // trace:TASK-2272 | ai:claude
    #[test]
    fn fire_fixer_prompt_does_not_stop_on_its_own_worktree_branch() {
        let body = crate::templates::EMBEDDED_TEMPLATES
            .get("skills/aida-fire.md")
            .expect("aida-fire skill embedded");
        let prompt = body.split("#### Fixer prompt template").nth(1).unwrap();
        let flat = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("an unmerged branch or open PR other than this worktree's branch, STOP"),
            "{flat}"
        );
        assert!(!flat.contains("has a branch or PR, STOP"), "{flat}");
    }

    /// Seat skills, commands and discipline launch implementers and fixers as
    /// separate processes, never through the Agent tool: an in-session
    /// subagent inherits the launcher's seat and grant.
    // trace:STORY-1662 | ai:claude
    // trace:STORY-1662.AC4 | ai:claude
    #[test]
    fn seat_templates_never_launch_implementers_through_the_agent_tool() {
        use crate::templates::EMBEDDED_TEMPLATES;
        let mut violations = Vec::new();
        let mut scanned = 0;
        for (key, body) in EMBEDDED_TEMPLATES.iter() {
            let seat_file = [
                "skills/",
                "skills-portable/",
                "commands/",
                ".aida/discipline/",
            ]
            .iter()
            .any(|prefix| key.starts_with(prefix))
                && key.ends_with(".md");
            if seat_file {
                scanned += 1;
                violations.extend(agent_tool_launches(key, body));
            }
        }
        assert!(scanned > 20, "the scan found only {scanned} seat templates");
        assert!(
            violations.is_empty(),
            "seat templates launch work through the Agent tool; use \
             `aida queue work <SPEC> --role implementer --no-human` (or mark a \
             research-only line with `{SUBAGENT_RATCHET_ALLOW}`):\n{}",
            violations.join("\n")
        );
    }

    // STORY-1129: default scaffolding keeps CLI-capable agents on the
    // token-efficient CLI/TOON lane and does not register MCP unless opted in.
    // trace:TASK-0424 STORY-1129 | ai:claude,codex
    #[test]
    fn mcp_registration_not_scaffolded_by_default() {
        let temp_dir = TempDir::new().unwrap();
        let mut scaffolder =
            Scaffolder::new(temp_dir.path().to_path_buf(), ScaffoldConfig::default());
        let store = create_test_store();
        let preview = scaffolder.preview(&store);

        let paths: Vec<PathBuf> = preview.artifacts.iter().map(|a| a.path.clone()).collect();
        assert!(!paths.contains(&PathBuf::from(".mcp.json")));
        assert!(!paths.contains(&PathBuf::from(".codex/config.toml")));
        assert!(!paths.contains(&PathBuf::from(".claude/settings.local.json")));

        scaffolder.apply(&preview).expect("scaffolding apply");
        assert!(!temp_dir.path().join(".mcp.json").exists());
        assert!(!temp_dir.path().join(".codex/config.toml").exists());
        assert!(!temp_dir.path().join(".claude/settings.local.json").exists());
    }

    /// `aida init --with-mcp` restores the explicit Codex MCP registration.
    // trace:STORY-1129 | ai:codex
    #[test]
    fn codex_config_scaffolded_when_mcp_enabled() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig {
            generate_codex_config: true,
            ..Default::default()
        };
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);

        let codex_config = preview
            .artifacts
            .iter()
            .find(|a| a.path == PathBuf::from(".codex/config.toml"))
            .expect(".codex/config.toml should be scaffolded when MCP is enabled");
        assert!(codex_config.content.contains("[mcp_servers.aida]"));

        scaffolder.apply(&preview).expect("scaffolding apply");
        let written = std::fs::read_to_string(temp_dir.path().join(".codex/config.toml")).unwrap();
        assert!(written.contains("[mcp_servers.aida]"));
        // Drops the AIDA-Generated header line; rest must parse as TOML.
        let body: toml::Value =
            toml::from_str(&written).expect("written .codex/config.toml parses");
        assert_eq!(
            body["mcp_servers"]["aida"]["command"].as_str(),
            Some("aida")
        );
    }

    /// STORY-305: `aida scaffold apply` must create `.claude/skills/local/`
    /// with a README so the project sees the per-project skill-extension
    /// surface the first time they look at `.claude/skills/`.
    /// trace:STORY-305 | ai:claude
    #[test]
    fn test_folder_form_skill_scaffolded() {
        // A folder-form skill scaffolds its whole subfolder tree: the prompt
        // body AND its helper files. trace:TASK-574
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).expect("scaffolding apply");

        let skills_dir = temp_dir.path().join(".claude/skills");
        assert!(
            skills_dir.join("aida-pr/SKILL.md").exists(),
            "folder-form skill prompt should scaffold to <name>/SKILL.md"
        );
        assert!(
            skills_dir
                .join("aida-pr/examples/pr-description-template.md")
                .exists(),
            "folder-form skill helper files should scaffold under the skill folder"
        );
        assert!(
            !skills_dir.join("aida-pr.md").exists(),
            "migrated skill should not also scaffold a flat <name>.md"
        );
    }

    #[test]
    fn test_local_skills_dir_and_readme_scaffolded() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).expect("scaffolding apply");

        let local_dir = temp_dir.path().join(".claude/skills/local");
        let readme = local_dir.join("README.md");
        assert!(local_dir.is_dir(), ".claude/skills/local/ should be a dir");
        assert!(readme.is_file(), "README.md should be scaffolded");

        let body = std::fs::read_to_string(&readme).unwrap();
        // The README must teach both mechanisms and the append-merge rule.
        assert!(
            body.contains("local/<my-skill>.md"),
            "README should document the project-owned new-skill path"
        );
        assert!(
            body.contains("<name>.local.md"),
            "README should document the stock-skill extension path"
        );
        assert!(
            body.to_lowercase().contains("append"),
            "README should document append-merge semantics"
        );
    }

    /// STORY-481: the `/aida-techdebt` skill (end-of-session duplication
    /// scan) must be scaffolded by `aida init` — both the skill and its
    /// matching slash command. It rides the BUG-386 catch-all loop (it's
    /// not a flag-gated daily driver), so this test also guards that loop
    /// for a Claude-only skill. trace:STORY-481 | ai:claude
    #[test]
    fn test_techdebt_skill_and_command_scaffolded() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).expect("scaffolding apply");

        let skill = temp_dir
            .path()
            .join(".claude/skills/aida-techdebt/SKILL.md");
        let command = temp_dir.path().join(".claude/commands/aida-techdebt.md");
        assert!(skill.is_file(), "aida-techdebt skill should be scaffolded");
        assert!(
            command.is_file(),
            "aida-techdebt command should be scaffolded"
        );

        // The skill must keep its acceptance contract: a read-only scan
        // that composes with `aida findings add`.
        let body = std::fs::read_to_string(&skill).unwrap();
        assert!(
            body.contains("aida findings add"),
            "techdebt skill should compose with `aida findings add`"
        );
        assert!(
            body.to_lowercase().contains("read-only"),
            "techdebt skill should describe a read-only scan"
        );
    }

    /// STORY-305: applying the scaffolder a second time MUST NOT touch a
    /// pre-existing project-owned local skill under `.claude/skills/local/`,
    /// nor a pre-existing `<name>.local.md` extension alongside a stock
    /// skill. They're project assets — AIDA never overwrites them.
    /// trace:STORY-305 | ai:claude
    #[test]
    fn test_resync_preserves_local_skill_extensions() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config.clone());
        let store = create_test_store();

        // First apply lays down the skills + the local/ dir + README.
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).expect("first apply");

        // Project drops in two extensions: a brand-new project-owned skill
        // and an extension to the (stock) aida-pr skill.
        let project_skill = temp_dir.path().join(".claude/skills/local/my-deploy.md");
        let project_skill_body = "# /my-deploy\n\nProject-owned skill body.\n";
        std::fs::write(&project_skill, project_skill_body).unwrap();

        let pr_local = temp_dir.path().join(".claude/skills/aida-pr.local.md");
        let pr_local_body = "## Project addendum\n\nTitle must start with [SPEC-ID].\n";
        std::fs::write(&pr_local, pr_local_body).unwrap();

        // Second apply (the "re-sync" path). Must leave both files alone.
        let mut scaffolder2 = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let preview2 = scaffolder2.preview(&store);
        scaffolder2.apply(&preview2).expect("second apply");

        // Neither file should have been deleted, renamed, or rewritten.
        assert!(
            project_skill.is_file(),
            "project-owned local/ skill must survive re-apply"
        );
        assert_eq!(
            std::fs::read_to_string(&project_skill).unwrap(),
            project_skill_body,
            "project-owned local/ skill body must be byte-identical after re-apply"
        );
        assert!(
            pr_local.is_file(),
            "<skill>.local.md extension must survive re-apply"
        );
        assert_eq!(
            std::fs::read_to_string(&pr_local).unwrap(),
            pr_local_body,
            "<skill>.local.md extension body must be byte-identical after re-apply"
        );

        // The preview must not even *list* these files as artifacts —
        // structurally proving the apply loop never had them to touch.
        assert!(
            !preview2
                .artifacts
                .iter()
                .any(|a| a.path == Path::new(".claude/skills/local/my-deploy.md")),
            "scaffolder must never own a project-owned local/ skill"
        );
        assert!(
            !preview2
                .artifacts
                .iter()
                .any(|a| a.path == Path::new(".claude/skills/aida-pr.local.md")),
            "scaffolder must never own a *.local.md extension"
        );
    }

    /// STORY-305: the always-imported `.claude/AIDA.md` conventions file
    /// MUST teach Claude Code the append-merge rule for `<name>.local.md`,
    /// so the merge happens for every session without per-skill changes.
    /// trace:STORY-305 | ai:claude
    #[test]
    fn test_aida_md_documents_local_extension_rule() {
        let temp_dir = TempDir::new().unwrap();
        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);
        let aida_md = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".claude/AIDA.md"))
            .expect(".claude/AIDA.md should be scaffolded");

        let body = &aida_md.content;
        assert!(
            body.contains("Per-project skill extensions"),
            "AIDA.md should document the per-project extension section"
        );
        assert!(
            body.contains(".local.md"),
            "AIDA.md should name the .local.md convention so Claude Code reads it"
        );
        assert!(
            body.to_lowercase().contains("append"),
            "AIDA.md should specify append-merge semantics"
        );
    }

    #[test]
    fn test_project_type_labels() {
        assert_eq!(ProjectType::Rust.label(), "Rust");
        assert_eq!(ProjectType::Python.label(), "Python");
        assert_eq!(ProjectType::Generic.label(), "Generic");
    }

    #[test]
    fn test_diff_slice_claude_md_present_import() {
        // trace:FR-1-027 | ai:claude
        let actual = "# CLAUDE.md\n\nFoo bar.\n\n@.claude/AIDA.md\n\n## Project\n";
        let expected = "# CLAUDE.md\n\n@.claude/AIDA.md\n\n## Project overview\n";
        let slice = aida_managed_diff_slice(Path::new("CLAUDE.md"), expected, actual);
        assert!(matches!(slice, DiffSlice::Match));
    }

    #[test]
    fn test_diff_slice_claude_md_missing_import() {
        let actual = "# CLAUDE.md\n\nFoo bar.\n\n## Project\n";
        let expected = "# CLAUDE.md\n\n@.claude/AIDA.md\n";
        let slice = aida_managed_diff_slice(Path::new("CLAUDE.md"), expected, actual);
        match slice {
            DiffSlice::MarkerMissing { message } => {
                assert!(message.contains("@.claude/AIDA.md"));
            }
            other => panic!("expected MarkerMissing, got {:?}", other),
        }
    }

    #[test]
    fn test_diff_slice_agents_md_block_match() {
        let block = "<!-- AIDA-AUTOGEN-BEGIN -->\nfoo\n<!-- AIDA-AUTOGEN-END -->";
        let actual = format!("# user content above\n{}\n# user content below", block);
        let expected = format!("# different preamble\n{}\n# different postamble", block);
        let slice = aida_managed_diff_slice(Path::new("AGENTS.md"), &expected, &actual);
        assert!(matches!(slice, DiffSlice::Match));
    }

    #[test]
    fn test_diff_slice_agents_md_block_diverged() {
        let actual_block = "<!-- AIDA-AUTOGEN-BEGIN -->\nold body\n<!-- AIDA-AUTOGEN-END -->";
        let expected_block = "<!-- AIDA-AUTOGEN-BEGIN -->\nnew body\n<!-- AIDA-AUTOGEN-END -->";
        let actual = format!("user1\n{}\nuser2", actual_block);
        let expected = format!("DIFFERENT\n{}\nUSER STUFF", expected_block);
        let slice = aida_managed_diff_slice(Path::new("AGENTS.md"), &expected, &actual);
        match slice {
            DiffSlice::SliceDiff {
                expected: e,
                actual: a,
                ..
            } => {
                assert!(e.contains("new body") && !e.contains("DIFFERENT"));
                assert!(a.contains("old body") && !a.contains("user1"));
            }
            other => panic!("expected SliceDiff, got {:?}", other),
        }
    }

    #[test]
    fn test_diff_slice_agents_md_user_opted_out() {
        // No AIDA-AUTOGEN markers on disk → user opted out, treat as match.
        let actual = "fully user-owned, no markers";
        let expected = "<!-- AIDA-AUTOGEN-BEGIN -->\nfoo\n<!-- AIDA-AUTOGEN-END -->";
        let slice = aida_managed_diff_slice(Path::new("AGENTS.md"), expected, actual);
        assert!(matches!(slice, DiffSlice::Match));
    }

    #[test]
    fn test_diff_slice_settings_json_key_reorder_is_match() {
        // trace:BUG-1-066 | ai:claude
        let expected = r#"{
            "hooks": {
                "PreToolUse": [{"matcher": "Bash", "hooks": []}],
                "PostToolUse": [{"matcher": "Bash", "hooks": []}]
            },
            "statusLine": {
                "type": "command",
                "command": "aida statusline"
            }
        }"#;
        // Same semantic content, different JSON key ordering everywhere.
        let actual = r#"{
            "statusLine": {
                "command": "aida statusline",
                "type": "command"
            },
            "hooks": {
                "PostToolUse": [{"hooks": [], "matcher": "Bash"}],
                "PreToolUse": [{"hooks": [], "matcher": "Bash"}]
            }
        }"#;
        let slice = aida_managed_diff_slice(Path::new(".claude/settings.json"), expected, actual);
        assert!(
            matches!(slice, DiffSlice::Match),
            "key reordering must not surface as drift"
        );
    }

    #[test]
    fn test_diff_slice_settings_json_real_drift() {
        // Real semantic drift: user changed the statusLine command.
        let expected = r#"{
            "hooks": {
                "PreToolUse": [],
                "PostToolUse": [],
                "SessionStart": []
            },
            "statusLine": {"type": "command", "command": "aida statusline"}
        }"#;
        let actual = r#"{
            "hooks": {
                "PreToolUse": [],
                "PostToolUse": [],
                "SessionStart": []
            },
            "statusLine": {"type": "command", "command": "echo hi"}
        }"#;
        let slice = aida_managed_diff_slice(Path::new(".claude/settings.json"), expected, actual);
        match slice {
            DiffSlice::SliceDiff {
                expected,
                actual,
                note,
            } => {
                assert!(note.contains("AIDA-managed JSON slots"));
                assert!(expected.contains("aida statusline"));
                assert!(actual.contains("echo hi"));
                // Only the differing slot should appear, not the others.
                assert!(expected.contains("/statusLine"));
                assert!(!expected.contains("/hooks/PreToolUse"));
            }
            other => panic!("expected SliceDiff, got {:?}", other),
        }
    }

    #[test]
    fn test_diff_slice_settings_json_invalid_falls_back() {
        let slice = aida_managed_diff_slice(
            Path::new(".claude/settings.json"),
            "{ valid: \"json\" }",
            "not json at all",
        );
        assert!(matches!(slice, DiffSlice::FullDiff { .. }));
    }

    #[test]
    fn test_diff_slice_other_files_full_diff() {
        let actual = "line one\n";
        let expected = "line one\nline two\n";
        let slice = aida_managed_diff_slice(Path::new(".claude/skills/foo.md"), expected, actual);
        match slice {
            DiffSlice::FullDiff { .. } => {}
            other => panic!("expected FullDiff, got {:?}", other),
        }
    }

    #[test]
    fn test_pre_commit_hook_scaffolded_and_works() {
        use std::process::Command;
        let temp_dir = TempDir::new().unwrap();

        // Helper to run git commands with cleared parent git environment variables
        let run_git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.args(args);
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            let status = cmd.status().unwrap();
            assert!(status.success(), "git command {:?} failed", args);
        };

        // Initialize git
        run_git(&["init"]);

        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();

        let preview = scaffolder.preview(&store);

        // Ensure .git/hooks/pre-commit is in the preview artifacts
        let pre_commit_art = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".git/hooks/pre-commit"));
        assert!(
            pre_commit_art.is_some(),
            "pre-commit hook should be scaffolded"
        );

        // Apply the scaffolding
        scaffolder.apply(&preview).unwrap();

        let hook_path = temp_dir.path().join(".git/hooks/pre-commit");
        assert!(hook_path.exists(), "pre-commit hook file should exist");

        // Setup dummy git configs for commit
        run_git(&["config", "user.email", "test@aida.dev"]);
        run_git(&["config", "user.name", "AIDA Test"]);

        // Write a test .gitignore file
        std::fs::write(
            temp_dir.path().join(".gitignore"),
            "target/\n.aida-store/\n",
        )
        .unwrap();

        // Make it executable
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Helper to run hook with cleared parent git environment variables
        let run_hook = |env_var: Option<(&str, &str)>| -> std::process::Output {
            // Windows cannot execute POSIX hook scripts directly as Win32 programs;
            // Git for Windows runs them through its shell. trace:BUG-346 | ai:codex
            let mut cmd = if cfg!(windows) {
                let mut cmd = Command::new("sh");
                cmd.arg(&hook_path);
                cmd
            } else {
                Command::new(&hook_path)
            };
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            if let Some((k, v)) = env_var {
                cmd.env(k, v);
            }
            cmd.output().unwrap()
        };

        // Verify that running the hook with no staged files exits 0
        let output = run_hook(None);
        assert!(
            output.status.success(),
            "hook should succeed when no files staged"
        );

        // 1. Stage a normal (non-ignored) file
        let source_path = temp_dir.path().join("main.rs");
        std::fs::write(&source_path, "fn main() {}").unwrap();

        run_git(&["add", "main.rs", ".gitignore"]);

        // Run the hook, should succeed!
        let output = run_hook(None);
        assert!(
            output.status.success(),
            "hook should succeed on non-ignored source file"
        );

        // 2. Stage a gitignored file
        let ignored_dir = temp_dir.path().join("target");
        std::fs::create_dir_all(&ignored_dir).unwrap();
        let ignored_file = ignored_dir.join("debug.log");
        std::fs::write(&ignored_file, "build log").unwrap();

        run_git(&["add", "-f", "target/debug.log"]);

        // Run the hook, should fail!
        let output = run_hook(None);
        println!("HOOK ATTEMPT STATUS: {:?}", output.status.code());
        println!(
            "HOOK ATTEMPT STDOUT: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        println!(
            "HOOK ATTEMPT STDERR: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success(),
            "hook should refuse gitignored file"
        );

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("is gitignored"),
            "error message should say file is gitignored"
        );
        assert!(
            stderr.contains("substrate-as-bouncer.md"),
            "error message should refer to discipline guide"
        );

        // 3. Test bypass via environment variable
        let output = run_hook(Some(("AIDA_ALLOW_INTERMEDIATE", "1")));
        assert!(
            output.status.success(),
            "hook should succeed when AIDA_ALLOW_INTERMEDIATE=1 is set"
        );

        // 4. Test bypass via .aida-store branch exemption
        // Create an aida-store branch
        run_git(&["checkout", "-b", "aida-store"]);

        let output = run_hook(None);
        assert!(
            output.status.success(),
            "hook should succeed when on aida-store branch"
        );
    }

    #[test]
    fn git_hooks_scaffold_into_linked_worktree_git_dir() {
        let temp_dir = TempDir::new().unwrap();
        let main = temp_dir.path().join("main");
        let linked = temp_dir.path().join("linked");
        std::fs::create_dir(&main).unwrap();

        run_git_in(&main, &["init"]);
        run_git_in(&main, &["config", "user.email", "test@aida.dev"]);
        run_git_in(&main, &["config", "user.name", "AIDA Test"]);
        std::fs::write(main.join("README.md"), "main\n").unwrap();
        run_git_in(&main, &["add", "README.md"]);
        run_git_in(&main, &["commit", "-m", "initial"]);
        run_git_in(
            &main,
            &["worktree", "add", linked.to_str().unwrap(), "-b", "linked"],
        );

        assert!(
            linked.join(".git").is_file(),
            "linked worktree uses .git file"
        );

        let mut scaffolder = Scaffolder::new(linked.clone(), ScaffoldConfig::default());
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        let pre_commit_artifact = preview
            .artifacts
            .iter()
            .find(|a| a.path == Path::new(".git/hooks/pre-commit"))
            .expect("pre-commit hook artifact should be present");
        assert_eq!(
            pre_commit_artifact.file_status,
            FileStatus::New,
            "linked worktree hook status should inspect the resolved git hook path"
        );

        scaffolder.apply(&preview).unwrap();
        let hook_path = resolved_git_path(&linked, "hooks/pre-commit");
        assert!(
            hook_path.is_file(),
            "hook should be written to resolved git hook path {}",
            hook_path.display()
        );
        assert!(
            !linked.join(".git/hooks/pre-commit").exists(),
            "scaffolding must not try to write through the .git pointer file"
        );
    }

    #[test]
    fn git_hooks_scaffold_into_submodule_git_dir() {
        let temp_dir = TempDir::new().unwrap();
        let lib = temp_dir.path().join("lib");
        let super_repo = temp_dir.path().join("super");
        std::fs::create_dir(&lib).unwrap();
        std::fs::create_dir(&super_repo).unwrap();

        run_git_in(&lib, &["init"]);
        run_git_in(&lib, &["config", "user.email", "test@aida.dev"]);
        run_git_in(&lib, &["config", "user.name", "AIDA Test"]);
        std::fs::write(lib.join("lib.txt"), "lib\n").unwrap();
        run_git_in(&lib, &["add", "lib.txt"]);
        run_git_in(&lib, &["commit", "-m", "initial lib"]);

        run_git_in(&super_repo, &["init"]);
        run_git_in(&super_repo, &["config", "user.email", "test@aida.dev"]);
        run_git_in(&super_repo, &["config", "user.name", "AIDA Test"]);
        run_git_in(
            &super_repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                lib.to_str().unwrap(),
                "modules/lib",
            ],
        );
        let submodule = super_repo.join("modules/lib");
        assert!(submodule.join(".git").is_file(), "submodule uses .git file");

        let mut scaffolder = Scaffolder::new(submodule.clone(), ScaffoldConfig::default());
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let hook_path = resolved_git_path(&submodule, "hooks/pre-commit");
        assert!(
            hook_path.is_file(),
            "hook should be written to submodule git hook path {}",
            hook_path.display()
        );
        assert!(
            !submodule.join(".git/hooks/pre-commit").exists(),
            "scaffolding must not traverse the submodule .git pointer file"
        );
    }

    #[test]
    fn test_pre_commit_intermediate_gate_allows_tracked_ignored_template_masters() {
        use std::process::Command;
        let temp_dir = TempDir::new().unwrap();

        let run_git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.args(args);
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            cmd.env_remove("AIDA_ALLOW_INTERMEDIATE");
            let status = cmd.status().unwrap();
            assert!(status.success(), "git command {:?} failed", args);
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@aida.dev"]);
        run_git(&["config", "user.name", "AIDA Test"]);

        let hook_body = crate::templates::EMBEDDED_TEMPLATES
            .get("hooks/aida-pre-commit.sh")
            .copied()
            .expect("embedded pre-commit template");
        let hook_path = temp_dir.path().join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
        std::fs::write(&hook_path, hook_body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let run_hook = || -> std::process::Output {
            let mut cmd = if cfg!(windows) {
                let mut cmd = Command::new("sh");
                cmd.arg(&hook_path);
                cmd
            } else {
                Command::new(&hook_path)
            };
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            cmd.env_remove("AIDA_ALLOW_INTERMEDIATE");
            cmd.output().unwrap()
        };

        std::fs::write(
            temp_dir.path().join(".gitignore"),
            "target/\naida-core/templates/.aida/discipline/*\n",
        )
        .unwrap();
        let template_dir = temp_dir.path().join("aida-core/templates/.aida/discipline");
        std::fs::create_dir_all(&template_dir).unwrap();
        let template_file = template_dir.join("substrate-as-bouncer.md");
        std::fs::write(&template_file, "tracked template master\n").unwrap();

        // Seed the template master as already tracked source. New ignored paths
        // still need the bouncer below. trace:BUG-1088 | ai:codex
        run_git(&["add", ".gitignore"]);
        run_git(&[
            "add",
            "-f",
            "aida-core/templates/.aida/discipline/substrate-as-bouncer.md",
        ]);
        run_git(&[
            "commit",
            "--no-verify",
            "-m",
            "chore: seed tracked ignored template master",
        ]);

        std::fs::write(&template_file, "edited tracked template master\n").unwrap();
        run_git(&[
            "add",
            "aida-core/templates/.aida/discipline/substrate-as-bouncer.md",
        ]);
        let output = run_hook();
        assert!(
            output.status.success(),
            "tracked ignored template master edit must pass: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let ignored_dir = temp_dir.path().join("target");
        std::fs::create_dir_all(&ignored_dir).unwrap();
        std::fs::write(ignored_dir.join("debug.log"), "runtime output\n").unwrap();
        run_git(&["add", "-f", "target/debug.log"]);

        let output = run_hook();
        assert!(
            !output.status.success(),
            "newly staged ignored runtime output must still be refused"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("target/debug.log is gitignored"),
            "refusal should name the ignored runtime file; got: {stderr}"
        );
    }

    // trace:BUG-766 | ai:claude
    // Store bulk-write version floor. A stale installed aida binary (whose
    // `git_ops` predates the guard and therefore commits WITHOUT the
    // AIDA_STORE_WRITE_GUARD marker) must not be able to land a bulk
    // objects/ rewrite — the mechanism behind the deferred-shelf wipes.
    // The guarded binary's own commit path (`git_ops::commit`, which tags
    // the marker on its git subprocess) must still pass, as must a small
    // targeted unguarded write (an old binary may read + touch single
    // specs, just never mass-rewrite).
    #[test]
    fn test_pre_commit_store_bulk_write_guard() {
        use std::process::Command;
        let temp_dir = TempDir::new().unwrap();
        // Name the repo dir like the real store worktree so the hook's
        // store special-case (pwd contains "/.aida-store") engages.
        let store_root = temp_dir.path().join(".aida-store");
        std::fs::create_dir_all(&store_root).unwrap();

        let run_git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.args(args);
            cmd.current_dir(&store_root);
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            cmd.env_remove("AIDA_ALLOW_INTERMEDIATE");
            let status = cmd.status().unwrap();
            assert!(status.success(), "git command {:?} failed", args);
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@aida.dev"]);
        run_git(&["config", "user.name", "AIDA Test"]);

        // Install the real scaffolded hook from the embedded template.
        let hook_body = crate::templates::EMBEDDED_TEMPLATES
            .get("hooks/aida-pre-commit.sh")
            .copied()
            .expect("embedded pre-commit template");
        let hook_path = store_root.join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
        std::fs::write(&hook_path, hook_body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // A store-shaped tree: metadata.yaml plus a bulk batch of object
        // files (above the default floor of 10).
        std::fs::write(store_root.join("metadata.yaml"), "name: test\n").unwrap();
        let objects = store_root.join("objects").join("TASK").join("000");
        std::fs::create_dir_all(&objects).unwrap();
        // trace:BUG-2490 | ai:codex — committed fixtures use valid requirement YAML.
        for i in 0..12 {
            std::fs::write(
                objects.join(format!("TASK-{i}.yaml")),
                serde_yaml::to_string(&crate::models::Requirement::new(
                    format!("TASK-{i}"),
                    String::new(),
                ))
                .unwrap(),
            )
            .unwrap();
        }
        run_git(&["add", "-A"]);

        // Raw `git commit` simulates the stale binary: no marker on the
        // subprocess env. The bulk write must be REFUSED with a message.
        let raw_commit = |msg: &str| -> std::process::Output {
            let mut cmd = crate::test_git::git_command();
            cmd.args(["commit", "-m", msg]);
            cmd.current_dir(&store_root);
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            cmd.env_remove("AIDA_ALLOW_INTERMEDIATE");
            cmd.env_remove("AIDA_STORE_WRITE_GUARD");
            cmd.env_remove("AIDA_STORE_GUARD_FLOOR");
            cmd.output().unwrap()
        };
        let output = raw_commit("chore: update 12 requirements");
        assert!(
            !output.status.success(),
            "unguarded bulk store commit must be refused"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("refusing bulk requirements-store write"),
            "refusal must explain itself; got: {stderr}"
        );

        // The guarded binary's commit path tags the marker → allowed.
        let committed =
            crate::git_ops::commit(&store_root, "chore: update 12 requirements").unwrap();
        assert!(committed, "guarded bulk store commit must land");

        // A small targeted write from the stale binary stays allowed.
        std::fs::write(objects.join("TASK-0.yaml"), "id: TASK-0\nstatus: done\n").unwrap();
        run_git(&["add", "-A"]);
        let output = raw_commit("update TASK-0");
        assert!(
            output.status.success(),
            "small unguarded store commit must still pass: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // trace:BUG-624 | ai:claude
    // The item-5 `///`-trace gate must scope to the STAGED DIFF (added lines),
    // not whole staged files: a commit that merely TOUCHES a file carrying
    // pre-existing `///` trace debt must PASS (else agents reach for --no-verify,
    // which also skips the advisor-code-gate); a commit that ADDS a new `///`
    // SPEC-ID line must still be REJECTED. Exercises the REAL scaffolded hook.
    #[test]
    fn test_pre_commit_doc_trace_gate_scopes_to_staged_diff() {
        use std::process::Command;
        let temp_dir = TempDir::new().unwrap();

        let run_git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.args(args);
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            let status = cmd.status().unwrap();
            assert!(status.success(), "git command {:?} failed", args);
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@aida.dev"]);
        run_git(&["config", "user.name", "AIDA Test"]);

        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let hook_path = temp_dir.path().join(".git/hooks/pre-commit");
        assert!(hook_path.exists(), "pre-commit hook file should exist");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let run_hook = || -> std::process::Output {
            let mut cmd = if cfg!(windows) {
                let mut cmd = Command::new("sh");
                cmd.arg(&hook_path);
                cmd
            } else {
                Command::new(&hook_path)
            };
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            cmd.output().unwrap()
        };

        // A source file carrying PRE-EXISTING `///` trace debt (a doc comment
        // with a SPEC-ID — exactly what predates the gate). The literal token is
        // assembled at runtime so this very test file does not itself trip the
        // gate / the CI source-doc-trace lint.
        let bad_marker = format!("/// {}TASK-999 | ai:claude", "trace:");
        let src = format!("{bad_marker}\npub fn legacy() {{}}\n");
        let file = temp_dir.path().join("legacy.rs");
        std::fs::write(&file, &src).unwrap();
        run_git(&["add", "legacy.rs"]);
        // Land the debt WITHOUT the hook (it would reject the freshly-added line;
        // here we are simulating debt that predates the gate).
        run_git(&["commit", "--no-verify", "-m", "seed: pre-existing /// debt"]);

        // 1. A commit that merely TOUCHES the debt-bearing file (adds an
        //    unrelated plain-`//` line) but adds NO new `///` marker → PASS.
        let touched = format!("{src}// unrelated change\n");
        std::fs::write(&file, &touched).unwrap();
        run_git(&["add", "legacy.rs"]);
        let output = run_hook();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "touching a file with pre-existing /// debt (adding none) must PASS; stderr: {stderr}"
        );
        run_git(&["commit", "--no-verify", "-m", "touch (no new marker)"]);

        // 2. A commit that ADDS a NEW `///` SPEC-ID line → REJECTED.
        let new_bad = format!("/// {}BUG-624 demo\npub fn fresh() {{}}\n", "trace:");
        let with_new = format!("{touched}{new_bad}");
        std::fs::write(&file, &with_new).unwrap();
        run_git(&["add", "legacy.rs"]);
        let output = run_hook();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "adding a new /// SPEC-ID line must be REJECTED; stderr: {stderr}"
        );
        assert!(
            stderr.contains("doc comment") || stderr.contains("user-facing"),
            "rejection should carry the same /// guidance; stderr: {stderr}"
        );
    }

    // trace:TASK-503 | ai:antigravity
    // Verifies the pre-commit hook's auto-fmt section reformats and re-stages
    // a fmt-drifty Rust file so CI's `cargo fmt --all -- --check` cannot fail
    // on local commits. Origin: three fmt-CI failures in one session on
    // 2026-05-23 (BUG-360, TASK-497, TASK-490) — the substrate-as-bouncer fix.
    #[test]
    fn test_pre_commit_hook_runs_cargo_fmt_on_staged_rust_files() {
        use std::process::Command;
        let temp_dir = TempDir::new().unwrap();

        let run_git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.args(args);
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            let status = cmd.status().unwrap();
            assert!(status.success(), "git command {:?} failed", args);
        };

        run_git(&["init"]);

        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let hook_path = temp_dir.path().join(".git/hooks/pre-commit");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Minimal Cargo project so `cargo fmt --all` has something to format.
        std::fs::write(
            temp_dir.path().join("Cargo.toml"),
            "[package]\nname = \"fmt-test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"fmt-test\"\npath = \"src/main.rs\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(temp_dir.path().join("src")).unwrap();

        // Deliberately fmt-drifty: missing spaces, packed statements.
        let messy = "fn main(){let x=1;let y=2;println!(\"{}\",x+y);}\n";
        std::fs::write(temp_dir.path().join("src/main.rs"), messy).unwrap();
        std::fs::write(temp_dir.path().join(".gitignore"), "target/\n").unwrap();

        run_git(&["config", "user.email", "test@aida.dev"]);
        run_git(&["config", "user.name", "AIDA Test"]);
        run_git(&["add", "src/main.rs", "Cargo.toml", ".gitignore"]);

        // Run the hook directly.
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("sh");
            c.arg(&hook_path);
            c
        } else {
            Command::new(&hook_path)
        };
        cmd.current_dir(temp_dir.path());
        for (key, _) in std::env::vars() {
            if key.starts_with("GIT_") {
                cmd.env_remove(&key);
            }
        }
        let output = cmd.output().unwrap();

        // Skip the test (don't fail) if cargo or rustfmt aren't on PATH —
        // the hook's --check branch returns non-zero, but if cargo itself
        // can't run we shouldn't claim a regression.
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("command not found") || stderr.contains("rustfmt") {
            eprintln!("skipping: cargo/rustfmt unavailable in test env: {stderr}");
            return;
        }

        assert!(
            output.status.success(),
            "hook should succeed (cargo fmt re-formats and re-stages). stderr: {stderr}"
        );

        let after = std::fs::read_to_string(temp_dir.path().join("src/main.rs")).unwrap();
        assert_ne!(
            after, messy,
            "src/main.rs should have been reformatted by the hook"
        );
        // rustfmt produces multi-line output for this packed code.
        assert!(
            after.lines().count() > 1,
            "reformatted file should be multi-line, got: {after:?}"
        );
    }

    // trace:TASK-135 | ai:claude
    // Verifies the pre-commit hook's substrate-as-bouncer gate rejects a
    // SPEC-ID trace marker on a `///` doc comment (which clap would leak into
    // `--help`), and lets a plain `//` trace comment through. Catches the
    // "both-at-once trap" (TASK-268 / BUG-227) at the moment of writing rather
    // than minutes later in CI (source_doc_comments_carry_no_trace_token).
    #[test]
    fn test_pre_commit_hook_rejects_trace_marker_on_doc_comment() {
        use std::process::Command;
        let temp_dir = TempDir::new().unwrap();

        let run_git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.args(args);
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            let status = cmd.status().unwrap();
            assert!(status.success(), "git command {:?} failed", args);
        };

        run_git(&["init"]);

        let config = ScaffoldConfig::default();
        let mut scaffolder = Scaffolder::new(temp_dir.path().to_path_buf(), config);
        let store = create_test_store();
        let preview = scaffolder.preview(&store);
        scaffolder.apply(&preview).unwrap();

        let hook_path = temp_dir.path().join(".git/hooks/pre-commit");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        std::fs::create_dir_all(temp_dir.path().join("src")).unwrap();
        std::fs::write(temp_dir.path().join(".gitignore"), "target/\n").unwrap();
        run_git(&["config", "user.email", "test@aida.dev"]);
        run_git(&["config", "user.name", "AIDA Test"]);

        let run_hook = || {
            let mut cmd = if cfg!(windows) {
                let mut c = Command::new("sh");
                c.arg(&hook_path);
                c
            } else {
                Command::new(&hook_path)
            };
            cmd.current_dir(temp_dir.path());
            for (key, _) in std::env::vars() {
                if key.starts_with("GIT_") {
                    cmd.env_remove(&key);
                }
            }
            cmd.output().unwrap()
        };

        // Offending: a `trace:` marker on a `///` doc comment leaks into --help.
        let bad = "/// trace:STORY-1 | ai:claude\npub fn foo() {}\n";
        std::fs::write(temp_dir.path().join("src/leaky.rs"), bad).unwrap();
        run_git(&["add", "src/leaky.rs", ".gitignore"]);

        let output = run_hook();
        assert!(
            !output.status.success(),
            "hook must reject a `///` doc comment carrying a trace marker"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The gate now scopes to the staged DIFF (added lines), so it names the
        // offending file plus the offending added line content (BUG-624 changed
        // the surface from a whole-file `file:line:` grep to a diff scan).
        assert!(
            stderr.contains("src/leaky.rs:") && stderr.contains("/// trace:STORY-1"),
            "rejection should name the offending file + added line, got: {stderr}"
        );

        // Fix: a plain `//` trace comment is the correct form — must pass the gate.
        let good = "// trace:STORY-1 | ai:claude\npub fn foo() {}\n";
        std::fs::write(temp_dir.path().join("src/leaky.rs"), good).unwrap();
        run_git(&["add", "src/leaky.rs"]);

        let output = run_hook();
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The fmt step may warn if cargo/rustfmt is unavailable; the trace gate
        // is independent of it, so assert only that no trace offender fired.
        assert!(
            !stderr.contains("SPEC-ID trace marker") && !stderr.contains("Offending lines"),
            "plain `//` trace comment must not trip the doc-comment gate, got: {stderr}"
        );
    }
}
