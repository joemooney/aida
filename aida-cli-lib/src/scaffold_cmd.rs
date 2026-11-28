//! `aida scaffold` command cluster (FR-0260 / FR-1-027 / FR-1-028 / FR-1-047 /
//! BUG-1-065 / BUG-718 / FR-0315).
//!
//! Scaffolding management: re-scaffold skills/commands/hooks and the discipline
//! pack, `scaffold status` / `scaffold diff` (drift report + HTML report), and
//! `scaffold upgrade` (idempotent apply with `--refresh` / `--force` / `--prune`
//! and AIDA-block / managed-slot merges). The shared scaffold helpers
//! (`ensure_discipline_pack_scaffold`, `scaffold_memory_pack`,
//! `check_scaffold_status`, `add_aida_gitignore_entries`, …) stay in `main.rs`
//! and are reached via `crate::`. Extracted verbatim from `main.rs` (SPIKE-78);
//! no behavior change.

use crate::{cli, manual, permissions, prompts, report_and_prune_obe_scaffold, run, scaffold_cmd};

use crate::cli::ScaffoldCommand;
use aida_core::{
    check_scaffold_status, FileStatus, RequirementsStore, ScaffoldConfig, Scaffolder, Storage,
};
use anyhow::{Context, Result};
use clap::Parser;
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "scaffold_cmd_args.rs"]
pub(crate) mod scaffold_cmd_args;
pub(crate) use scaffold_cmd_args::*;

// trace:FR-0260 | ai:claude:high
pub(crate) fn handle_scaffold_command(
    cmd: &ScaffoldCommand,
    storage: &Storage,
    db_path: &std::path::Path,
) -> Result<()> {
    match cmd {
        ScaffoldCommand::Status {
            project_root,
            verbose,
            report,
            output,
        } => {
            let store = storage.load()?;
            let root = project_root
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

            if !root.exists() {
                return Err(anyhow::anyhow!(
                    "Project root does not exist: {}",
                    root.display()
                ));
            }

            // trace:BUG-1639 | ai:claude
            let config = crate::init_cmd::scaffold_config_for_project(&root);
            let status = check_scaffold_status(&store, &root, &config, db_path);

            // Existing per-vendor packs remain maintained for compatibility;
            // make their legacy status visible even when clean.
            // trace:TASK-1519 | ai:codex
            let legacy_packs: Vec<_> = [
                (".codex/skills", "Codex"),
                (".antigravity/skills", "Antigravity"),
            ]
            .into_iter()
            .filter(|(path, _)| {
                std::fs::symlink_metadata(root.join(path)).is_ok_and(|m| m.file_type().is_dir())
            })
            .map(|(path, vendor)| format!("{vendor}: {path}"))
            .collect();
            if !legacy_packs.is_empty() {
                println!("Legacy skill packs maintained: {}", legacy_packs.join(", "));
            }

            // Generate HTML report if requested
            if *report {
                let html = generate_scaffold_html_report(&store, &root, &config, db_path, &status)?;
                if let Some(output_path) = output {
                    std::fs::write(output_path, &html)?;
                    println!(
                        "{} Scaffold report generated: {}",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                        output_path.display()
                    );
                } else {
                    println!("{}", html);
                }
                return Ok(());
            }

            if status.is_current {
                println!(
                    "{} Scaffold is up to date",
                    crate::glyph(crate::glyphs::Glyph::Check).green()
                );
            } else {
                println!(
                    "{} Scaffold drift detected",
                    crate::glyph(crate::glyphs::Glyph::Warning).yellow()
                );
            }

            println!();
            println!(
                "  {} matching, {} modified, {} missing, {} extra",
                status.matching.len().to_string().green(),
                status.modified.len().to_string().yellow(),
                status.missing.len().to_string().red(),
                status.extra.len().to_string().blue()
            );

            if *verbose {
                if !status.matching.is_empty() {
                    println!();
                    println!("{}:", "Matching".green());
                    for path in &status.matching {
                        println!(
                            "  {} {}",
                            crate::glyph(crate::glyphs::Glyph::Check),
                            path.display()
                        );
                    }
                }

                if !status.modified.is_empty() {
                    println!();
                    println!("{}:", "Modified".yellow());
                    for (path, file_status) in &status.modified {
                        match file_status {
                            FileStatus::Modified {
                                expected_lines,
                                actual_lines,
                            } => {
                                println!(
                                    "  ~ {} (expected {} lines, found {})",
                                    path.display(),
                                    expected_lines,
                                    actual_lines
                                );
                            }
                            _ => {
                                println!("  ~ {}", path.display());
                            }
                        }
                    }
                }

                if !status.missing.is_empty() {
                    println!();
                    println!("{}:", "Missing".red());
                    for path in &status.missing {
                        println!(
                            "  {} {}",
                            crate::glyph(crate::glyphs::Glyph::Cross),
                            path.display()
                        );
                    }
                }

                if !status.extra.is_empty() {
                    println!();
                    println!("{} (not from scaffold):", "Extra".blue());
                    for path in &status.extra {
                        println!("  + {}", path.display());
                    }
                }
            }
        }

        ScaffoldCommand::Preview { project_root } => {
            let store = storage.load()?;
            let root = project_root
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

            // trace:BUG-1639 | ai:claude
            let config = crate::init_cmd::scaffold_config_for_project(&root);
            let mut scaffolder =
                Scaffolder::with_database(root.clone(), config, db_path.to_path_buf());
            let preview = scaffolder.preview(&store);

            println!("{} Scaffold preview for: {}", "📁".blue(), root.display());
            println!();

            for artifact in &preview.artifacts {
                let exists =
                    aida_core::scaffolding::resolve_artifact_path(&root, &artifact.path).exists();
                let status = if exists { "exists" } else { "new" };
                println!(
                    "  {} {} ({})",
                    if exists { "~" } else { "+" },
                    artifact.path.display(),
                    status
                );
            }

            println!();
            println!(
                "Total: {} files ({} new, {} existing)",
                preview.artifacts.len(),
                preview
                    .artifacts
                    .iter()
                    .filter(|a| !root.join(&a.path).exists())
                    .count(),
                preview
                    .artifacts
                    .iter()
                    .filter(|a| root.join(&a.path).exists())
                    .count()
            );
        }

        ScaffoldCommand::Apply {
            project_root,
            force,
            dry_run,
            prune,
        } => {
            let store = storage.load()?;
            let root = project_root
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

            // trace:BUG-1639 | ai:claude
            let config = crate::init_cmd::scaffold_config_for_project(&root);
            let mut scaffolder =
                Scaffolder::with_database(root.clone(), config, db_path.to_path_buf());

            if *dry_run {
                println!(
                    "{} Dry run - no files will be modified",
                    crate::glyph(crate::glyphs::Glyph::InfoAlt).blue()
                );
                println!();
            }

            // trace:STORY-1741 | ai:claude
            let preview = scaffolder.preview_for_write(&store)?;
            // Records on every exit, including an early IO error.
            // trace:TASK-1503 | ai:claude
            let skill_recorder =
                aida_core::scaffolding::SkillDeliveryRecorder::new(&root, &preview, !*dry_run);

            let mut created = 0usize;
            let mut updated = 0usize;
            let mut unchanged = 0usize;
            let mut skipped = 0usize;
            let mut would_create = 0usize;
            let mut would_update = 0usize;

            for artifact in &preview.artifacts {
                let full_path =
                    aida_core::scaffolding::resolve_artifact_path(&root, &artifact.path);

                // BUG-718: never write through a symlink — in the AIDA dev repo
                // the scaffold files are symlinks into aida-core/templates/ and
                // std::fs::write would corrupt the source master. Skip + warn.
                // trace:BUG-718 | ai:claude
                // BUG-1645: nor through a symlinked skill directory (or skill
                // pack directory) the user owns. trace:BUG-1645 | ai:claude
                if let Some((link, target)) = aida_core::scaffolding::symlink_blocking_write(
                    &root,
                    &artifact.path,
                    &full_path,
                ) {
                    if link == full_path {
                        println!(
                            "  {} {} → {} (skipped — symlink; writing would corrupt the target; {})",
                            crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                            artifact.path.display(),
                            target.display(),
                            aida_core::scaffolding::SYMLINK_SKIP_REMEDY
                        );
                    } else {
                        println!(
                            "  {} {} (skipped — {} is a symlinked directory → {}; not writing through it; {})",
                            crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                            artifact.path.display(),
                            link.strip_prefix(&root).unwrap_or(&link).display(),
                            target.display(),
                            aida_core::scaffolding::SYMLINK_SKIP_REMEDY
                        );
                    }
                    skipped += 1;
                    continue;
                }

                let exists = full_path.exists();

                if exists && !force && !dry_run {
                    if artifact.path == std::path::Path::new(".git/hooks/pre-commit") {
                        let is_managed = if let Ok(content) = std::fs::read_to_string(&full_path) {
                            content.contains("AIDA Generated")
                                || content.contains("Generated by AIDA")
                        } else {
                            false
                        };
                        if is_managed {
                            // It is AIDA-managed, so do NOT skip. We want to update it!
                        } else {
                            println!(
                                "  {} {} (skipped - exists and contains custom user edits, use --force to overwrite)",
                                crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                                artifact.path.display()
                            );
                            skipped += 1;
                            continue;
                        }
                    } else {
                        println!(
                            "  {} {} (skipped - exists, use --force to overwrite)",
                            "~".yellow(),
                            artifact.path.display()
                        );
                        skipped += 1;
                        continue;
                    }
                }

                // Detect "no-op" updates: file exists and content already
                // matches what we'd write. Lets us tell the user "0 files
                // needed updating" instead of "all files updated".
                let already_matches = exists
                    && std::fs::read_to_string(&full_path)
                        .map(|actual| artifact_text_matches(&actual, &artifact.content))
                        .unwrap_or(false);

                // BUG-2009: a matching hook git skips (no executable bit) is
                // not unchanged; it is rewritten below with 0755.
                // trace:BUG-2009 | ai:claude
                if already_matches
                    && !crate::requirements_cli::hook_artifact_needs_mode(
                        &artifact.path,
                        &full_path,
                    )
                {
                    unchanged += 1;
                    continue;
                }

                if !*dry_run {
                    if let Some(parent) = full_path.parent() {
                        std::fs::create_dir_all(parent).with_context(|| {
                            format!(
                                "creating scaffold directory for {} at {}",
                                artifact.path.display(),
                                parent.display()
                            )
                        })?;
                    }
                    // trace:BUG-2009 | ai:claude
                    // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
                    crate::requirements_cli::write_scaffold_artifact(
                        &artifact.path,
                        &full_path,
                        &artifact.content,
                    )
                    .with_context(|| {
                        format!(
                            "writing scaffold artifact {} to {}",
                            artifact.path.display(),
                            full_path.display()
                        )
                    })?;
                }

                let action = if exists { "updated" } else { "created" };
                println!(
                    "  {} {} ({})",
                    if exists { "~" } else { "+" },
                    artifact.path.display(),
                    action
                );
                if *dry_run {
                    if exists {
                        would_update += 1;
                    } else {
                        would_create += 1;
                    }
                } else if exists {
                    updated += 1;
                } else {
                    created += 1;
                }
            }

            // trace:TASK-1503 | ai:claude
            drop(skill_recorder);

            println!();
            if *dry_run {
                let total_changes = would_create + would_update;
                if total_changes == 0 {
                    println!(
                        "{} Already up to date — {} file(s) match templates exactly, nothing would change.",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                        unchanged
                    );
                } else {
                    println!(
                        "{} Dry run: would create {}, update {} ({} unchanged, {} skipped).",
                        crate::glyph(crate::glyphs::Glyph::InfoAlt).blue(),
                        would_create,
                        would_update,
                        unchanged,
                        skipped
                    );
                }
            } else {
                let total_changes = created + updated;
                if total_changes == 0 && skipped == 0 {
                    println!(
                        "{} Already up to date — {} file(s) match templates exactly, nothing changed.",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                        unchanged
                    );
                } else {
                    println!(
                        "{} Scaffold applied: {} created, {} updated, {} unchanged{}.",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                        created,
                        updated,
                        unchanged,
                        if skipped > 0 {
                            format!(", {} skipped (use --force)", skipped)
                        } else {
                            String::new()
                        }
                    );
                }
            }

            // BUG-298 / BUG-719: surface (and with --prune, remove) obsolete
            // `aida-*` files this AIDA version no longer ships. Symlinks and
            // non-`aida-` files are never touched (see the detector).
            report_and_prune_obe_scaffold(&root, *prune, *dry_run, "aida scaffold apply --prune");
        }

        // trace:FR-0269 - Template extraction command | ai:claude:high
        ScaffoldCommand::Extract { output, force } => {
            use aida_core::templates::TemplateLoader;

            let dest = output.clone().unwrap_or_else(|| {
                // trace:TASK-1513 | ai:claude
                // trace:TASK-1553 | ai:codex
                aida_core::home::config_dir()
                    .map(|p| {
                        #[cfg(test)]
                        crate::test_home::assert_hermetic(&p);
                        p
                    })
                    .map(|p| p.join("aida/templates"))
                    .unwrap_or_else(|| std::path::PathBuf::from("templates"))
            });

            println!(
                "{} Extracting embedded templates to: {}",
                "📦".blue(),
                dest.display()
            );

            // Create the destination directory if it doesn't exist
            if !dest.exists() {
                std::fs::create_dir_all(&dest)?;
            }

            let loader = TemplateLoader::new();
            let templates = loader.list_templates();

            let mut extracted = 0;
            let mut skipped = 0;

            for key in &templates {
                let full_path = dest.join(key);

                // Check if file exists and skip unless force
                if full_path.exists() && !force {
                    println!("  {} {} (skipped - exists)", "~".yellow(), key);
                    skipped += 1;
                    continue;
                }

                // Create parent directories if needed
                if let Some(parent) = full_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }

                // Load from embedded and write to disk WITH the AIDA-Generated
                // header so the file round-trips cleanly via `scaffold status`
                // (i.e. user can extract → cp into project → status reports
                // clean, instead of "modified" because the bare embedded bytes
                // have no header). trace:BUG-1-034 | ai:claude
                let mut temp_loader = TemplateLoader::new();
                if let Some(content) = temp_loader.load(key) {
                    let wrapped = aida_core::scaffolding::wrap_with_aida_header(
                        std::path::Path::new(key),
                        &content,
                    );
                    std::fs::write(&full_path, &wrapped)?;
                    println!("  {} {} (extracted)", "+".green(), key);
                    extracted += 1;
                }
            }

            println!();
            println!(
                "{} Extracted {} templates ({} skipped)",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                extracted,
                skipped
            );

            if skipped > 0 && !force {
                println!("  Use --force to overwrite existing files");
            }
        }
        ScaffoldCommand::CodexPrompts { dest, force } => {
            // BUG-1095/BUG-1118: Codex CLI 0.142+ does not discover
            // ~/.codex/prompts as custom slash commands. Do not keep
            // populating a dead global surface on modern Codex; direct AIDA
            // launches use render_codex_command_prompt instead.
            // trace:BUG-1095 | ai:codex
            // trace:BUG-1118 | ai:codex
            if let Some(version) = crate::scaffold_cmd::installed_codex_version() {
                if aida_core::scaffolding::codex_prompts::codex_prompt_dir_is_undiscoverable(
                    version,
                ) {
                    println!(
                        "{} Codex {}.{}.{} does not discover ~/.codex/prompts as `/aida-*` slash commands; skipping legacy prompt scaffold.",
                        crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                        version.0,
                        version.1,
                        version.2,
                    );
                    println!(
                        "  use the project's `.agents/skills/` via `/skills` or `$aida-*`, or run the matching `aida ...` CLI verb directly"
                    );
                    println!(
                        "  prune any old install with `rm -rf ~/.codex/prompts` or delete its `aida-*.md` and `*.aida-bak` files"
                    );
                    return Ok(());
                }
            }
            let dest_dir = match dest {
                Some(d) => d.clone(),
                None => crate::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot resolve home directory"))?
                    .join(".codex")
                    .join("prompts"),
            };
            let outcome =
                aida_core::scaffolding::codex_prompts::scaffold_codex_prompts(&dest_dir, *force)?;
            println!(
                "{} Codex prompt bodies at {}",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                dest_dir.display()
            );
            println!(
                "  note: current Codex interactive sessions use the project's `.agents/skills/` via `/skills` or `$aida-*`; `~/.codex/prompts` is not advertised as `/aida-*` slash commands"
            );
            println!(
                "  written: {}   skipped (already present): {}",
                outcome.written.len(),
                outcome.skipped_existing.len()
            );
            if !outcome.excluded.is_empty() {
                println!("  excluded (Claude-specific — not ported):");
                for (name, reason) in &outcome.excluded {
                    println!("    - {} — {}", name.cyan(), reason.dimmed());
                }
            }
            if !outcome.skipped_existing.is_empty() {
                println!(
                    "  {} re-run with --force to overwrite existing prompt files",
                    "·".dimmed()
                );
            }
        }

        // trace:STORY-831 | ai:codex
        ScaffoldCommand::UserInstructions { refresh } => {
            crate::scaffold_user_aida_instructions(*refresh)?;
        }

        // trace:TASK-1170 | ai:claude
        ScaffoldCommand::Refresh { project_root, dest } => {
            let root = project_root
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            if !root.exists() {
                anyhow::bail!("Project root does not exist: {}", root.display());
            }
            let packs = crate::scaffold_refresh::refresh_agent_packs(&root, dest.as_deref())?;
            crate::scaffold_refresh::print_refresh_summary(&packs);
            // A memory-lane project stays a memory lane: no discipline pack,
            // type protocols, or permission setup. trace:BUG-1662 | ai:claude
            if crate::scaffold_refresh::is_memory_lane(&root) {
                println!(
                    "  {} memory-lane project: refreshed only the memory-lane skills and AGENTS.md block (no discipline pack, type protocols, or permission setup).",
                    crate::glyph(crate::glyphs::Glyph::Info).cyan()
                );
                return Ok(());
            }
            // A minimal-footprint project installs only what minimal init installs:
            // no discipline pack, type protocols, or permission setup.
            // trace:TASK-1536 | ai:agy
            if crate::scaffold_refresh::is_minimal(&root) {
                println!(
                    "  {} minimal-footprint project: refreshed only minimal setup (no discipline pack, type protocols, or permission setup).",
                    crate::glyph(crate::glyphs::Glyph::Info).cyan()
                );
                return Ok(());
            }
            let seeded = crate::protocol_cmd::seed_missing_protocols(storage)?;
            if seeded > 0 {
                println!("  {} seeded {seeded} missing type protocol(s)", "+".green());
            }
            // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
            crate::ensure_contained_reviewer_config(&root)?;
            // TASK-1233: refresh is an existing-project setup pass too. Keep
            // it read-only unless an interactive operator accepts the same
            // contained-posture repair offered by `aida init`.
            // Codex config follows the saved agent selection. trace:STORY-2838 | ai:claude
            crate::config_cmd::maybe_offer_permission_posture_fix(
                &root,
                crate::init_cmd::read_enabled_agent_selection(&root)
                    .is_none_or(|selection| selection.codex),
            )?;
        }

        ScaffoldCommand::Upgrade {
            project_root,
            dry_run,
            force,
            prune,
            only,
        } => {
            // trace:FR-1-028 | ai:claude
            if let Some(crate::cli::ScaffoldUpgradeOnly::GitHooks) = only {
                return run_scaffold_upgrade_git_hooks_at(project_root.as_deref(), *dry_run);
            }
            let root = upgrade_project_root(project_root.as_deref())?;
            let store = storage.load()?;

            // trace:BUG-1639 | ai:claude
            let mut scaffolder = aida_core::scaffolding::Scaffolder::with_database(
                root.clone(),
                crate::init_cmd::scaffold_config_for_project(&root),
                db_path.to_path_buf(),
            );
            // trace:STORY-1741 | ai:claude
            let preview = scaffolder.preview_for_write(&store)?;
            run_scaffold_upgrade(&root, &preview, *dry_run, *force, *prune)?;
            // BUG-014: an older config gets the contained egress allowlist.
            // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
            if crate::ensure_contained_allowed_hosts(&root, *dry_run)? {
                println!(
                    "  {} {} [contained] allowed_hosts to the project config",
                    "+".green(),
                    if *dry_run { "would add" } else { "added" }
                );
            }
        }
        ScaffoldCommand::Diff {
            path,
            project_root,
            no_color,
            context,
            list,
        } => {
            // trace:FR-1-027 | ai:claude
            let store = storage.load()?;
            let root = project_root
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            if !root.exists() {
                anyhow::bail!("Project root does not exist: {}", root.display());
            }

            // trace:BUG-1639 | ai:claude
            let config = crate::init_cmd::scaffold_config_for_project(&root);
            // Use with_database so our preview matches what `scaffold status`
            // produces — without the db_path the scaffolder renders CLAUDE.md
            // / AGENTS.md against legacy defaults, which then "drifts" against
            // a fresh `aida init` for purely cosmetic reasons.
            let mut scaffolder = aida_core::scaffolding::Scaffolder::with_database(
                root.clone(),
                config.clone(),
                db_path.to_path_buf(),
            );
            let preview = scaffolder.preview(&store);

            // Resolve which artifacts to diff. When `path` is given, restrict
            // to that one entry (error if not in the manifest); else walk all
            // artifacts and diff any whose on-disk content differs.
            // Exit codes per FR-1-027: 0=clean, 1=drift, 2=usage error.
            let targets: Vec<&aida_core::scaffolding::ScaffoldArtifact> = match path {
                Some(p) => {
                    let needle = p.clone();
                    match preview.artifacts.iter().find(|a| a.path == needle) {
                        Some(matched) => vec![matched],
                        None => {
                            eprintln!(
                                "Error: {} is not a scaffolded file (run `aida scaffold status` to see what is)",
                                needle.display()
                            );
                            std::process::exit(2);
                        }
                    }
                }
                None => preview.artifacts.iter().collect(),
            };

            let any_drift = print_scaffold_diffs(&root, &targets, *context, *no_color, *list)?;
            if any_drift {
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

/// What `scaffold upgrade` should do for a single artifact, computed from
/// its category + drift state.
// trace:FR-1-028 | ai:claude
enum UpgradeAction {
    /// File missing on disk — create it.
    Create,
    /// File exists, drifted — full overwrite. Templates by default;
    /// anything when `--force`.
    Overwrite,
    /// File exists with AIDA-AUTOGEN markers and the block content is
    /// drifted — rewrite just the marked block, preserve user content
    /// outside the markers.
    RewriteAidaBlock,
    /// CLAUDE.md exists but is missing the `@.claude/AIDA.md` import line.
    /// Insert it, preserving everything else.
    // trace:BUG-1-065 | ai:claude
    InsertClaudeImport,
    /// ManagedMerge file with AIDA-owned slot drift — replace just the
    /// declared slots, preserve everything else verbatim. The `Vec`
    /// records what changed for the per-row UI.
    // trace:FR-1-047 | ai:claude
    SlotMerge {
        changes: Vec<aida_core::SlotChange>,
        merged: serde_json::Value,
    },
    /// File exists, drifted, but the file is user-owned (Seed without
    /// markers) — log and skip.
    LeaveAlone,
    /// File exists and matches — silent count.
    None,
}

/// Pick an upgrade action for a managed-merge file by parsing both the
/// on-disk JSON and the AIDA-rendered template, then running them
/// through `slot_merge`. Falls back to `LeaveAlone` if either side fails
/// to parse — bad JSON should be a user-facing error from elsewhere
/// (e.g. `scaffold status` / `scaffold diff`), not a silent overwrite.
// trace:FR-1-047 | ai:claude
fn decide_managed_merge(
    relative_path: &std::path::Path,
    on_disk_path: &std::path::Path,
    expected_content: &str,
) -> UpgradeAction {
    let actual_text = match std::fs::read_to_string(on_disk_path) {
        Ok(s) => s,
        Err(_) => return UpgradeAction::LeaveAlone,
    };
    let actual_json: serde_json::Value = match serde_json::from_str(&actual_text) {
        Ok(v) => v,
        Err(_) => return UpgradeAction::LeaveAlone,
    };
    let expected_json: serde_json::Value = match serde_json::from_str(expected_content) {
        Ok(v) => v,
        Err(_) => return UpgradeAction::LeaveAlone,
    };
    // trace:BUG-2395 | ai:claude
    let (merged, changes) =
        aida_core::scaffolding::managed_slot_merge(relative_path, &actual_json, &expected_json);
    if changes.is_empty() {
        UpgradeAction::None
    } else {
        UpgradeAction::SlotMerge { changes, merged }
    }
}

/// Replace the content between `<!-- AIDA-AUTOGEN-BEGIN -->` and
/// `<!-- AIDA-AUTOGEN-END -->` in `actual` with the corresponding block
/// from `expected`. Preserves everything outside the markers verbatim.
/// Falls back to `actual` if either side is missing markers (defensive
/// — caller should only invoke this when both have markers).
// trace:FR-1-028 | ai:claude
fn rewrite_aida_block(actual: &str, expected: &str) -> String {
    use aida_core::scaffolding::extract_aida_block;
    let Some(actual_block) = extract_aida_block(actual) else {
        return actual.to_string();
    };
    let Some(expected_block) = extract_aida_block(expected) else {
        return actual.to_string();
    };
    // Replace the first occurrence of the actual block with the expected
    // block. Both extract_aida_block returns are slices of the original
    // strings (between markers), so we can match-replace inside `actual`.
    actual.replacen(actual_block, expected_block, 1)
}

/// Compare AIDA-owned content, mirroring `report.rs::file_matches_for_status`.
/// README.md is user-owned; CLAUDE.md checks its import and AGENTS.md checks
/// the managed block when present. Templates compare whole content and
/// managed-merge files compare AIDA-owned slots.
// trace:FR-1-028 | ai:claude
fn file_matches_artifact(path: &std::path::Path, actual: &str, expected: &str) -> bool {
    // trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
    if aida_core::scaffolding::is_user_owned_seed(path) {
        return true;
    }
    use aida_core::FileCategory;
    match FileCategory::from_path(path) {
        FileCategory::Seed => {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            match name {
                // CLAUDE.md drift = missing the @.claude/AIDA.md import line.
                // Mirrors `seed_matches` in aida-core/src/report.rs.
                // trace:BUG-1-065 | ai:claude
                "CLAUDE.md" => aida_core::scaffolding::claude_md_has_import(actual),
                "AGENTS.md" => {
                    match aida_core::scaffolding::extract_aida_block(actual) {
                        // markers present → AIDA owns the block content
                        Some(a) => match aida_core::scaffolding::extract_aida_block(expected) {
                            Some(e) => aida_core::scaffolding::generated_text_matches(a, e),
                            None => true,
                        },
                        // markers absent → user opted out, fully their file
                        None => true,
                    }
                }
                _ => aida_core::scaffolding::generated_text_matches(actual, expected),
            }
        }
        FileCategory::Template => aida_core::scaffolding::generated_text_matches(actual, expected),
        FileCategory::ManagedMerge => {
            // Slot-equality: parse both sides as JSON and compare just the
            // AIDA-owned slots. User keys outside the slots don't trigger
            // drift. Mirrors `report.rs::managed_merge_matches` and what
            // `scaffold upgrade` actually applies. trace:FR-1-047
            use serde_json::Value;
            let Ok(av): Result<Value, _> = serde_json::from_str(actual) else {
                return aida_core::scaffolding::generated_text_matches(actual, expected);
            };
            let Ok(ev): Result<Value, _> = serde_json::from_str(expected) else {
                return aida_core::scaffolding::generated_text_matches(actual, expected);
            };
            let slots = aida_core::scaffolding::slots_for_file(path);
            if slots.is_empty() {
                aida_core::scaffolding::generated_text_matches(actual, expected)
            } else {
                slots.iter().all(|s| {
                    // trace:BUG-2395 | ai:claude
                    aida_core::scaffolding::managed_slot_matches(
                        path,
                        s,
                        av.pointer(s),
                        ev.pointer(s),
                    )
                })
            }
        }
    }
}

// The apply no-op path and status path must use the same newline contract.
// trace:BUG-1555 | ai:codex
fn artifact_text_matches(actual: &str, expected: &str) -> bool {
    aida_core::scaffolding::generated_text_matches(actual, expected)
}

#[cfg(test)]
mod bug1555_tests {
    use super::artifact_text_matches;

    #[test]
    fn scaffold_noop_ignores_checkout_newlines_but_not_edits() {
        assert!(artifact_text_matches("one\r\ntwo\r\n", "one\ntwo\n"));
        assert!(!artifact_text_matches("one\r\nchanged\r\n", "one\ntwo\n"));
    }
}

#[cfg(test)]
mod task1503_tests {
    use super::run_scaffold_upgrade;
    use aida_core::scaffolding::{ScaffoldConfig, Scaffolder};

    fn preview(root: &std::path::Path) -> (Scaffolder, aida_core::ScaffoldPreview) {
        let mut scaffolder = Scaffolder::new(root.to_path_buf(), ScaffoldConfig::default());
        let preview = scaffolder.preview(&aida_core::RequirementsStore::default());
        (scaffolder, preview)
    }

    /// `aida scaffold upgrade` (even `--force`) never recreates a delivered
    /// skill the user deleted, and records the deletion as an opt-out.
    // trace:TASK-1503 | ai:claude
    #[test]
    fn scaffold_upgrade_respects_deleted_delivered_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (scaffolder, p) = preview(root);
        scaffolder.apply(&p).unwrap();
        let codex = root.join(".agents/skills"); // trace:BUG-1639 | ai:claude
        std::fs::remove_dir_all(codex.join("aida-commit")).unwrap();

        for force in [false, true] {
            let (_, p) = preview(root);
            run_scaffold_upgrade(root, &p, false, force, false).unwrap();
            assert!(!codex.join("aida-commit").exists(), "force={force}");
        }
        let m = aida_core::scaffolding::refresh::read_skill_manifest(&codex)
            .unwrap()
            .unwrap();
        assert!(m.opted_out.contains("aida-commit"));
    }
}

/// The `--project-root` of `aida scaffold upgrade`, or the working
/// directory; it must exist.
// trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
fn upgrade_project_root(project_root: Option<&std::path::Path>) -> Result<std::path::PathBuf> {
    let root = project_root
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    if !root.exists() {
        anyhow::bail!("Project root does not exist: {}", root.display());
    }
    Ok(root)
}

/// `aida scaffold upgrade --only git-hooks` from either dispatch path (with
/// or without a resolvable store): one place resolves the root and runs it.
// trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
pub(crate) fn run_scaffold_upgrade_git_hooks_at(
    project_root: Option<&std::path::Path>,
    dry_run: bool,
) -> Result<()> {
    run_scaffold_upgrade_git_hooks(&upgrade_project_root(project_root)?, dry_run)
}

/// `aida scaffold upgrade --only git-hooks`: back up and replace only the
/// stale AIDA-generated git hooks (the ones a store write refuses), and
/// make every AIDA hook git would skip for lack of an executable bit 0755.
// trace:BUG-1977 trace:BUG-2009 | ai:claude
pub(crate) fn run_scaffold_upgrade_git_hooks(
    project_root: &std::path::Path,
    dry_run: bool,
) -> Result<()> {
    let report = aida_core::git_ops::refresh_stale_aida_hooks(project_root, dry_run)?;
    // BUG-2003: core.hooksPath is followed, so say when that leaves the
    // repository's own git metadata. trace:BUG-2003 | ai:claude
    if let Some((hooks, git_dir)) = &report.hooks_dir_outside_git_dir {
        println!(
            "Note: core.hooksPath points this repository's git hooks at {}, outside its git \
             directory {}. A change there applies to every repository that uses that \
             directory, and if it is tracked, the backups show up as untracked files.",
            hooks.display(),
            git_dir.display()
        );
    }
    if report.refreshed.is_empty() && report.manual.is_empty() {
        println!(
            "No stale AIDA git hooks: every AIDA-generated hook matches this build and is \
             executable."
        );
        return Ok(());
    }
    // trace:BUG-2009 | ai:claude
    for hook in &report.refreshed {
        let line = match (&hook.backup, dry_run) {
            (Some(backup), true) => format!(
                "Would replace the `{}` hook ({}); stale copy would be saved to {}",
                hook.name,
                hook.path.display(),
                backup.display()
            ),
            (Some(backup), false) => format!(
                "Replaced the `{}` hook ({}); stale copy saved to {}",
                hook.name,
                hook.path.display(),
                backup.display()
            ),
            (None, true) => format!(
                "Would make the `{}` hook ({}) executable (0755)",
                hook.name,
                hook.path.display()
            ),
            (None, false) => format!(
                "Made the `{}` hook ({}) executable (0755)",
                hook.name,
                hook.path.display()
            ),
        };
        let skipped = if hook.not_executable && hook.backup.is_some() {
            if dry_run {
                "; it is not executable, so git skips it: it would be set to 0755"
            } else {
                "; it was not executable, so git skipped it: now 0755"
            }
        } else if hook.not_executable && dry_run {
            "; git skips it until then"
        } else if hook.not_executable {
            "; git was skipping it"
        } else {
            ""
        };
        println!("{line}{skipped}");
    }
    if dry_run {
        println!("Dry run: nothing was written.");
    }
    if !report.manual.is_empty() {
        // The list goes to stdout too: agent-mode errors keep one line.
        for hook in &report.manual {
            println!(
                "Needs manual action: the `{}` hook ({}): {}",
                hook.name,
                hook.path.display(),
                hook.reason
            );
        }
        let names = report
            .manual
            .iter()
            .map(|h| format!("`{}`", h.name))
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "stale AIDA-generated git hook(s) {names} need manual action (listed above); store \
             writes stay refused until they are fixed"
        );
    }
    Ok(())
}

/// Category-aware scaffold upgrade. For each artifact, decide what to do
/// based on its `FileCategory` and current drift state, then either
/// write or leave alone. Output is grouped by category with per-file
/// detail only for files that actually need attention or changed.
///
/// Strategies:
///   - Template + drifted/missing → overwrite/create
///   - Template + matching        → no-op (no message)
///   - Seed + missing             → create
///   - Seed + drifted             → leave alone (user owns; drift expected)
///   - Seed + matching            → no-op
///   - ManagedMerge + missing     → create
///   - ManagedMerge + drifted     → v1: leave alone with a "deferred" note
///   - ManagedMerge + matching    → no-op
///
/// `--force` overrides the per-category strategy and overwrites every
/// drifted file regardless of category (parity with `apply --force`,
/// just with cleaner output).
///
// trace:FR-1-028 | ai:claude
pub(crate) fn run_scaffold_upgrade(
    project_root: &std::path::Path,
    preview: &aida_core::ScaffoldPreview,
    dry_run: bool,
    force: bool,
    prune: bool,
) -> Result<()> {
    use aida_core::FileCategory;
    use std::path::PathBuf;

    // A caller may hand in a preview it built itself.
    // trace:STORY-1741 | ai:claude
    aida_core::scaffolding::refuse_in_adopted_worktree(project_root)?;

    #[derive(Default)]
    struct CategoryStats {
        upgraded: Vec<PathBuf>,
        // A current hook rewritten only to make it executable (BUG-2009).
        // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
        made_executable: Vec<PathBuf>,
        created: Vec<PathBuf>,
        left_alone: Vec<PathBuf>,
        // BUG-718: files skipped because they are symlinks — writing would
        // follow the link and corrupt the source-of-truth master (the dev
        // repo dogfoods its templates this way). (on-disk path, link target).
        symlinked: Vec<(PathBuf, PathBuf)>,
        unchanged: usize,
    }

    // Records on every exit, including an early IO error.
    // trace:TASK-1503 | ai:claude
    let skill_recorder =
        aida_core::scaffolding::SkillDeliveryRecorder::new(project_root, preview, !dry_run);
    let mut by_cat: std::collections::BTreeMap<&str, CategoryStats> =
        std::collections::BTreeMap::new();

    for artifact in &preview.artifacts {
        let cat = artifact.category();
        let cat_label = cat.label();
        let stats = by_cat.entry(cat_label).or_default();

        let on_disk_path =
            aida_core::scaffolding::resolve_artifact_path(project_root, &artifact.path);

        // BUG-718: never write *through* a symlink. In the AIDA dev repo the
        // scaffold files under .claude/ are per-file symlinks into
        // aida-core/templates/ (the source-of-truth masters); std::fs::write
        // follows the link and would corrupt the master. Skip + warn instead,
        // for every category/action, in dry-run and for real.
        // trace:BUG-718 | ai:claude
        // BUG-1645: the same for a symlinked skill (or skill pack) directory.
        // trace:BUG-1645 | ai:claude
        if let Some((link, target)) = aida_core::scaffolding::symlink_blocking_write(
            project_root,
            &artifact.path,
            &on_disk_path,
        ) {
            let target = if link == on_disk_path {
                target
            } else {
                PathBuf::from(format!(
                    "{} (via symlinked directory {})",
                    target.display(),
                    link.strip_prefix(project_root).unwrap_or(&link).display()
                ))
            };
            stats.symlinked.push((artifact.path.clone(), target));
            continue;
        }

        let exists = on_disk_path.exists();
        // Use content-equality directly rather than `artifact.file_status`
        // — there's a pre-existing bug in `check_file_status` where files
        // with YAML frontmatter (skills, commands) report Modified even
        // when they're byte-identical, because the header's stored
        // checksum is computed against the post-frontmatter body but the
        // expected checksum is computed against the full raw_content.
        // `aida scaffold status` already sidesteps this with content
        // equality; matching that behavior here. The underlying bug is
        // tracked separately so file_status can be made trustworthy.
        // trace:FR-1-028 | ai:claude
        // User-owned seeds have no bytes to compare or decode.
        // trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
        let drifted = if aida_core::scaffolding::is_user_owned_seed(&artifact.path)
            && on_disk_path.is_file()
        {
            false
        } else if exists {
            match std::fs::read_to_string(&on_disk_path) {
                Ok(actual) => !file_matches_artifact(&artifact.path, &actual, &artifact.content),
                Err(_) => true,
            }
        } else {
            // Missing isn't drift — handled separately as "create".
            false
        };

        // Decide action per category. Two special cases for v1.1+ work:
        // - AGENTS.md (Seed) with AIDA-AUTOGEN markers gets a block-only
        //   rewrite (FR-1-035) — preserves user content outside the
        //   block.
        // - Managed-merge files (settings.json, .mcp.json) with drift
        //   in any AIDA-owned slot get a slot-merge (FR-1-047) — replace
        //   only the declared slots, preserve every other key verbatim.
        // BUG-2009: a matching hook git skips (no executable bit) is
        // rewritten with 0755, not left as current. trace:BUG-2009 | ai:claude
        let needs_mode = exists
            && crate::requirements_cli::hook_artifact_needs_mode(&artifact.path, &on_disk_path);
        let action = if !exists {
            UpgradeAction::Create
        } else if force && aida_core::scaffolding::is_user_owned_seed(&artifact.path) {
            // Explicit replacement remains available even though authored seed
            // content is not managed drift. Ordinary upgrades preserve it.
            // trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
            UpgradeAction::Overwrite
        } else if !drifted && needs_mode {
            UpgradeAction::Overwrite
        } else if !drifted {
            UpgradeAction::None
        } else if force {
            UpgradeAction::Overwrite
        } else {
            match cat {
                FileCategory::Template => UpgradeAction::Overwrite,
                FileCategory::Seed => {
                    let name = artifact
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    let actual_text = std::fs::read_to_string(&on_disk_path).ok();
                    match name {
                        "AGENTS.md"
                            if actual_text
                                .as_deref()
                                .and_then(aida_core::scaffolding::extract_aida_block)
                                .is_some() =>
                        {
                            UpgradeAction::RewriteAidaBlock
                        }
                        "CLAUDE.md"
                            if !actual_text
                                .as_deref()
                                .map(aida_core::scaffolding::claude_md_has_import)
                                .unwrap_or(true) =>
                        {
                            // The only AIDA-managed bit of CLAUDE.md is the
                            // import line; if it's missing we can fix that
                            // surgically without touching anything else.
                            // trace:BUG-1-065 | ai:claude
                            UpgradeAction::InsertClaudeImport
                        }
                        _ => UpgradeAction::LeaveAlone,
                    }
                }
                FileCategory::ManagedMerge => {
                    decide_managed_merge(&artifact.path, &on_disk_path, &artifact.content)
                }
            }
        };

        match action {
            UpgradeAction::Create => {
                if !dry_run {
                    if let Some(parent) = on_disk_path.parent() {
                        std::fs::create_dir_all(parent).with_context(|| {
                            format!(
                                "creating scaffold directory for {} at {}",
                                artifact.path.display(),
                                parent.display()
                            )
                        })?;
                    }
                    // trace:BUG-2009 | ai:claude
                    // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
                    crate::requirements_cli::write_scaffold_artifact(
                        &artifact.path,
                        &on_disk_path,
                        &artifact.content,
                    )
                    .with_context(|| {
                        format!(
                            "writing scaffold artifact {} to {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                }
                stats.created.push(artifact.path.clone());
            }
            UpgradeAction::Overwrite => {
                if !dry_run {
                    if let Some(parent) = on_disk_path.parent() {
                        std::fs::create_dir_all(parent).with_context(|| {
                            format!(
                                "creating scaffold directory for {} at {}",
                                artifact.path.display(),
                                parent.display()
                            )
                        })?;
                    }
                    // trace:BUG-2009 | ai:claude
                    // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
                    crate::requirements_cli::write_scaffold_artifact(
                        &artifact.path,
                        &on_disk_path,
                        &artifact.content,
                    )
                    .with_context(|| {
                        format!(
                            "writing scaffold artifact {} to {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                }
                // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
                if !drifted && needs_mode {
                    stats.made_executable.push(artifact.path.clone());
                } else {
                    stats.upgraded.push(artifact.path.clone());
                }
            }
            UpgradeAction::RewriteAidaBlock => {
                if !dry_run {
                    let actual = std::fs::read_to_string(&on_disk_path).with_context(|| {
                        format!(
                            "reading scaffold artifact {} at {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                    let merged = rewrite_aida_block(&actual, &artifact.content);
                    std::fs::write(&on_disk_path, merged).with_context(|| {
                        format!(
                            "writing scaffold artifact {} to {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                }
                stats.upgraded.push(artifact.path.clone());
            }
            UpgradeAction::InsertClaudeImport => {
                // trace:BUG-1-065 | ai:claude
                if !dry_run {
                    let actual = std::fs::read_to_string(&on_disk_path).with_context(|| {
                        format!(
                            "reading scaffold artifact {} at {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                    let updated = aida_core::scaffolding::insert_claude_md_import(&actual);
                    std::fs::write(&on_disk_path, updated).with_context(|| {
                        format!(
                            "writing scaffold artifact {} to {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                }
                stats.upgraded.push(artifact.path.clone());
            }
            UpgradeAction::SlotMerge { changes, merged } => {
                // trace:FR-1-047 | ai:claude
                if !dry_run {
                    let pretty = serde_json::to_string_pretty(&merged)?;
                    std::fs::write(&on_disk_path, pretty + "\n").with_context(|| {
                        format!(
                            "writing scaffold artifact {} to {}",
                            artifact.path.display(),
                            on_disk_path.display()
                        )
                    })?;
                }
                stats.upgraded.push(artifact.path.clone());
                // Surface the per-slot diff inline since it's the most
                // useful signal for a managed-merge upgrade.
                for ch in &changes {
                    let kind = match ch.kind {
                        aida_core::SlotChangeKind::Replaced => {
                            crate::glyph(crate::glyphs::Glyph::FlowQueued)
                                .cyan()
                                .to_string()
                        }
                        aida_core::SlotChangeKind::Added => "+".green().to_string(),
                    };
                    eprintln!(
                        "      {}   {}: {} {}",
                        " ".repeat(0),
                        artifact.path.display().to_string().dimmed(),
                        kind,
                        ch.slot
                    );
                }
            }
            UpgradeAction::LeaveAlone => {
                stats.left_alone.push(artifact.path.clone());
            }
            UpgradeAction::None => {
                stats.unchanged += 1;
            }
        }
    }

    // trace:TASK-1503 | ai:claude
    drop(skill_recorder);

    // Render. One block per category, in the same order as the SPIKE
    // doc + the FileCategory enum (template → seed → managed-merge).
    let order = ["template", "seed", "managed-merge"];
    let mut total_changes = 0usize;
    for cat in order {
        let Some(stats) = by_cat.get(cat) else {
            continue;
        };
        let header = match cat {
            "template" => "Templates (AIDA-owned)".cyan().bold(),
            "seed" => "Seed (user-owned post-init)".yellow().bold(),
            "managed-merge" => "Managed-merge (slot-shared)".magenta().bold(),
            _ => cat.normal().bold(),
        };
        println!("\n{}", header);
        if !stats.created.is_empty() {
            println!("  {} {} created:", "+".green().bold(), stats.created.len());
            for p in &stats.created {
                println!("      + {}", p.display());
            }
            total_changes += stats.created.len();
        }
        if !stats.upgraded.is_empty() {
            let verb = if force { "overwritten" } else { "upgraded" };
            println!(
                "  {} {} {}:",
                crate::glyph(crate::glyphs::Glyph::FlowQueued).cyan().bold(),
                stats.upgraded.len(),
                verb
            );
            for p in &stats.upgraded {
                println!(
                    "      {} {}",
                    crate::glyph(crate::glyphs::Glyph::FlowQueued),
                    p.display()
                );
            }
            total_changes += stats.upgraded.len();
        }
        // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
        if !stats.made_executable.is_empty() {
            println!(
                "  {} {} made executable (git skips a hook without the executable bit):",
                crate::glyph(crate::glyphs::Glyph::FlowQueued).cyan().bold(),
                stats.made_executable.len(),
            );
            for p in &stats.made_executable {
                println!(
                    "      {} {}",
                    crate::glyph(crate::glyphs::Glyph::FlowQueued),
                    p.display()
                );
            }
            total_changes += stats.made_executable.len();
        }
        if !stats.left_alone.is_empty() {
            let why = match cat {
                "seed" => "user-owned; drift expected. Edit by hand or `apply --force`",
                "managed-merge" => {
                    "slot-merge deferred (FR-1-028 v2). Edit by hand or `apply --force`"
                }
                _ => "left alone",
            };
            println!(
                "  {} {} drifted, left alone ({}):",
                "·".yellow(),
                stats.left_alone.len(),
                why
            );
            for p in &stats.left_alone {
                println!("      · {}", p.display());
            }
        }
        if !stats.symlinked.is_empty() {
            // BUG-718: these were skipped to protect a source-of-truth master.
            println!(
                "  {} {} skipped — symlink into another tree; writing would corrupt the target (NOT written; {}):",
                crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
                stats.symlinked.len(),
                aida_core::scaffolding::SYMLINK_SKIP_REMEDY
            );
            for (path, target) in &stats.symlinked {
                println!(
                    "      {} {} → {}",
                    "⤳".yellow(),
                    path.display(),
                    target.display()
                );
            }
        }
        if stats.unchanged > 0 {
            println!(
                "  {} {} matching (no action needed)",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                stats.unchanged
            );
        }
    }

    let total_symlinked: usize = by_cat.values().map(|s| s.symlinked.len()).sum();

    println!();
    if dry_run {
        println!(
            "{} Dry run — {} file(s) would change. Re-run without --dry-run to apply.",
            "→".cyan().bold(),
            total_changes
        );
    } else if total_changes == 0 {
        println!(
            "{} Scaffold up to date — nothing to do.",
            crate::glyph(crate::glyphs::Glyph::Check).green().bold()
        );
    } else {
        println!(
            "{} {} file(s) changed.",
            crate::glyph(crate::glyphs::Glyph::Check).green().bold(),
            total_changes
        );
    }
    if total_symlinked > 0 {
        println!(
            "{} {} symlinked file(s) skipped to protect their targets (this is expected in the AIDA dev repo).",
            crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
            total_symlinked
        );
    }

    // BUG-719: surface (and with --prune, remove) obsolete `aida-*` files a
    // prior binary may have left behind or resurrected — matches `scaffold
    // apply`, so upgrade is also a complete drift-fixing path.
    report_and_prune_obe_scaffold(
        project_root,
        prune,
        dry_run,
        "aida scaffold upgrade --prune",
    );
    Ok(())
}

/// Walk the resolved artifact set, diffing each against its on-disk copy.
/// Returns true if any drift was emitted (so the caller can set exit code).
/// Files that are missing on disk are reported as a single header + note,
/// not as a full diff (the unified-diff format isn't useful when actual is
/// empty / nonexistent — `aida scaffold status` already covers that case).
// trace:FR-1-027 | ai:claude
fn print_scaffold_diffs(
    project_root: &std::path::Path,
    artifacts: &[&aida_core::scaffolding::ScaffoldArtifact],
    context_lines: usize,
    no_color: bool,
    list_only: bool,
) -> Result<bool> {
    use aida_core::DiffSlice;

    if no_color {
        colored::control::set_override(false);
    }

    let mut any_drift = false;
    let mut printed_count = 0;
    for artifact in artifacts {
        let full_path = aida_core::scaffolding::resolve_artifact_path(project_root, &artifact.path);
        // Check ownership before decoding. A README may use another encoding
        // or be a user-owned link; neither has managed content to compare.
        // trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
        if aida_core::scaffolding::is_user_owned_seed(&artifact.path)
            && (full_path.is_file()
                || aida_core::scaffolding::symlink_blocking_write(
                    project_root,
                    &artifact.path,
                    &full_path,
                )
                .is_some())
        {
            continue;
        }
        let actual_result = std::fs::read_to_string(&full_path);

        // Resolve drift state via the slice helper so CLAUDE.md (presence-
        // only) and AGENTS.md (AUTOGEN-block-only) get scoped properly.
        // Missing-file handling stays in this layer because the slice helper
        // doesn't see the filesystem. trace:FR-1-027 | ai:claude
        let slice = match &actual_result {
            Ok(actual) => {
                aida_core::aida_managed_diff_slice(&artifact.path, &artifact.content, actual)
            }
            Err(_) => {
                // Single-file mode: explicit user asked for this path → surface.
                // Bulk mode also reports a missing README seed: status marks
                // it missing and upgrade creates it, without replacing any
                // existing authored README.
                // trace:BUG-A65B4BF5902D469995F816EFD3A27661-001 | ai:codex
                let category = artifact.category();
                let surface = artifacts.len() == 1
                    || matches!(category, aida_core::FileCategory::Template)
                    || aida_core::scaffolding::is_user_owned_seed(&artifact.path);
                if !surface {
                    continue;
                }
                if list_only {
                    println!("{}", artifact.path.display());
                } else {
                    println!(
                        "{}",
                        format!("# {} is missing on disk", artifact.path.display()).yellow()
                    );
                }
                any_drift = true;
                continue;
            }
        };

        match slice {
            DiffSlice::Match => continue,
            DiffSlice::MarkerMissing { message } => {
                any_drift = true;
                if list_only {
                    println!("{}", artifact.path.display());
                } else {
                    if printed_count > 0 {
                        println!();
                    }
                    printed_count += 1;
                    println!(
                        "{}",
                        format!("# {}: {}", artifact.path.display(), message).yellow()
                    );
                }
            }
            DiffSlice::FullDiff { expected, actual } => {
                any_drift = true;
                if list_only {
                    println!("{}", artifact.path.display());
                    continue;
                }
                if printed_count > 0 {
                    println!();
                }
                printed_count += 1;

                println!(
                    "{}",
                    format!("--- a/{}  (template)", artifact.path.display()).red()
                );
                println!(
                    "{}",
                    format!("+++ b/{}  (on disk)", artifact.path.display()).green()
                );
                render_unified_diff(&expected, &actual, context_lines);
            }
            DiffSlice::SliceDiff {
                expected,
                actual,
                note,
            } => {
                any_drift = true;
                if list_only {
                    println!("{}", artifact.path.display());
                    continue;
                }
                if printed_count > 0 {
                    println!();
                }
                printed_count += 1;

                println!(
                    "{}",
                    format!("--- a/{}  (template)", artifact.path.display()).red()
                );
                println!(
                    "{}",
                    format!("+++ b/{}  (on disk)", artifact.path.display()).green()
                );
                println!("{}", format!("# {}", note).dimmed());
                render_unified_diff(&expected, &actual, context_lines);
            }
        }
    }

    if !any_drift && !list_only {
        eprintln!("{}", "No managed scaffold drift.".dimmed());
    }
    Ok(any_drift)
}

/// Render a unified diff of two strings to stdout with git-style coloring.
fn render_unified_diff(expected: &str, actual: &str, context_lines: usize) {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::configure()
        .algorithm(similar::Algorithm::Myers)
        .diff_lines(expected, actual);
    for hunk in diff
        .unified_diff()
        .context_radius(context_lines)
        .iter_hunks()
    {
        println!("{}", format!("{}", hunk.header()).cyan());
        for change in hunk.iter_changes() {
            let line = change.value();
            let line = line.strip_suffix('\n').unwrap_or(line);
            match change.tag() {
                ChangeTag::Delete => println!("{}", format!("-{}", line).red()),
                ChangeTag::Insert => println!("{}", format!("+{}", line).green()),
                ChangeTag::Equal => println!(" {}", line),
            }
        }
    }
}

// trace:FR-0315 | ai:claude:high
/// Generate HTML report for scaffold status with diffs
fn generate_scaffold_html_report(
    store: &RequirementsStore,
    root: &std::path::Path,
    config: &ScaffoldConfig,
    db_path: &std::path::Path,
    status: &aida_core::ScaffoldStatus,
) -> Result<String> {
    use std::fmt::Write;

    let mut scaffolder =
        Scaffolder::with_database(root.to_path_buf(), config.clone(), db_path.to_path_buf());
    let preview = scaffolder.preview(store);

    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");

    let mut html = String::new();

    // HTML header with inline styles
    writeln!(
        html,
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>AIDA Scaffold Status Report</title>
    <style>
        :root {{
            --bg-primary: #1a1a2e;
            --bg-secondary: #16213e;
            --bg-tertiary: #0f3460;
            --text-primary: #e4e4e7;
            --text-secondary: #a1a1aa;
            --accent-green: #22c55e;
            --accent-yellow: #eab308;
            --accent-red: #ef4444;
            --accent-blue: #3b82f6;
            --border-color: #27272a;
        }}
        * {{ box-sizing: border-box; margin: 0; padding: 0; }}
        body {{
            font-family: 'Segoe UI', system-ui, -apple-system, sans-serif;
            background: var(--bg-primary);
            color: var(--text-primary);
            line-height: 1.6;
            padding: 2rem;
        }}
        .container {{ max-width: 1200px; margin: 0 auto; }}
        header {{
            background: linear-gradient(135deg, var(--bg-secondary), var(--bg-tertiary));
            padding: 2rem;
            border-radius: 12px;
            margin-bottom: 2rem;
            border: 1px solid var(--border-color);
        }}
        h1 {{ color: var(--accent-blue); font-size: 1.75rem; margin-bottom: 0.5rem; }}
        .meta {{ color: var(--text-secondary); font-size: 0.875rem; }}
        .summary {{
            display: grid;
            grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
            gap: 1rem;
            margin-bottom: 2rem;
        }}
        .summary-card {{
            background: var(--bg-secondary);
            padding: 1.5rem;
            border-radius: 8px;
            border: 1px solid var(--border-color);
            text-align: center;
        }}
        .summary-card .count {{ font-size: 2.5rem; font-weight: bold; }}
        .summary-card .label {{ color: var(--text-secondary); font-size: 0.875rem; }}
        .count.green {{ color: var(--accent-green); }}
        .count.yellow {{ color: var(--accent-yellow); }}
        .count.red {{ color: var(--accent-red); }}
        .count.blue {{ color: var(--accent-blue); }}
        section {{
            background: var(--bg-secondary);
            border-radius: 12px;
            border: 1px solid var(--border-color);
            margin-bottom: 1.5rem;
            overflow: hidden;
        }}
        section h2 {{
            padding: 1rem 1.5rem;
            background: var(--bg-tertiary);
            font-size: 1.1rem;
            border-bottom: 1px solid var(--border-color);
        }}
        .file-list {{ list-style: none; }}
        .file-list li {{
            padding: 0.75rem 1.5rem;
            border-bottom: 1px solid var(--border-color);
            font-family: 'Consolas', 'Monaco', monospace;
            font-size: 0.875rem;
        }}
        .file-list li:last-child {{ border-bottom: none; }}
        .file-list .icon {{ margin-right: 0.5rem; }}
        details {{
            border-bottom: 1px solid var(--border-color);
        }}
        details:last-child {{ border-bottom: none; }}
        summary {{
            padding: 0.75rem 1.5rem;
            cursor: pointer;
            font-family: 'Consolas', 'Monaco', monospace;
            font-size: 0.875rem;
            background: var(--bg-secondary);
            transition: background 0.2s;
        }}
        summary:hover {{ background: var(--bg-tertiary); }}
        summary .icon {{ margin-right: 0.5rem; }}
        .diff {{
            padding: 1rem 1.5rem;
            background: #0d1117;
            overflow-x: auto;
            font-family: 'Consolas', 'Monaco', monospace;
            font-size: 0.8rem;
            line-height: 1.4;
        }}
        .diff-line {{ white-space: pre; }}
        .diff-line.add {{ color: #3fb950; background: rgba(46, 160, 67, 0.15); }}
        .diff-line.remove {{ color: #f85149; background: rgba(248, 81, 73, 0.15); }}
        .diff-line.context {{ color: #8b949e; }}
        .diff-line.header {{ color: #79c0ff; font-weight: bold; }}
        .status-ok {{ color: var(--accent-green); }}
        .status-warn {{ color: var(--accent-yellow); }}
        .status-error {{ color: var(--accent-red); }}
        .status-info {{ color: var(--accent-blue); }}
        .empty {{ padding: 2rem; text-align: center; color: var(--text-secondary); }}
    </style>
</head>
<body>
<div class="container">"#
    )?;

    // Header
    writeln!(
        html,
        r#"<header>
    <h1>📊 AIDA Scaffold Status Report</h1>
    <p class="meta">Project: {} {} Generated: {}</p>
</header>"#,
        root.display(),
        crate::glyph(crate::glyphs::Glyph::Bullet),
        timestamp
    )?;

    // Summary cards
    writeln!(
        html,
        r#"<div class="summary">
    <div class="summary-card">
        <div class="count green">{}</div>
        <div class="label">Matching</div>
    </div>
    <div class="summary-card">
        <div class="count yellow">{}</div>
        <div class="label">Modified</div>
    </div>
    <div class="summary-card">
        <div class="count red">{}</div>
        <div class="label">Missing</div>
    </div>
    <div class="summary-card">
        <div class="count blue">{}</div>
        <div class="label">Extra</div>
    </div>
</div>"#,
        status.matching.len(),
        status.modified.len(),
        status.missing.len(),
        status.extra.len()
    )?;

    // Overall status
    let overall_status = if status.is_current {
        format!(
            r#"<p class="status-ok">{} Scaffold is up to date</p>"#,
            crate::glyph(crate::glyphs::Glyph::Check)
        )
    } else {
        format!(
            r#"<p class="status-warn">{} Scaffold drift detected</p>"#,
            crate::glyph(crate::glyphs::Glyph::Warning)
        )
    };
    writeln!(
        html,
        r#"<section><h2>Status</h2><div style="padding: 1rem 1.5rem;">{}</div></section>"#,
        overall_status
    )?;

    // Matching files section
    if !status.matching.is_empty() {
        writeln!(
            html,
            r#"<section>
    <h2 class="status-ok">{} Matching Files ({})</h2>
    <ul class="file-list">"#,
            crate::glyph(crate::glyphs::Glyph::Check),
            status.matching.len()
        )?;
        for path in &status.matching {
            writeln!(
                html,
                r#"        <li><span class="icon">{}</span>{}</li>"#,
                crate::glyph(crate::glyphs::Glyph::Check),
                path.display()
            )?;
        }
        writeln!(html, "    </ul>\n</section>")?;
    }

    // Modified files section with diffs
    if !status.modified.is_empty() {
        writeln!(
            html,
            r#"<section>
    <h2 class="status-warn">~ Modified Files ({})</h2>"#,
            status.modified.len()
        )?;

        for (path, file_status) in &status.modified {
            // Get expected content from scaffold preview
            let expected_content = preview
                .artifacts
                .iter()
                .find(|a| &a.path == path)
                .map(|a| a.content.as_str())
                .unwrap_or("");

            // Get actual content from disk
            let full_path = root.join(path);
            let actual_content = std::fs::read_to_string(&full_path).unwrap_or_default();

            // Generate diff
            let diff = generate_unified_diff(
                path.to_string_lossy().as_ref(),
                expected_content,
                &actual_content,
            );

            let status_info = match file_status {
                FileStatus::Modified {
                    expected_lines,
                    actual_lines,
                } => {
                    format!(
                        " (expected {} lines, found {})",
                        expected_lines, actual_lines
                    )
                }
                _ => String::new(),
            };

            writeln!(
                html,
                r#"    <details>
        <summary><span class="icon status-warn">~</span>{}{}</summary>
        <div class="diff">"#,
                path.display(),
                status_info
            )?;

            for line in diff.lines() {
                let class = if line.starts_with('+') && !line.starts_with("+++") {
                    "add"
                } else if line.starts_with('-') && !line.starts_with("---") {
                    "remove"
                } else if line.starts_with("@@")
                    || line.starts_with("---")
                    || line.starts_with("+++")
                {
                    "header"
                } else {
                    "context"
                };
                writeln!(
                    html,
                    r#"<div class="diff-line {}">{}</div>"#,
                    class,
                    html_escape(line)
                )?;
            }

            writeln!(html, "        </div>\n    </details>")?;
        }
        writeln!(html, "</section>")?;
    }

    // Missing files section
    if !status.missing.is_empty() {
        writeln!(
            html,
            r#"<section>
    <h2 class="status-error">{} Missing Files ({})</h2>
    <ul class="file-list">"#,
            crate::glyph(crate::glyphs::Glyph::Cross),
            status.missing.len()
        )?;
        for path in &status.missing {
            writeln!(
                html,
                r#"        <li><span class="icon status-error">{}</span>{}</li>"#,
                crate::glyph(crate::glyphs::Glyph::Cross),
                path.display()
            )?;
        }
        writeln!(html, "    </ul>\n</section>")?;
    }

    // Extra files section
    if !status.extra.is_empty() {
        writeln!(
            html,
            r#"<section>
    <h2 class="status-info">+ Extra Files ({})</h2>
    <ul class="file-list">"#,
            status.extra.len()
        )?;
        for path in &status.extra {
            writeln!(
                html,
                r#"        <li><span class="icon status-info">+</span>{}</li>"#,
                path.display()
            )?;
        }
        writeln!(html, "    </ul>\n</section>")?;
    }

    // Footer
    writeln!(
        html,
        r#"</div>
</body>
</html>"#
    )?;

    Ok(html)
}

/// Generate a unified diff between expected and actual content
fn generate_unified_diff(filename: &str, expected: &str, actual: &str) -> String {
    use std::fmt::Write;

    let expected_lines: Vec<&str> = expected.lines().collect();
    let actual_lines: Vec<&str> = actual.lines().collect();

    let mut diff = String::new();
    writeln!(diff, "--- expected/{}", filename).ok();
    writeln!(diff, "+++ actual/{}", filename).ok();

    // Simple line-by-line diff with context
    let max_len = expected_lines.len().max(actual_lines.len());
    let context_size = 3;
    let mut in_hunk = false;
    let mut hunk_start_expected = 0;
    let mut hunk_start_actual = 0;
    let mut hunk_lines: Vec<String> = Vec::new();
    let mut last_change = 0;

    for i in 0..max_len {
        let exp_line = expected_lines.get(i).copied();
        let act_line = actual_lines.get(i).copied();

        let is_same = exp_line == act_line;

        if !is_same {
            // Start a new hunk if needed
            if !in_hunk {
                in_hunk = true;
                hunk_start_expected = i.saturating_sub(context_size);
                hunk_start_actual = i.saturating_sub(context_size);
                // Add context before
                for j in hunk_start_expected..i {
                    if let Some(line) = expected_lines.get(j) {
                        hunk_lines.push(format!(" {}", line));
                    }
                }
            }
            last_change = i;

            // Add the diff lines
            if let Some(line) = exp_line {
                hunk_lines.push(format!("-{}", line));
            }
            if let Some(line) = act_line {
                hunk_lines.push(format!("+{}", line));
            }
        } else if in_hunk {
            // We have a matching line in a hunk
            if i <= last_change + context_size {
                // Still within context after
                if let Some(line) = exp_line {
                    hunk_lines.push(format!(" {}", line));
                }
            } else {
                // End the hunk
                let exp_count = hunk_lines.iter().filter(|l| !l.starts_with('+')).count();
                let act_count = hunk_lines.iter().filter(|l| !l.starts_with('-')).count();
                writeln!(
                    diff,
                    "@@ -{},{} +{},{} @@",
                    hunk_start_expected + 1,
                    exp_count,
                    hunk_start_actual + 1,
                    act_count
                )
                .ok();
                for line in &hunk_lines {
                    writeln!(diff, "{}", line).ok();
                }
                hunk_lines.clear();
                in_hunk = false;
            }
        }
    }

    // Flush any remaining hunk
    if !hunk_lines.is_empty() {
        let exp_count = hunk_lines.iter().filter(|l| !l.starts_with('+')).count();
        let act_count = hunk_lines.iter().filter(|l| !l.starts_with('-')).count();
        writeln!(
            diff,
            "@@ -{},{} +{},{} @@",
            hunk_start_expected + 1,
            exp_count,
            hunk_start_actual + 1,
            act_count
        )
        .ok();
        for line in &hunk_lines {
            writeln!(diff, "{}", line).ok();
        }
    }

    if diff.lines().count() <= 2 {
        // No actual differences found, show a note
        diff.push_str("@@ -1,1 +1,1 @@\n");
        diff.push_str(" (Files appear identical or differ only in whitespace)\n");
    }

    diff
}

/// Escape HTML special characters
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
#[path = "tests/bug_aster001_scaffold_seed_tests.rs"]
mod bug_aster001_scaffold_seed_tests;

#[cfg(test)]
mod bug2009_tests {
    use super::run_scaffold_upgrade;
    use aida_core::scaffolding::{ScaffoldConfig, Scaffolder};
    use std::os::unix::fs::PermissionsExt;

    fn preview(root: &std::path::Path) -> (Scaffolder, aida_core::ScaffoldPreview) {
        let mut scaffolder = Scaffolder::new(root.to_path_buf(), ScaffoldConfig::default());
        let preview = scaffolder.preview(&aida_core::RequirementsStore::default());
        (scaffolder, preview)
    }

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// BUG-2009 root cause: `aida scaffold upgrade` created a missing hook
    /// with a bare write (umask mode, 0644) and left a matching 0644 hook as
    /// current. Both now come out 0755.
    // trace:BUG-2009 | ai:claude
    #[test]
    fn scaffold_upgrade_writes_hooks_0755_and_fixes_a_matching_0644_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(status.success());
        let (scaffolder, p) = preview(root);
        scaffolder.apply(&p).unwrap();
        let hooks = root.join(".git/hooks");
        let post_commit = hooks.join("post-commit");
        let commit_msg = hooks.join("commit-msg");
        assert_eq!(mode(&post_commit), 0o755);
        let current = std::fs::read_to_string(&post_commit).unwrap();
        std::fs::set_permissions(&post_commit, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&commit_msg).unwrap();

        // Dry run writes nothing.
        let (_, p) = preview(root);
        run_scaffold_upgrade(root, &p, true, false, false).unwrap();
        assert_eq!(mode(&post_commit), 0o644);
        assert!(!commit_msg.exists());

        let (_, p) = preview(root);
        run_scaffold_upgrade(root, &p, false, false, false).unwrap();
        assert_eq!(mode(&post_commit), 0o755, "matching 0644 hook fixed");
        assert_eq!(std::fs::read_to_string(&post_commit).unwrap(), current);
        assert_eq!(mode(&commit_msg), 0o755, "created hook is executable");
    }
}

/// Scaffolding management commands
#[derive(clap::Parser, Debug)]
#[clap(name = "scaffold")]
#[clap(hide = true)]
pub(crate) struct ScaffoldArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::ScaffoldCommand,
}

fn run_scaffold(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    let args = <ScaffoldArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    match &ctx.store {
        None => {
            // BUG-1977: the hook-only refresh repairs what blocks store writes, so
            // it must not need a resolvable store (the refusal names --project-root).
            // trace:BUG-1977 | ai:claude
            if let ScaffoldArgs {
                inner:
                    ScaffoldCommand::Upgrade {
                        project_root,
                        dry_run,
                        only: Some(cli::ScaffoldUpgradeOnly::GitHooks),
                        ..
                    },
            } = &args
            {
                return crate::cmdkit::returned(scaffold_cmd::run_scaffold_upgrade_git_hooks_at(
                    project_root.as_deref(),
                    *dry_run,
                ));
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            match &args {
                ScaffoldArgs {
                    inner: scaffold_cmd,
                } => {
                    // Scaffold apply / status / preview / extract — same pattern.
                    // Storage façade now handles directory paths via GitBackend.load().
                    let storage = Storage::new(store_path);
                    self::handle_scaffold_command(scaffold_cmd, &storage, store_path)?;
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Legacy {
            storage,
            requirements_path,
        }) => {
            let (storage, requirements_path) = (*storage, *requirements_path);
            match &args {
                ScaffoldArgs {
                    inner: scaffold_cmd,
                } => {
                    self::handle_scaffold_command(scaffold_cmd, &storage, &requirements_path)?;
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static SCAFFOLD: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "scaffold",
    help_after: "memories",
    command: <ScaffoldArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_scaffold),
};

pub(crate) fn installed_codex_version() -> Option<(u64, u64, u64)> {
    installed_codex_version_of("codex")
}

// trace:TASK-3965 | ai:claude
pub(crate) fn installed_codex_version_of(program: &str) -> Option<(u64, u64, u64)> {
    parse_codex_semver(&crate::probe_version(program).banner()?)
}

pub(crate) fn parse_codex_semver(raw: &str) -> Option<(u64, u64, u64)> {
    raw.split(|c: char| !c.is_ascii_digit() && c != '.')
        .find_map(|token| {
            let mut parts = token.split('.');
            let major = parts.next()?.parse().ok()?;
            let minor = parts.next()?.parse().ok()?;
            let patch = parts.next()?.parse().ok()?;
            Some((major, minor, patch))
        })
}
