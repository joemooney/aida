//! `aida config` command cluster (SPIKE-78).
//!
//! The `aida config` surface: ID-format configuration + the effective-policy
//! renderer behind `config show`, the `tui`-gated `config menu` editor, the
//! `config glyph` theme commands, and `config user` / `config hints`. The
//! `CONFIG_KNOBS` registry is the single source of truth the show/menu/edit
//! surfaces derive from. Extracted verbatim from `main.rs`; no behavior change.

use anyhow::Result;
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "config_cmd_args.rs"]
pub(crate) mod config_cmd_args;
pub(crate) use config_cmd_args::*;

use crate::cli::{ConfigPermissionTier, ConfigPermissionsCommand};
use crate::{
    aida_home_dir, config_lookup, config_path_for_project, confirm, find_project_root, findings,
    glyph, intake, load_agents_contained, main_worktree_root_from, output_format_is_json,
    parse_agents_toml, permissions, prompts, read_agents_bool_from_file,
    read_agents_bypass_from_file, read_project_config_value, read_store_sync_config,
    read_ultraplan_config, resolve_aida_exe, seats, store_sync_config_project_root,
    strip_ansi_color, team, vendors, warn_if_periodic_auto_push, workflow_hints, DoctorFinding,
    GlyphCommand, IdFormat, NumberingStrategy, ScaffoldConfig, Storage, StoreAutoPushMode,
    UltraplanMode,
};
use crate::{config_cmd, ConfigCommand};
use anyhow::Context;
use std::io::IsTerminal;
use toml_edit::{value, Array, DocumentMut, Item, Table};

/// Handle ID configuration commands
pub(crate) fn handle_config_command(cmd: &ConfigCommand, storage: &Storage) -> Result<()> {
    let mut store = storage.load()?;

    match cmd {
        // trace:STORY-1742 | ai:codex
        ConfigCommand::Allocation(_) => {
            unreachable!("allocation configuration precedes storage init")
        }
        ConfigCommand::Transport(_) => {
            unreachable!("transport configuration finishes before storage init")
        }
        ConfigCommand::Show { section } => {
            if let Some(section) = section {
                match section.as_str() {
                    "store.sync" => {
                        let project_root = store_sync_config_project_root(storage);
                        let cfg = read_store_sync_config(&project_root)?;
                        println!("{}", "Store Sync Configuration:".blue().bold());
                        println!("{}: {}", "auto_push".cyan(), cfg.auto_push.as_str());
                        println!(
                            "{}: {}",
                            "periodic_threshold".cyan(),
                            cfg.periodic_threshold
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "<unset>".to_string())
                        );
                        println!(
                            "{}: {}",
                            "periodic_interval".cyan(),
                            cfg.periodic_interval.as_deref().unwrap_or("<unset>")
                        );
                        println!("{}: {}", "source".cyan(), cfg.source);
                        if cfg.auto_push == StoreAutoPushMode::Periodic {
                            warn_if_periodic_auto_push(&project_root);
                        }
                        return Ok(());
                    }
                    other => {
                        anyhow::bail!("unknown config section `{}` (supported: store.sync)", other)
                    }
                }
            }
            println!("{}", "ID Configuration:".blue().bold());
            println!();

            let format_str = match store.id_config.format {
                IdFormat::SingleLevel => "Single-level (PREFIX-NNN)",
                IdFormat::TwoLevel => "Two-level (FEATURE-TYPE-NNN)",
            };
            println!("{}: {}", "Format".cyan(), format_str);

            let numbering_str = match store.id_config.numbering {
                NumberingStrategy::Global => "Global (one counter for all)",
                NumberingStrategy::PerPrefix => "Per-prefix (separate counter per prefix)",
                NumberingStrategy::PerFeatureType => "Per feature+type combination",
            };
            println!("{}: {}", "Numbering".cyan(), numbering_str);

            // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — the
            // `[ids]` widths replaced `id_config.digits`.
            let widths =
                aida_core::id_identity::IdWidths::load(&store_sync_config_project_root(storage));
            let show = |w: Option<usize>| match w {
                Some(w) => w.to_string(),
                None => format!(
                    "<unset> (mints {}, displays as stored)",
                    aida_core::id_identity::DEFAULT_MINT_WIDTH
                ),
            };
            println!("{}: {}", "[ids] seq_width".cyan(), show(widths.seq_width));
            println!(
                "{}: {}",
                "[ids] node_seq_width".cyan(),
                show(widths.node_seq_width)
            );
            println!(
                "{}: {}",
                "Next global number".cyan(),
                store.next_spec_number
            );

            if !store.prefix_counters.is_empty() {
                println!("\n{}", "Prefix Counters:".blue());
                for (prefix, counter) in &store.prefix_counters {
                    println!("  {}: {}", prefix, counter);
                }
            }

            // BUG-533: ID config alone hides the whole effective-policy
            // surface (agent bypass posture, mailbox, advisor, archive,
            // telemetry, intake, presence). Render every known section with
            // its effective value + source so `config show` is the runtime
            // complement to docs/environment-variables.md.
            // trace:BUG-533
            let project_root = store_sync_config_project_root(storage);
            render_effective_policy(&project_root);
        }
        ConfigCommand::Format { format } => {
            store.id_config.format = match format.to_lowercase().as_str() {
                "single" | "single-level" | "1" => IdFormat::SingleLevel,
                "two" | "two-level" | "2" => IdFormat::TwoLevel,
                _ => anyhow::bail!("Invalid format. Use 'single' or 'two'."),
            };
            storage.save(&store)?;
            println!(
                "{} ID format set to {:?}",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                store.id_config.format
            );
        }
        ConfigCommand::Numbering { strategy } => {
            store.id_config.numbering = match strategy.to_lowercase().as_str() {
                "global" => NumberingStrategy::Global,
                "per-prefix" | "prefix" => NumberingStrategy::PerPrefix,
                "per-feature-type" | "feature-type" => NumberingStrategy::PerFeatureType,
                _ => anyhow::bail!(
                    "Invalid strategy. Use 'global', 'per-prefix', or 'per-feature-type'."
                ),
            };
            storage.save(&store)?;
            println!(
                "{} Numbering strategy set to {:?}",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                store.id_config.numbering
            );
        }
        ConfigCommand::Digits { digits } => {
            // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — writes
            // `[ids] seq_width`; metadata.yaml `digits` no longer drives minting.
            if *digits > 6 {
                anyhow::bail!("Digits must be between 0 and 6");
            }
            let project_root = store_sync_config_project_root(storage);
            crate::init_cmd::write_ids_widths(&project_root, Some(*digits), None)?;
            println!(
                "{} Spec ID numbers now pad to {} digit(s) ([ids] seq_width in .aida/config.toml)",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                digits
            );
        }
        ConfigCommand::Migrate { yes } => {
            if !*yes {
                println!(
                    "{}",
                    "This will regenerate all requirement IDs based on current configuration."
                        .yellow()
                );
                println!("Current requirements: {}", store.requirements.len());
                // trace:STORY-809 | ai:claude
                let card = crate::context_prompt::ContextCard {
                    decision: "whether to regenerate every requirement ID under the current configuration".to_string(),
                    provenance: vec![format!(
                        "{} requirements are in the store; every spec_id may change",
                        store.requirements.len()
                    )],
                    answers: vec![
                        "y: IDs regenerate — existing trace: comments, commit trailers, and external references keep the OLD ids".to_string(),
                        "n: cancel; nothing changes".to_string(),
                    ],
                    recommended_default: "n — run only on a young store; on an established one this severs code-to-spec traces".to_string(),
                };
                let confirm = crate::context_prompt::confirm_with_context(
                    "Are you sure you want to migrate?",
                    false,
                    &card,
                )?;
                if !confirm {
                    println!("Migration cancelled.");
                    return Ok(());
                }
            }

            // The migration resets the ID counters through the explicit reset
            // path, so the save writes the lowered counters instead of keeping
            // the higher ones on disk. trace:BUG-1641 | ai:claude
            store.migrate_to_new_id_format();
            storage.save(&store)?;
            println!(
                "{} Successfully migrated {} requirements to new ID format.",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                store.requirements.len()
            );
        }
        ConfigCommand::User {
            node_id,
            email,
            toml: emit_toml,
        } => {
            // trace:STORY-44 | ai:claude
            handle_config_user(node_id.as_deref(), email.as_deref(), *emit_toml)?;
        }
        ConfigCommand::Hints { enabled } => {
            // trace:STORY-106 | ai:claude
            handle_config_hints(enabled.as_deref(), storage)?;
        }
        // STORY-633: glyph commands are intercepted before storage init in
        // both dispatch paths, so they never reach this generic handler.
        // trace:STORY-633 | ai:claude
        ConfigCommand::Glyph(_) => {
            unreachable!("`aida config glyph` is dispatched before handle_config_command")
        }
        ConfigCommand::Permissions(cmd) => {
            // trace:STORY-1127 | ai:codex
            handle_config_permissions_command(cmd)?;
        }
        // STORY-661: `aida config menu` is intercepted before storage init in
        // the early-dispatch block, so it never reaches this generic handler.
        // trace:STORY-661 | ai:claude
        ConfigCommand::Menu => {
            unreachable!("`aida config menu` is dispatched before handle_config_command")
        }
    }

    Ok(())
}

/// Where an effective config value came from. Rendered beside each value by
/// `aida config show` so the operator can tell a deliberate override from an
/// inherited default at a glance.
// trace:BUG-533 | ai:claude
#[derive(Debug, Clone, Copy)]
pub(crate) enum PolicySource {
    /// No file or env set this — the built-in default is in force.
    Default,
    /// Set in the project's `.aida/config.toml`.
    ProjectConfig,
    /// Set in the project's `.aida/agents.toml`.
    ProjectAgents,
    /// Set in the global `~/.aida/agents.toml` (agent permission posture).
    GlobalAgents,
    /// Set in the global `~/.aida/config.toml` (user-wide default). STORY-620.
    GlobalConfig,
    /// Set in the project's `.codex/config.toml`.
    ProjectCodexConfig,
    /// Set in the global `~/.codex/config.toml`.
    GlobalCodexConfig,
    /// Set by project-local `.mcp.json` file presence.
    ProjectMcpJson,
    /// Overridden by an environment variable (named).
    Env(&'static str),
    /// Read from the trusted default branch's `.aida/config.toml`, never the
    /// working tree. STORY-2913.
    DefaultBranchConfig,
}

impl PolicySource {
    fn label(&self) -> String {
        match self {
            PolicySource::Default => "default".dimmed().to_string(),
            PolicySource::ProjectConfig => ".aida/config.toml".dimmed().to_string(),
            PolicySource::ProjectAgents => ".aida/agents.toml".dimmed().to_string(),
            PolicySource::GlobalAgents => "~/.aida/agents.toml".dimmed().to_string(),
            PolicySource::GlobalConfig => "~/.aida/config.toml".dimmed().to_string(),
            PolicySource::ProjectCodexConfig => ".codex/config.toml".dimmed().to_string(),
            PolicySource::GlobalCodexConfig => "~/.codex/config.toml".dimmed().to_string(),
            PolicySource::ProjectMcpJson => ".mcp.json".dimmed().to_string(),
            PolicySource::Env(name) => format!("{name} (env)").yellow().to_string(),
            PolicySource::DefaultBranchConfig => crate::review_blocking::DEFAULT_BRANCH_CONFIG
                .dimmed()
                .to_string(),
        }
    }

    /// Color-free scope label for the `aida config menu` TUI, which does its
    /// own styling.
    // trace:STORY-661 | ai:claude
    fn plain_label(&self) -> String {
        match self {
            PolicySource::Default => "default".to_string(),
            PolicySource::ProjectConfig => ".aida/config.toml".to_string(),
            PolicySource::ProjectAgents => ".aida/agents.toml".to_string(),
            PolicySource::GlobalAgents => "~/.aida/agents.toml".to_string(),
            PolicySource::GlobalConfig => "~/.aida/config.toml".to_string(),
            PolicySource::ProjectCodexConfig => ".codex/config.toml".to_string(),
            PolicySource::GlobalCodexConfig => "~/.codex/config.toml".to_string(),
            PolicySource::ProjectMcpJson => ".mcp.json".to_string(),
            PolicySource::Env(name) => format!("{name} (env)"),
            PolicySource::DefaultBranchConfig => {
                crate::review_blocking::DEFAULT_BRANCH_CONFIG.to_string()
            }
        }
    }
}

/// STORY-1655: the `[review] solo_human_self_approval` row. The value comes
/// from the global config only; a project value is named as ignored.
// trace:STORY-1655 | ai:claude
fn solo_human_policy_row(project_root: &std::path::Path) -> PolicyRow {
    let (value, source) = solo_human_policy_value(project_root);
    PolicyRow {
        key: "solo_human_self_approval",
        value,
        source,
    }
}

/// The rendered value and source of [`solo_human_policy_row`].
// trace:STORY-1655 | ai:claude
pub(crate) fn solo_human_policy_value(project_root: &std::path::Path) -> (String, PolicySource) {
    let (mut value, source) = match crate::gate::solo_review::global_value_quiet() {
        Ok(true) if crate::is_aida_repo(project_root) => (
            "true (never applies in the AIDA repository)".to_string(),
            PolicySource::GlobalConfig,
        ),
        Ok(true) => ("true".to_string(), PolicySource::GlobalConfig),
        Ok(false) => ("false".to_string(), PolicySource::Default),
        Err(reason) => (format!("false ({reason})"), PolicySource::GlobalConfig),
    };
    if crate::gate::solo_review::project_value_present(project_root) {
        value.push_str(" — project .aida/config.toml value ignored");
    }
    (value, source)
}

/// One rendered policy row: a knob's effective value and where it resolved
/// from.
// trace:BUG-533 | ai:claude
struct PolicyRow {
    key: &'static str,
    value: String,
    source: PolicySource,
}

impl PolicyRow {
    fn print(&self) {
        println!(
            "  {}: {}  {}",
            self.key.cyan(),
            self.value,
            self.source.label()
        );
    }
}

/// One config section in the central policy registry: a `[section]` header and
/// the resolved knob rows under it.
///
/// TASK-793 (anti-drift, slice 2 of BUG-533): the registry — built by
/// [`policy_registry`] — is the single source of truth for which config knobs
/// `aida config show` renders. `render_effective_policy` iterates this list
/// rather than open-coding each section, so adding a knob is one registry entry
/// and it surfaces in `config show` automatically. The
/// [`KNOWN_CONFIG_SECTIONS`] const plus the `policy_registry_covers_*` tests are
/// the bouncer: a section read elsewhere in the codebase but absent from the
/// registry fails CI.
// trace:TASK-793 | ai:claude
struct PolicySection {
    /// The bare `[section]` name (no brackets) — the registry key matched
    /// against [`KNOWN_CONFIG_SECTIONS`] by the completeness test.
    section: &'static str,
    /// Bold header line shown above the rows (may add an inline gloss after the
    /// `[section]` token, e.g. "— agent permission posture").
    header: String,
    /// Resolved knob rows under this section.
    rows: Vec<PolicyRow>,
}

impl PolicySection {
    fn print(&self) {
        println!();
        println!("{}", self.header.bold());
        for row in &self.rows {
            row.print();
        }
    }
}

/// How a config knob may be edited from `aida config menu`, declared once per
/// knob in [`CONFIG_KNOBS`] (STORY-671 — the single source the editor, the
/// menu's `EditKind`, and the doc default all derive from). The value-type
/// carries the parse target the editor needs; [`EditSafety::ReadOnly`] knobs
/// (`id_format.*`, `deployment.*`, `agents.bypass`, `contained.*`, …) declare
/// *why* they are not live-editable so the menu can explain it.
///
/// This collapses the former hand-maintained `config_knob_meta` /
/// `config_knob_edit_kind` tables into the registry: an editable knob's type +
/// allowed set + range live with its doc + default in one declaration.
// trace:STORY-671 | ai:claude
#[derive(Clone, Copy)]
enum EditSafety {
    /// A boolean knob — the menu toggles it. Carries the built-in default.
    Bool { default: bool },
    /// An enum knob over a fixed allowed set — the menu cycles it. The first
    /// value is the built-in default.
    Enum { allowed: &'static [&'static str] },
    /// An integer knob over an inclusive `[min, max]` range — the menu prompts.
    Integer { min: i64, max: i64 },
    /// A duration (`2h`, `90m`) within `[min_secs, max_secs]`; a dotted key
    /// (`red_main.fix_window`) is written to its nested table.
    // trace:STORY-2897 | ai:claude
    Duration { min_secs: u64, max_secs: u64 },
    /// Not live-editable from the menu. `reason` is the short why shown on Enter
    /// (env-shadowed knobs are detected at resolve time and override this).
    ReadOnly { reason: &'static str },
}

/// One config knob, declared once. This is the **single source of truth**
/// STORY-671 consolidates to: `aida config show`'s rows, `aida config menu`'s
/// `EditKind`, the menu's per-knob default + explanation, `aida config edit`'s
/// validation, AND the anti-drift test all derive from this table. Adding a
/// knob is one entry here (plus its resolution branch in [`policy_registry`],
/// which renders the live value) — no separate `config_knob_doc` /
/// `config_knob_meta` / `KNOWN_CONFIG_SECTIONS` edits to forget.
// trace:STORY-671 | ai:claude
struct KnobSpec {
    /// The bare `[section]` name (no brackets).
    section: &'static str,
    /// The knob's bare key, or `"*"` for a section-wildcard entry whose doc +
    /// edit-safety apply to every key the resolver emits under that section
    /// (used where the key set is data-driven, e.g. `[seats]`, the `[team]`
    /// permission map). A concrete `(section, key)` entry always wins over the
    /// section wildcard.
    key: &'static str,
    /// One-line explanation (the framing `docs/environment-variables.md` uses).
    doc: &'static str,
    /// The built-in default shown in the menu (what you get with no config + no
    /// env override). String form so it renders uniformly across types.
    default: &'static str,
    /// Value-type + edit-safety: the one declaration the menu's `EditKind`, the
    /// editor's validation, and the read-only reason all derive from.
    edit: EditSafety,
}

/// The central config-knob registry — STORY-671's single source of truth. Each
/// knob declares its section/key, doc, default, and value-type + edit-safety
/// once. Every config surface derives from this table:
/// - `config show` rows are rendered by [`policy_registry`], whose section set
///   the anti-drift test asserts equals this table's sections;
/// - `config menu` rows take their default + explanation + `EditKind` from here
///   ([`config_knob_doc`], [`config_knob_edit_kind`]);
/// - `config edit` validation derives from the same [`EditSafety`]
///   ([`config_knob_meta`]).
///
/// A `key: "*"` entry is a section wildcard: its doc + edit-safety cover every
/// key the resolver emits under that section whose `(section, key)` is not
/// otherwise declared (used where the key set is data-driven). A concrete
/// `(section, key)` entry always takes precedence.
// trace:STORY-671 | ai:claude
const CONFIG_KNOBS: &[KnobSpec] = &[
    // --- [agents] — agent permission posture (read-only: security-relevant). ---
    KnobSpec {
        section: "agents",
        key: "bypass",
        doc: "Agent permission posture: native = Claude prompts (faithful launcher); bypass = agents skip permission prompts.",
        default: "native",
        edit: EditSafety::ReadOnly {
            reason: "security-relevant — edit ~/.aida/agents.toml deliberately",
        },
    },
    // trace:TASK-1500 | ai:codex
    KnobSpec {
        section: "agents",
        key: "confirm_bypass",
        doc: "Require interactive confirmation before supervised launches disable permission prompts.",
        default: "true",
        edit: EditSafety::ReadOnly { reason: "human consent setting — edit ~/.aida/config.toml deliberately" },
    },
    // trace:STORY-807 | ai:codex
    KnobSpec {
        section: "agents",
        key: "claude",
        doc: "Whether future AIDA scaffold/refresh passes manage the Claude Code profile.",
        default: "enabled",
        edit: EditSafety::Bool { default: true },
    },
    KnobSpec {
        section: "agents",
        key: "codex",
        doc: "Whether future AIDA scaffold/refresh passes manage the Codex profile.",
        default: "enabled",
        edit: EditSafety::Bool { default: true },
    },
    KnobSpec {
        section: "agents",
        key: "antigravity",
        doc: "Whether future AIDA scaffold/refresh passes manage the Antigravity profile.",
        default: "enabled",
        edit: EditSafety::Bool { default: true },
    },
    // --- [contained] — sandbox + egress posture (read-only: security-relevant). ---
    // trace:BUG-2486 | ai:codex
    KnobSpec {
        section: "contained",
        key: crate::vendors::codex_auth_hints::MIN_GRANT_KEY,
        doc: "Minimum usable child grant in seconds when the ChatGPT token caps its lifetime.",
        default: "1800",
        edit: EditSafety::ReadOnly {
            reason: "trusted launch policy — edit default-branch .aida/config.toml deliberately",
        },
    },
    KnobSpec {
        section: "contained",
        key: "enable",
        doc: "Sandbox posture: run agents under Claude Code's native --settings sandbox.",
        default: "disabled",
        edit: EditSafety::ReadOnly {
            reason: "sandbox posture — edit .aida/config.toml deliberately",
        },
    },
    KnobSpec {
        section: "contained",
        key: "allowed_hosts",
        doc: "Egress allowlist for sandboxed agents; empty means no egress restriction.",
        default: "(none)",
        edit: EditSafety::ReadOnly {
            reason: "egress allowlist — edit .aida/config.toml deliberately",
        },
    },
    KnobSpec {
        section: "contained",
        key: "os_wrap",
        doc: "The bwrap OS-sandbox master switch (distinct from `enable`); strictly opt-in.",
        default: "false",
        edit: EditSafety::ReadOnly {
            reason: "OS-sandbox switch — edit .aida/config.toml deliberately",
        },
    },
    KnobSpec {
        section: "contained",
        key: "read_allowlist",
        doc: "Strict read-confinement paths under os_wrap; empty binds the host root read-only.",
        default: "(none)",
        edit: EditSafety::ReadOnly {
            reason: "read confinement — edit .aida/config.toml deliberately",
        },
    },
    KnobSpec {
        section: "contained",
        key: "managed_domains_only",
        doc: "Hard egress deny (managed set + allowed_hosts only), no approval prompt.",
        default: "false",
        edit: EditSafety::ReadOnly {
            reason: "egress deny — edit .aida/config.toml deliberately",
        },
    },
    // --- [permissions] — computed per-agent launch posture, menu-editable via
    // `config permissions set` (STORY-1131). ---
    // trace:STORY-1127 trace:STORY-1131 | ai:codex
    KnobSpec {
        section: "permissions",
        key: "claude",
        doc: "Computed effective Claude launch permission tier; cycle to write the selected posture.",
        default: "native",
        edit: EditSafety::Enum {
            allowed: &["native", "contained", "bypass"],
        },
    },
    KnobSpec {
        section: "permissions",
        key: "codex",
        doc: "Computed effective Codex launch permission tier; cycle to write the selected posture.",
        default: "native",
        edit: EditSafety::Enum {
            allowed: &["native", "contained", "bypass"],
        },
    },
    KnobSpec {
        section: "permissions",
        key: "antigravity",
        doc: "Computed effective Antigravity launch permission tier; cycle to write the selected posture.",
        default: "native",
        edit: EditSafety::Enum {
            allowed: &["native", "contained", "bypass"],
        },
    },
    // --- [mcp] — derived project-local AIDA MCP registration. ---
    // trace:STORY-1131 | ai:codex
    KnobSpec {
        section: "mcp",
        key: "aida_registered",
        doc: "Whether this project has a local `.mcp.json` AIDA MCP server registration.",
        default: "no",
        edit: EditSafety::Bool { default: false },
    },
    // --- [seat] — seat authority grant policies (read-only: security-relevant). ---
    // trace:TASK-1787 | ai:antigravity
    KnobSpec {
        section: "seat",
        key: "mandate_relay_parent_renewal",
        doc: "Allow explicit relay-parent-renewal mandates to replace expiring relay parents. Global ~/.aida/config.toml only; defaults off. Relay must read relay.grant and install its handle before relaunch.",
        default: "false",
        edit: EditSafety::ReadOnly { reason: "operator authority — edit global ~/.aida/config.toml deliberately" },
    },
    KnobSpec {
        section: "seat",
        key: "max_grant_hours",
        doc: "Maximum role grant lifetime in hours (default 24, hard ceiling 168h).",
        default: "24",
        edit: EditSafety::ReadOnly {
            reason: "grant lifetime ceiling — edit ~/.aida/config.toml or .aida/config.toml deliberately",
        },
    },
    // trace:STORY-2828 | ai:claude
    KnobSpec {
        section: "seat",
        key: "inline_grant_max_hours",
        doc: "Maximum lifetime in hours of the one-time grant `aida agent new` mints (default 8, never above max_grant_hours or the 168h hard ceiling). Raise it in the global config only; a project value can only lower it.",
        default: "8",
        edit: EditSafety::ReadOnly {
            reason: "grant lifetime ceiling — edit ~/.aida/config.toml deliberately",
        },
    },
    // trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
    KnobSpec {
        section: "seat.default_delegations",
        key: "*",
        doc: "Default child seats delegated by `aida role enter <seat>` when neither `--delegate-seat` nor `--no-delegate` is passed (advisor defaults to advisor, implementer, integrator, reviewer, every other seat to itself; always intersected with your team roster). Global ~/.aida/config.toml sets or widens defaults; project .aida/config.toml may only narrow them.",
        default: "advisor = [\"advisor\", \"implementer\", \"integrator\", \"reviewer\"]",
        edit: EditSafety::ReadOnly {
            reason: "seat delegation policy — edit ~/.aida/config.toml deliberately",
        },
    },
    // --- [mandate] — mandate lifetime cap (read-only: security-relevant). ---
    // trace:STORY-2828 | ai:claude
    KnobSpec {
        section: "mandate",
        key: "max_ttl_hours",
        doc: "Maximum mandate lifetime in hours for `aida mandate start --ttl` and `renew --for` (default 24, hard ceiling 168h). Raise it in the global config only; a project value can only lower it.",
        default: "24",
        edit: EditSafety::ReadOnly {
            reason: "mandate lifetime ceiling — edit ~/.aida/config.toml deliberately",
        },
    },
    // --- [burndown]. ---
    KnobSpec {
        section: "burndown",
        key: "verbose",
        doc: "Default visibility for `aida burndown run`: stream live drain progress unless `--quiet` is passed.",
        default: "false",
        edit: EditSafety::Bool { default: false },
    },
    // trace:TASK-1172 trace:TASK-1175
    KnobSpec {
        section: "burndown",
        key: "order",
        doc: "How the ready set is ordered before a wave is fanned: by priority (high first, ties by queue-insertion time), or strict queue-insertion order (oldest queued first).",
        default: "priority",
        edit: EditSafety::Enum {
            allowed: &["priority", "queue"],
        },
    },
    // --- [mailbox]. ---
    KnobSpec {
        section: "mailbox",
        key: "act_on_mail",
        doc: "How a session reacts to unread mail: surface-and-recommend, or escalate-per-cascade.",
        default: "surface-and-recommend",
        edit: EditSafety::Enum {
            allowed: &["surface-and-recommend", "escalate-per-cascade"],
        },
    },
    KnobSpec {
        section: "mailbox",
        key: "autosync",
        doc: "Auto-publish the local mailbox on the pull/push store legs (env: AIDA_MAILBOX_AUTOSYNC).",
        default: "true",
        edit: EditSafety::ReadOnly {
            reason: "resolution involves AIDA_MAILBOX_AUTOSYNC — set via config.toml or env",
        },
    },
    // --- [advisor]. ---
    KnobSpec {
        section: "advisor",
        key: "calibration_mode",
        doc: "When on, every advisor punt emits two verdicts to mine substrate gaps (cost: both runs fire).",
        default: "off",
        edit: EditSafety::ReadOnly {
            reason: "doubles drain cost — set deliberately in .aida/config.toml",
        },
    },
    // --- [review]. trace:STORY-1415 | ai:claude ---
    // trace:STORY-2763 | ai:codex
    KnobSpec {
        section: "review",
        key: "freshness",
        doc: "Review freshness assurance: fast or strict (trusted default-branch configuration).",
        default: "fast",
        edit: EditSafety::ReadOnly {
            reason: "protected review policy — operator edits default-branch config deliberately",
        },
    },
    KnobSpec {
        section: "review",
        key: "freshness_strict_paths",
        doc: "Path globs that force strict review freshness even under fast policy.",
        default: "[]",
        edit: EditSafety::ReadOnly {
            reason: "protected review policy — operator edits default-branch config deliberately",
        },
    },
    KnobSpec {
        section: "review",
        key: "mass_change_mode",
        doc: "Temporary mass-change review mode: acceptance gaps deferred, not blocking, until its window closes.",
        default: "off",
        edit: EditSafety::ReadOnly {
            reason: "toggle with `aida review mode mass-change on|off` — the on-verb stamps the clock",
        },
    },
    // trace:STORY-2913 | ai:claude
    KnobSpec {
        section: "review",
        key: "blocking_tiers",
        doc: "Finding classes that block a merge (p1, p2, p3, data-loss, security-authority-bypass, unmet-claimed-ac, test-gap, style); the rest are approved and filed as linked follow-ups. Read from the default branch; unset or invalid, every finding blocks.",
        default: "(every finding blocks)",
        edit: EditSafety::ReadOnly {
            reason: "operator or mandate authority — use `aida review blocking-tiers set`",
        },
    },
    // trace:STORY-2821 | ai:claude
    KnobSpec {
        section: "review",
        key: "stale_base",
        doc: "Which stale PR heads a reviewer launch refuses: refuse-on-overlap (base moved and touched a file the PR touches), refuse-on-conflict (base no longer merges cleanly), or warn (never; the reviewer is told how stale the head is).",
        default: "refuse-on-overlap",
        edit: EditSafety::Enum {
            allowed: &crate::pr_rebase::StaleBasePolicy::ALLOWED,
        },
    },
    // trace:STORY-1476 | ai:claude — code-exec opt-in: read ONLY from
    // ~/.aida/config.toml; a repo-level value is ignored on purpose.
    KnobSpec {
        section: "review",
        key: "run_acceptance_commands",
        doc: "Whether graded review may execute acceptance commands written into a spec (global config only; default off).",
        default: "false",
        edit: EditSafety::ReadOnly {
            reason: "code-exec opt-in: edit ~/.aida/config.toml by hand",
        },
    },
    KnobSpec {
        section: "review",
        key: "acceptance_command_allow",
        doc: "Allowlist of exact command word-sequences graded review may run; a trailing `*` permits any arguments, a lone `*` permits anything.",
        default: "(none)",
        edit: EditSafety::ReadOnly {
            reason: "code-exec allowlist: edit ~/.aida/config.toml by hand",
        },
    },
    // trace:STORY-1655 | ai:claude — approval-authority opt-in: read ONLY
    // from ~/.aida/config.toml; a repo-level value is ignored with a warning.
    KnobSpec {
        section: "review",
        key: "solo_human_self_approval",
        doc: "Let a human at a terminal approve work their own session claimed, after a typed confirmation (global config only; default off; never in the AIDA repository).",
        default: "false",
        edit: EditSafety::ReadOnly {
            reason: "approval-authority opt-in: edit ~/.aida/config.toml by hand",
        },
    },
    // --- [protocol]. trace:TASK-1290 ---
    KnobSpec {
        section: "protocol",
        key: "enforce",
        doc: "Untraced acceptance criteria at `aida queue done`: warn (default) or refuse.",
        default: "warn",
        edit: EditSafety::Enum {
            allowed: &["warn", "refuse"],
        },
    },
    // --- [archive]. ---
    KnobSpec {
        section: "archive",
        key: "auto_after_days",
        doc: "Auto-sweep completed/rejected specs older than N days on `aida pull` (clamped >=7; env: AIDA_AUTO_ARCHIVE).",
        default: "disabled",
        edit: EditSafety::Integer { min: 7, max: 365 },
    },
    // --- [list]. trace:BUG-783 ---
    KnobSpec {
        section: "list",
        key: "show_hidden_hints",
        doc: "Footer the archived/deferred hidden-count nudges on the default `aida list` view (off = quiet).",
        default: "off",
        edit: EditSafety::Bool { default: false },
    },
    // trace:STORY-1644 | ai:claude
    KnobSpec {
        section: "list",
        key: "default_sort",
        doc: "`aida list` order when no `--sort` is passed; `id` = natural numeric ID order (FAQ-2 before FAQ-11).",
        default: "id",
        edit: EditSafety::Enum {
            allowed: crate::LIST_SORT_VALUES,
        },
    },
    KnobSpec {
        section: "list",
        key: "agent_limit",
        doc: "Agent-mode row cap for a bare `aida list`; 0 = unbounded; cuts are announced (env: AIDA_LIST_LIMIT).",
        default: "100",
        edit: EditSafety::Integer {
            min: 0,
            max: 100_000,
        },
    },
    // --- [history]. trace:STORY-1644 | ai:claude ---
    KnobSpec {
        section: "history",
        key: "limit",
        doc: "Default row count for `aida history` when no `--limit` is passed (env: AIDA_HISTORY_LIMIT).",
        default: "20",
        edit: EditSafety::Integer {
            min: 1,
            max: 100_000,
        },
    },
    // --- [land]. The ranges are land run's own. trace:BUG-2571 | ai:claude ---
    KnobSpec {
        section: "land",
        key: "max_reviews",
        doc: "How many reviewers `aida land run` keeps running at once.",
        default: "2",
        edit: EditSafety::Integer {
            min: crate::land::run::MAX_REVIEWS.min,
            max: crate::land::run::MAX_REVIEWS.max,
        },
    },
    KnobSpec {
        section: "land",
        key: "max_lanes",
        doc: "How many rework lanes `aida land run` keeps running at once.",
        default: "2",
        edit: EditSafety::Integer {
            min: crate::land::run::MAX_LANES.min,
            max: crate::land::run::MAX_LANES.max,
        },
    },
    KnobSpec {
        section: "land",
        key: "review_timeout_secs",
        doc: "How long `aida land run` lets a reviewer run without a verdict before stopping it.",
        default: "2700",
        edit: EditSafety::Integer {
            min: crate::land::run::REVIEW_TIMEOUT_SECS.min,
            max: crate::land::run::REVIEW_TIMEOUT_SECS.max,
        },
    },
    // trace:TASK-3796 | ai:claude
    KnobSpec {
        section: "land",
        key: crate::land::housekeeping::AUTO_RELEASE_KEY,
        doc: "Whether `aida land run` housekeeping releases a dead lane's lease once its work is saved, and sends orphaned In-Progress specs back to the queue. Off: it saves the work and reports.",
        default: "off",
        edit: EditSafety::Bool { default: false },
    },
    // trace:STORY-2768 | ai:claude
    KnobSpec {
        section: "land",
        key: "wip_max",
        doc: "How many open changes the project carries before `aida queue work` refuses to start a new spec (rework and review pickups are never limited; `--over-wip` overrides).",
        default: "10",
        edit: EditSafety::Integer {
            min: crate::land::run::WIP_MAX.min,
            max: crate::land::run::WIP_MAX.max,
        },
    },
    // --- [landing]: the landing policy, read from the default branch only.
    // `mode` is the one user setting (operator direction 2026-11-18); the
    // merger, promotion and required-check controls stay internal.
    // trace:STORY-2897 trace:TASK-3818 | ai:claude ---
    KnobSpec {
        section: "landing",
        key: "mode",
        doc: "What a merge into the default branch waits for: `ci-gated` (CI on the head) or `review-gated` (an independent approval at the exact head and no hold; CI runs after the merge).",
        default: "ci-gated",
        edit: EditSafety::ReadOnly {
            reason: "landing policy is read from the default branch only: change it in a reviewed PR to .aida/config.toml (`aida land mode set` will reconcile the forge)",
        },
    },
    // trace:STORY-2897 | ai:claude
    KnobSpec {
        section: "landing",
        key: "red_main.fix_window",
        doc: "How long a confirmed red main may wait for a fix before the red-main watch recommends a revert (a duration such as `2h` or `90m`).",
        default: "2h",
        edit: EditSafety::Duration {
            min_secs: 60,
            max_secs: 7 * 24 * 3600,
        },
    },
    // trace:TASK-3903 | ai:codex
    KnobSpec {
        section: "landing",
        key: "watch_host",
        doc: "Node ID that schedules the red-main watch.",
        default: "every clone",
        edit: EditSafety::ReadOnly { reason: "set watch_host in the default branch project config" },
    },
    // trace:TASK-3912 | ai:claude
    KnobSpec {
        section: "landing",
        key: "max_prs_per_train",
        doc: "At most this many PRs ride one automatic merge train; the rest wait for the next train in order. Unset keeps 10. An explicit `aida pr train` keeps its own --max.",
        default: "10",
        edit: EditSafety::ReadOnly {
            reason: "landing policy is read from the default branch only: change it in a reviewed PR to the project config",
        },
    },
    KnobSpec {
        section: "landing",
        key: "train_ci",
        doc: "When a merge train may land without its own CI. `always` (the default) waits for it. `skip-identical` lets a train with one PR use that PR's newest full CI run when it tested the same files. `skip-disjoint` acts like `always`.",
        default: "always",
        edit: EditSafety::ReadOnly { reason: "set train_ci in the default branch project config" },
    },
    // trace:STORY-3181 | ai:claude
    KnobSpec {
        section: "landing",
        key: "auto_train_supervised_under_mandate",
        doc: "Whether the automatic merge train may land a supervised PR that an active mandate covers. Off (the default), the automatic train leaves every supervised PR for a human; a manual `aida pr train` is unchanged.",
        default: "false",
        edit: EditSafety::ReadOnly {
            reason: "landing policy is read from the default branch only: change it in a reviewed PR to the project config",
        },
    },
    // trace:STORY-3038 | ai:codex
    KnobSpec {
        section: "gate.unset_mode",
        key: "default",
        doc: "An unset mode stays supervised by default. Use approved-small to preview eligibility for Approved specs tagged small outside strict-tier paths, or drain with a drain_types list.",
        default: "supervised",
        edit: EditSafety::ReadOnly {
            reason: "change the default in a reviewed PR to .aida/config.toml",
        },
    },
    // --- [telemetry]. ---
    KnobSpec {
        section: "telemetry",
        key: "enabled",
        doc: "Local usage telemetry at ~/.aida/usage.jsonl (env: AIDA_TELEMETRY; never phoned home).",
        default: "enabled",
        edit: EditSafety::Bool { default: true },
    },
    // --- [field_study] (SPIKE-67) — the formerly-drifted knob (STORY-671 #3). ---
    KnobSpec {
        section: "field_study",
        key: "enabled",
        doc: "Observe-only rule-adherence field study log at .aida (env: AIDA_FIELD_STUDY; honors AIDA_TELEMETRY=0).",
        default: "disabled",
        edit: EditSafety::Bool { default: false },
    },
    // --- [intake]. ---
    KnobSpec {
        section: "intake",
        key: "disposition_bias",
        doc: "Headless advisor INTAKE pass bias when proposing approve/reject/park/queue per open spec.",
        default: "(built-in)",
        edit: EditSafety::ReadOnly {
            reason: "INTAKE policy — set deliberately in .aida/config.toml",
        },
    },
    KnobSpec {
        section: "intake",
        key: "on_apply",
        doc: "What an `aida intake --apply` pass executes for each proposed disposition.",
        default: "(built-in)",
        edit: EditSafety::ReadOnly {
            reason: "INTAKE policy — set deliberately in .aida/config.toml",
        },
    },
    KnobSpec {
        section: "intake",
        key: "do_not_approve_classes",
        doc: "Spec classes the INTAKE pass will never auto-approve.",
        default: "(built-in)",
        edit: EditSafety::ReadOnly {
            reason: "INTAKE policy — set deliberately in .aida/config.toml",
        },
    },
    // --- [ultraplan]. ---
    KnobSpec {
        section: "ultraplan",
        key: "mode",
        doc: "Whether AIDA proactively suggests `aida ultraplan <SPEC>`: never / on-demand / suggested.",
        default: "on-demand",
        edit: EditSafety::Enum {
            allowed: &["never", "on-demand", "suggested"],
        },
    },
    // --- [presence] (STORY-561). ---
    KnobSpec {
        section: "presence",
        key: "consumers",
        doc: "Whether presence-aware consumers act on the away/home signal.",
        default: "on",
        edit: EditSafety::ReadOnly {
            reason: "presence wiring — set deliberately in .aida/config.toml",
        },
    },
    KnobSpec {
        section: "presence",
        key: "away_drain",
        doc: "Drain mode used while you are away (e.g. headless-both).",
        default: "headless-both",
        edit: EditSafety::Enum {
            allowed: &[
                "headless-both",
                "headless-escalate-defaults",
                "headless-park",
            ],
        },
    },
    KnobSpec {
        section: "presence",
        key: "home_offer",
        doc: "What presence offers when you return home.",
        default: "surface",
        edit: EditSafety::Enum {
            allowed: &["surface", "dont-block"],
        },
    },
    // trace:TASK-1059 | ai:claude
    KnobSpec {
        section: "presence",
        key: "questions",
        doc: "Whether pending decisions (aida questions) surface in aida status while you are away.",
        default: "quiet-when-away",
        edit: EditSafety::Enum {
            allowed: &["quiet-when-away", "always-surface"],
        },
    },
    // --- [hints]. ---
    KnobSpec {
        section: "hints",
        key: "workflow_hints",
        doc: "Inline state-transition hints (queue drained -> open PR, etc.); env: AIDA_HINTS overrides per-shell.",
        default: "enabled",
        edit: EditSafety::Bool { default: true },
    },
    // --- [ui] — glyph profile + theme. ---
    KnobSpec {
        section: "ui",
        key: "glyphs",
        doc: "Active glyph profile (unicode / ascii / ...); env: AIDA_GLYPHS overrides.",
        default: "unicode",
        edit: EditSafety::ReadOnly {
            reason: "use `aida config glyph` to change the glyph profile",
        },
    },
    KnobSpec {
        section: "ui",
        key: "theme",
        doc: "Named glyph theme applied on top of the profile.",
        default: "(none)",
        edit: EditSafety::ReadOnly {
            reason: "use `aida config glyph` to change the theme",
        },
    },
    // --- [seats] (STORY-620) — data-driven key set; section wildcard. ---
    KnobSpec {
        section: "seats",
        key: "*",
        doc: "Which seat (operator `aida human` vs advisor `aida advisor`) this configurable bucket shows on.",
        default: "(per-key default)",
        edit: EditSafety::ReadOnly {
            reason: "seat routing — set deliberately in .aida/config.toml",
        },
    },
    // --- [team] (STORY-647) — RBAC guardrail; concrete rows + permission-map wildcard. ---
    KnobSpec {
        section: "team",
        key: "strict",
        doc: "RBAC guardrail strict mode (NOT security): non-rostered = least-privilege, refusals roster-authoritative.",
        default: "false",
        edit: EditSafety::ReadOnly {
            reason: "RBAC guardrail — set deliberately in .aida/config.toml",
        },
    },
    KnobSpec {
        section: "team",
        key: "protected_tags",
        doc: "Tags whose specs require the protected role to modify (guardrail, not access control).",
        default: "(none)",
        edit: EditSafety::ReadOnly {
            reason: "RBAC guardrail — set deliberately in .aida/config.toml",
        },
    },
    KnobSpec {
        section: "team",
        key: "protected_role",
        doc: "Minimum role required to modify a protected-tag spec.",
        default: "(default)",
        edit: EditSafety::ReadOnly {
            reason: "RBAC guardrail — set deliberately in .aida/config.toml",
        },
    },
    KnobSpec {
        section: "team",
        key: "*",
        doc: "Per-operation minimum role in the RBAC guardrail permission map.",
        default: "(default)",
        edit: EditSafety::ReadOnly {
            reason: "RBAC guardrail — set deliberately in .aida/config.toml",
        },
    },
];

/// Look up a knob's declaration in [`CONFIG_KNOBS`]: an exact `(section, key)`
/// match wins; failing that, the `(section, "*")` section-wildcard entry covers
/// data-driven key sets. `None` when the section is undeclared entirely.
// trace:STORY-671 | ai:claude
fn config_knob_spec(section: &str, key: &str) -> Option<&'static KnobSpec> {
    CONFIG_KNOBS
        .iter()
        .find(|k| k.section == section && k.key == key)
        .or_else(|| {
            CONFIG_KNOBS
                .iter()
                .find(|k| k.section == section && k.key == "*")
        })
}

/// Every config section `aida config show` is expected to render — DERIVED from
/// [`CONFIG_KNOBS`] (STORY-671), not a hand-maintained list. This is the drift
/// tripwire's known-section set: each `[section]` AIDA reads from
/// `.aida/config.toml`, `~/.aida/agents.toml`, or `~/.aida/config.toml` is
/// declared by at least one [`KnobSpec`], and the anti-drift test asserts
/// [`policy_registry`] emits exactly these. A new knob in a brand-new section
/// shows up here automatically the moment its `KnobSpec` is declared — there is
/// no separate list to forget. Consumed by the anti-drift tests (the only
/// caller; `policy_registry` enumerates the resolvers directly).
// trace:STORY-671 trace:TASK-793 | ai:claude
#[cfg(test)]
fn known_config_sections() -> Vec<&'static str> {
    let mut seen = Vec::new();
    for knob in CONFIG_KNOBS {
        if !seen.contains(&knob.section) {
            seen.push(knob.section);
        }
    }
    seen
}

/// Render the full effective policy surface for `aida config show`. Iterates the
/// central [`policy_registry`] — each registered section is shown with its
/// resolved value + source (default / project `.aida/config.toml` / global
/// `~/.aida/agents.toml` / global `~/.aida/config.toml` / env). This is the
/// runtime complement to `docs/environment-variables.md`.
///
/// Anti-drift (BUG-533 slice 2 / TASK-793): this renderer no longer hardcodes
/// the section list — it walks whatever [`policy_registry`] returns, so a knob
/// added there surfaces here for free. [`KNOWN_CONFIG_SECTIONS`] +
/// `policy_registry_covers_known_sections` keep the registry from silently
/// falling behind a newly-added config section.
// trace:TASK-793 trace:BUG-533 | ai:claude
fn render_effective_policy(project_root: &std::path::Path) {
    println!();
    println!("{}", "Effective Policy:".blue().bold());

    for section in policy_registry(project_root) {
        section.print();
    }

    let environment = aida_core::exec_context::Environment::capture();
    let tuning_root = crate::session::headless_worktree_root();
    for profile in &aida_core::vendors::PROFILES {
        println!(
            "{}",
            agent_tuning_section(&tuning_root, profile, &environment)
        );
    }

    println!();
    println!(
        "  {}",
        "Override any AIDA_* env var per docs/environment-variables.md.".dimmed()
    );
}

// trace:TASK-3171 | ai:codex
fn agent_tuning_section(
    project_root: &std::path::Path,
    profile: &aida_core::vendors::VendorProfile,
    environment: &aida_core::exec_context::Environment,
) -> String {
    use aida_core::agents_config::AgentSeat::*;
    let vendor = profile.session_name;
    let tiers = aida_core::agents_config::resolve_agent_model_tiers(project_root, vendor);
    let mut lines = vec![
        format!("\n[agents.{vendor}]"),
        format!("  tiers: {:?}", tiers.tiers),
    ];
    for seat in [Implementer, Reviewer, Advisor, Integrator, Product, Trivial] {
        let (tuning, model_source, effort_source) =
            crate::session::effective_agent_tuning(project_root, vendor, seat, environment);
        let model = if profile.manages_headless_model() {
            format!(
                "{} ({model_source})",
                tuning.model.as_deref().unwrap_or("default").escape_debug()
            )
        } else {
            "unmanaged by headless launch".to_string()
        };
        lines.push(format!(
            "  {}: model={model}, effort={} ({effort_source})",
            seat.as_str(),
            tuning.effort.as_deref().unwrap_or("default").escape_debug()
        ));
    }
    lines.join("\n")
}

// trace:STORY-1127 | ai:codex
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct PermissionPostureReport {
    pub agents: Vec<PermissionPostureRow>,
    pub confirm_bypass: String,
    pub confirm_bypass_source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<PermissionPostureFinding>,
    // trace:STORY-4487 | ai:claude
    pub roles: Vec<crate::agent_config::RoleContainment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles_error: Option<String>,
}

// trace:STORY-1127 | ai:codex
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct PermissionPostureRow {
    pub agent: String,
    pub tier: String,
    pub tier_source: String,
    pub flags: Vec<String>,
    pub interactive_flags: Vec<String>,
    pub headless_flags: Vec<String>,
    pub flags_source: String,
    pub prompts: String,
    pub interactive_prompts: String,
    pub headless_prompts: String,
    pub sandboxed: String,
    /// Which source decided `sandboxed`: a launch flag in `default_flags`
    /// beats Codex's own `sandbox_mode`. trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    pub sandbox_source: String,
    /// `[agents] contained` is on and this vendor cannot run contained, so
    /// AIDA refuses the launch; `flags` apply only once containment is off.
    pub refused_under_containment: bool,
    pub network: String,
    pub writable_roots: Vec<String>,
    pub net_effect: String,
    // trace:BUG-2513 | ai:codex
    pub launch_readiness: String,
    pub launch_fix: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<PermissionPostureFinding>,
}

// trace:STORY-1127 | ai:codex
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct PermissionPostureFinding {
    pub severity: String,
    pub id: String,
    pub agent: String,
    pub summary: String,
    pub source: String,
}

#[derive(Debug, Clone)]
struct ScopedValue<T> {
    value: T,
    source: PolicySource,
}

#[derive(Debug, Clone, Default)]
struct CodexConfigPosture {
    sandbox_mode: Option<ScopedValue<String>>,
    approval_policy: Option<ScopedValue<String>>,
    workspace_table_source: Option<PolicySource>,
    network_access: Option<ScopedValue<bool>>,
    writable_roots: Option<ScopedValue<Vec<String>>>,
}

/// `aida config permissions show` — read-only effective permission posture.
// trace:STORY-1127 | ai:codex
pub(crate) fn handle_config_permissions_command(cmd: &ConfigPermissionsCommand) -> Result<()> {
    match cmd {
        // trace:TASK-3048 | ai:codex
        ConfigPermissionsCommand::ConformanceLaunch {
            fixture_root,
            credential,
        } => {
            let parent = aida_core::exec_context::Environment::capture();
            crate::launch::agy::diagnostic_launch(fixture_root, credential, &parent)?;
        }
        ConfigPermissionsCommand::RuntimePolicy { vendor } => {
            println!(
                "{}",
                serde_json::to_string(&crate::containment::runtime_policy(vendor)?)?
            );
        }
        // trace:TASK-2705 | ai:codex
        ConfigPermissionsCommand::Probe { vendor, json } => {
            let project_root = main_worktree_root_from(&find_project_root()?);
            let report = crate::containment::probe(&project_root, vendor);
            let structured = *json || output_format_is_json() || aida_agent_output_truthy();
            if structured {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}: {:?}: {}", vendor, report.status, report.cause);
                println!("Shared backend vendor launch: unsupported; probe AIDA containment applied: false");
            }
            if report.status != crate::containment::ProbeStatus::Ready {
                // The report already contains the refusal cause. Preserve the
                // nonzero exit without appending an agent-mode TOON error to JSON.
                // trace:TASK-2705 | ai:codex
                if structured {
                    return Err(crate::TypedPayloadEmitted.into());
                }
                anyhow::bail!("containment probe did not pass: {}", report.cause);
            }
        }
        ConfigPermissionsCommand::Show { json, verbose } => {
            let report = permission_posture_show_report(&find_project_root()?);
            if *json || output_format_is_json() || aida_agent_output_truthy() {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                render_permission_posture_report(&report, *verbose);
            }
        }
        ConfigPermissionsCommand::Set {
            tier,
            local,
            role: Some(role),
            ..
        } => set_role_posture(
            &crate::agent_launch_project_root_from(&find_project_root()?),
            *tier,
            role,
            *local,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
        )?,
        ConfigPermissionsCommand::Set {
            tier, user, local, ..
        } => {
            let tier = match tier {
                ConfigPermissionSetTier::Contained => ConfigPermissionTier::Contained,
                ConfigPermissionSetTier::Native => ConfigPermissionTier::Native,
                ConfigPermissionSetTier::Bypass => ConfigPermissionTier::Bypass,
                ConfigPermissionSetTier::Uncontained => {
                    anyhow::bail!("Use `aida config permissions set uncontained --role <ROLE>`.")
                }
            };
            let project_root = main_worktree_root_from(&find_project_root()?);
            let scope = PermissionPostureScope::from_flags(*user, *local)?;
            // trace:BUG-1667 | ai:claude
            let stdin = std::io::stdin();
            let Some(result) = set_permission_posture_gated(
                &project_root,
                tier,
                scope,
                bypass_confirm_terminal(),
                &mut stdin.lock(),
                &mut std::io::stdout(),
            )?
            else {
                return Ok(());
            };
            println!(
                "{} permission posture set to {:?} ({})",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                tier,
                scope.label()
            );
            for path in result.edited_paths {
                println!("  wrote {}", path.display());
            }
            for path in result.backup_paths {
                println!("  backup {}", path.display());
            }
        }
    }
    Ok(())
}

/// Whether a person is plausibly at an interactive terminal: BOTH stdin and
/// stdout must be terminals. Goes through the test seam so a test can pin the
/// answer instead of inheriting the shell `cargo test` runs in.
// trace:BUG-1667 | ai:claude
pub(crate) fn bypass_confirm_terminal() -> bool {
    crate::authority_stdin_is_terminal() && crate::authority_stdout_is_terminal()
}

/// The plain explanation printed when the bypass posture is refused for lack
/// of a person at a terminal.
// trace:BUG-1667 | ai:claude
pub(crate) const BYPASS_NEEDS_TERMINAL: &str =
    "the bypass posture needs a person at an interactive terminal to confirm it. \
Bypass lets every later agent launch skip permission prompts and gives Codex full access \
(sandbox off, no approvals), so it cannot be set from a script, a pipe, or an agent. \
Nothing was written. To set it, run `aida config permissions set bypass` yourself in a terminal.";

/// Ask the person at the terminal to confirm the bypass posture. Anything but
/// an explicit `y`/`yes` is a No, including an empty line, end of input, and a
/// read error.
// trace:BUG-1667 | ai:claude
fn confirm_bypass_at_terminal(
    scope: PermissionPostureScope,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> bool {
    let _ = writeln!(
        out,
        "{}",
        "WARNING: bypass lets every later agent launch skip permission prompts and writes a \
         full-access Codex default (sandbox off, no approvals)."
            .red()
            .bold()
    );
    let _ = write!(
        out,
        "Set the bypass posture for {} config? [y/N]: ",
        scope.label()
    );
    let _ = out.flush();
    confirmed_yes(input)
}

fn confirmed_yes(input: &mut dyn std::io::BufRead) -> bool {
    let mut answer = String::new();
    match input.read_line(&mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    }
}

// trace:STORY-4487 | ai:codex
fn set_role_posture(
    root: &std::path::Path,
    tier: ConfigPermissionSetTier,
    role: &str,
    local: bool,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    use ConfigPermissionSetTier::*;
    if local || !matches!(tier, Contained | Uncontained) {
        anyhow::bail!("Use `aida config permissions set <contained|uncontained> --role <ROLE>` for the user's file.");
    }
    if role.is_empty()
        || !role
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        anyhow::bail!(
            "Use a nonempty role name with only lowercase ASCII letters, digits, - and _."
        );
    }
    if tier == Uncontained {
        if !bypass_confirm_terminal() {
            anyhow::bail!("Setting an uncontained role requires a person at an interactive terminal on stdin and stdout.");
        }
        write!(out, "Later `aida agent new --role {role}` launches will run without the sandbox and without permission prompts. Allow this for {role}? [y/N]: ")?;
        out.flush()?;
        if !confirmed_yes(input) {
            writeln!(out, "Role unchanged, nothing was written.")?;
            return Ok(());
        }
    }
    write_role_posture(root, role, tier == Contained, out)
}

// trace:STORY-4487 | ai:codex
/// The one lock of every writer of the user's agents.toml (0600, no link, 3 s).
// trace:STORY-4487 | ai:claude
pub(crate) fn lock_user_agents(path: &std::path::Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::time::{Duration, Instant};
    std::fs::create_dir_all(path.parent().context("agents.toml has no folder")?)?;
    let lock = std::fs::File::options()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.with_extension("toml.lock"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let busy = format!(
        "another aida command is changing {}; try again",
        path.display()
    );
    match crate::gate::kernel_deps::lock_exclusive_until(&lock, deadline) {
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => anyhow::bail!(busy),
        locked => locked?,
    }
    anyhow::ensure!(lock.metadata()?.nlink() == 1, "linked agents.toml.lock");
    lock.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(lock)
}

fn write_role_posture(
    root: &std::path::Path,
    role: &str,
    contained: bool,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    use crate::agent_config::{role_contained_in, role_uncontained_from, RoleContainment};
    use std::os::unix::fs::PermissionsExt;
    let home = aida_home_dir().context("cannot resolve home directory")?;
    let path = home.join(".aida/agents.toml");
    let lock = lock_user_agents(&path)?;
    let read = || match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let original = read()?;
    let body = original.as_deref().unwrap_or_default();
    let mut doc = (body.parse::<DocumentMut>())
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let mode = match original {
        Some(_) => path.metadata()?.permissions().mode() & !0o022,
        None => 0o600,
    };
    let mut table = doc.as_table_mut();
    for key in ["agents", "roles", role] {
        if table.contains_key(key) && !table.contains_table(key) {
            anyhow::bail!("{}: expected a table for {key}", path.display());
        }
        table = ensure_child_table(table, key);
    }
    let item = table.entry("contained").or_insert(value(contained));
    let Some(old) = item.as_value_mut().filter(|v| v.is_bool()) else {
        anyhow::bail!(
            "{}: expected a boolean for {role}.contained",
            path.display()
        );
    };
    let mut updated = toml_edit::Value::from(contained);
    *updated.decor_mut() = old.decor().clone();
    *old = updated;
    let project = role_contained_in(&root.join(".aida/agents.toml"), role)
        .map_err(|e| anyhow::anyhow!("{}", format!("{e:#}").escape_debug()))?;
    let row = RoleContainment {
        role: role.into(),
        user: Some(contained),
        project,
        uncontained: role_uncontained_from(Some(contained), project),
    };
    aida_core::adoption_projection::refuse_owned_write(&path)?;
    let backup = backup_path(&path);
    aida_core::write_atomic_mode(&backup, body, mode)?;
    if read()? != original {
        anyhow::bail!("{} changed during the edit", path.display());
    }
    aida_core::write_atomic_mode(&path, doc.to_string(), mode)?;
    drop(lock);
    writeln!(out, "  wrote {}", path.display())?;
    writeln!(out, "  backup {}", backup.display())?;
    writeln!(out, "  {role}: {}", role_effect(&row))?;
    Ok(())
}

/// `config permissions set <tier>` with the human gate on the bypass tier.
/// Native and contained only reduce access and are written straight away.
/// Bypass is written only when `at_terminal` holds AND the person answers yes;
/// without a terminal it is an error (non-zero exit) and nothing is written;
/// a No at the terminal writes nothing and returns `Ok(None)`. The gate is
/// unconditional: it does not depend on any launch-time confirmation setting,
/// because this write also lands full access in the Codex config, which no
/// launch-time check sees.
// trace:BUG-1667 | ai:claude
pub(crate) fn set_permission_posture_gated(
    project_root: &std::path::Path,
    tier: ConfigPermissionTier,
    scope: PermissionPostureScope,
    at_terminal: bool,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> Result<Option<PermissionPostureWriteResult>> {
    if tier == ConfigPermissionTier::Bypass {
        if !at_terminal {
            anyhow::bail!("refusing to set the bypass posture: {BYPASS_NEEDS_TERMINAL}");
        }
        if !confirm_bypass_at_terminal(scope, input, out) {
            let _ = writeln!(out, "\nBypass posture not set; nothing was written.");
            return Ok(None);
        }
    }
    if tier == ConfigPermissionTier::Bypass {
        apply_confirmed_bypass_posture(project_root, scope).map(Some)
    } else {
        apply_permission_posture(project_root, tier, scope).map(Some)
    }
}

// trace:STORY-1128 | ai:codex
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PermissionPostureScope {
    Local,
    User,
}

impl PermissionPostureScope {
    fn from_flags(user: bool, _local: bool) -> Result<Self> {
        if user {
            Ok(Self::User)
        } else {
            Ok(Self::Local)
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Local => "project-local",
            Self::User => "user-global",
        }
    }
}

// trace:STORY-1128 | ai:codex
#[derive(Debug, Clone)]
pub(crate) struct PermissionPostureWriteResult {
    pub edited_paths: Vec<std::path::PathBuf>,
    pub backup_paths: Vec<std::path::PathBuf>,
}

// trace:STORY-1128 | ai:codex
pub(crate) fn apply_permission_posture(
    project_root: &std::path::Path,
    tier: ConfigPermissionTier,
    scope: PermissionPostureScope,
) -> Result<PermissionPostureWriteResult> {
    // trace:TASK-1531 | ai:codex
    // Defense in depth: this shared writer is also used by non-interactive
    // setup/doctor paths. Only set_permission_posture_gated may authorize the
    // bypass tier after the terminal confirmation.
    if tier == ConfigPermissionTier::Bypass {
        anyhow::bail!(
            "refusing to write the bypass posture outside the terminal confirmation gate"
        );
    }
    write_permission_posture(project_root, tier, scope, true)
}

/// [`apply_permission_posture`] for a project whose agent selection may
/// leave out Codex: with `codex` false the Codex config file and the
/// `[agents]` Codex table are not written.
// trace:STORY-2838 | ai:claude
pub(crate) fn apply_permission_posture_for_selection(
    project_root: &std::path::Path,
    tier: ConfigPermissionTier,
    scope: PermissionPostureScope,
    codex: bool,
) -> Result<PermissionPostureWriteResult> {
    // Fails closed on its own, before any branching. trace:STORY-2838 | ai:claude
    if tier == ConfigPermissionTier::Bypass {
        anyhow::bail!(
            "refusing to write the bypass posture outside the terminal confirmation gate"
        );
    }
    if !codex {
        return write_permission_posture(project_root, tier, scope, false);
    }
    apply_permission_posture(project_root, tier, scope)
}

// Private so only this module's typed terminal gate can select the bypass
// tier. Keep callers on apply_permission_posture for ordinary posture writes.
// trace:TASK-1531 | ai:codex
fn apply_confirmed_bypass_posture(
    project_root: &std::path::Path,
    scope: PermissionPostureScope,
) -> Result<PermissionPostureWriteResult> {
    write_permission_posture(project_root, ConfigPermissionTier::Bypass, scope, true)
}

fn write_permission_posture(
    project_root: &std::path::Path,
    tier: ConfigPermissionTier,
    scope: PermissionPostureScope,
    codex: bool,
) -> Result<PermissionPostureWriteResult> {
    // trace:BUG-2131 | ai:claude
    if tier == ConfigPermissionTier::Contained {
        aida_core::git_ops::ensure_git_supports_contained()?;
    }
    let paths = permission_posture_paths(project_root, scope)?;
    // trace:STORY-4487 | ai:claude — the user's file is locked until replaced.
    let user = matches!(scope, PermissionPostureScope::User);
    let _lock = user.then(|| lock_user_agents(&paths.agents)).transpose()?;
    let mut edited_paths = Vec::new();
    let mut backup_paths = Vec::new();

    backup_paths.push(backup_file(&paths.agents)?);
    write_agents_posture(&paths.agents, tier, codex)?;
    edited_paths.push(paths.agents);

    // trace:STORY-2838 | ai:claude
    if codex {
        backup_paths.push(backup_file(&paths.codex)?);
        write_codex_posture(&paths.codex, tier)?;
        edited_paths.push(paths.codex);
    }

    Ok(PermissionPostureWriteResult {
        edited_paths,
        backup_paths,
    })
}

#[derive(Debug, Clone)]
struct PermissionPosturePaths {
    agents: std::path::PathBuf,
    codex: std::path::PathBuf,
}

fn permission_posture_paths(
    project_root: &std::path::Path,
    scope: PermissionPostureScope,
) -> Result<PermissionPosturePaths> {
    match scope {
        PermissionPostureScope::Local => Ok(PermissionPosturePaths {
            agents: project_root.join(".aida/agents.toml"),
            codex: project_root.join(".codex/config.toml"),
        }),
        PermissionPostureScope::User => {
            // trace:STORY-2642 | ai:codex — write the same config Codex reads.
            let home = aida_home_dir().context("cannot resolve home directory")?;
            Ok(PermissionPosturePaths {
                agents: home.join(".aida/agents.toml"),
                codex: crate::vendors::host_diagnostics::codex_home(
                    &home,
                    &aida_core::exec_context::Environment::capture(),
                )
                .join("config.toml"),
            })
        }
    }
}

fn backup_file(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let backup = backup_path(path);
    if let Some(parent) = backup.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    match std::fs::read(path) {
        Ok(bytes) => aida_core::write_atomic(&backup, bytes)
            .with_context(|| format!("failed to write {}", backup.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            aida_core::write_atomic(&backup, b"")
                .with_context(|| format!("failed to write {}", backup.display()))?;
        }
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
    Ok(backup)
}

/// The project-relative backups `config permissions --local` writes beside the
/// files it edits: they hold the user's earlier private settings.
// trace:STORY-3315 | ai:claude
pub(crate) fn local_posture_backup_paths() -> Vec<String> {
    let local = permission_posture_paths(std::path::Path::new(""), PermissionPostureScope::Local);
    let paths = local.map(|p| vec![p.agents, p.codex]).unwrap_or_default();
    paths
        .iter()
        .map(|p| backup_path(p).display().to_string())
        .collect()
}

fn backup_path(path: &std::path::Path) -> std::path::PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    path.with_file_name(format!("{name}.bak"))
}

fn load_edit_doc(path: &std::path::Path) -> Result<DocumentMut> {
    match std::fs::read_to_string(path) {
        Ok(body) => body
            .parse::<DocumentMut>()
            .with_context(|| format!("failed to parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn save_edit_doc(path: &std::path::Path, doc: &DocumentMut) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(path, doc.to_string())
        .with_context(|| format!("failed to write {}", path.display()))
}

fn write_agents_posture(
    path: &std::path::Path,
    tier: ConfigPermissionTier,
    with_codex: bool,
) -> Result<()> {
    let mut doc = load_edit_doc(path)?;
    let agents = ensure_root_table(&mut doc, "agents");
    match tier {
        ConfigPermissionTier::Contained => {
            agents["contained"] = value(true);
            agents["bypass"] = value(false);
            if !with_codex {
                return save_edit_doc(path, &doc);
            }
            let codex = ensure_child_table(agents, "codex");
            codex["default_flags"] = value(string_array([
                "--sandbox",
                "workspace-write",
                "--ask-for-approval",
                "never",
            ]));
        }
        ConfigPermissionTier::Native => {
            agents.remove("contained");
            agents.remove("bypass");
            if let Some(codex) = agents.get_mut("codex").and_then(Item::as_table_mut) {
                codex.remove("default_flags");
                if codex.is_empty() {
                    agents.remove("codex");
                }
            }
        }
        ConfigPermissionTier::Bypass => {
            agents["contained"] = value(false);
            agents["bypass"] = value(true);
            let codex = ensure_child_table(agents, "codex");
            codex["default_flags"] =
                value(string_array(["--dangerously-bypass-approvals-and-sandbox"]));
        }
    }
    save_edit_doc(path, &doc)
}

fn write_codex_posture(path: &std::path::Path, tier: ConfigPermissionTier) -> Result<()> {
    let mut doc = load_edit_doc(path)?;
    match tier {
        ConfigPermissionTier::Contained => {
            doc["sandbox_mode"] = value("workspace-write");
            doc["approval_policy"] = value("never");
            let sandbox = ensure_root_table(&mut doc, "sandbox_workspace_write");
            sandbox["network_access"] = value(true);
            // trace:TASK-b6b1278890774ef993d2ebc327862470-729 | ai:codex
            // Like BUG-2418's lane profile, keep host dependency/tool state
            // read-only. Explicitly clear old grants, including in user scope;
            // new dependencies must be fetched on the host outside the lane.
            sandbox["writable_roots"] = value(Array::default());
        }
        ConfigPermissionTier::Native => {
            doc.remove("sandbox_mode");
            doc.remove("approval_policy");
            doc.remove("sandbox_workspace_write");
        }
        ConfigPermissionTier::Bypass => {
            doc["sandbox_mode"] = value("danger-full-access");
            doc["approval_policy"] = value("never");
            doc.remove("sandbox_workspace_write");
        }
    }
    save_edit_doc(path, &doc)?;
    verify_codex_posture_file(path)
}

fn ensure_root_table<'a>(doc: &'a mut DocumentMut, key: &str) -> &'a mut Table {
    if !doc.contains_table(key) {
        doc.insert(key, Item::Table(Table::new()));
    }
    doc[key]
        .as_table_mut()
        .expect("just-inserted/confirmed table")
}

fn ensure_child_table<'a>(table: &'a mut Table, key: &str) -> &'a mut Table {
    if !table.contains_table(key) {
        table.insert(key, Item::Table(Table::new()));
    }
    table[key]
        .as_table_mut()
        .expect("just-inserted/confirmed child table")
}

fn string_array<const N: usize>(items: [&str; N]) -> Array {
    let mut array = Array::default();
    for item in items {
        array.push(item);
    }
    array
}

fn verify_codex_posture_file(path: &std::path::Path) -> Result<()> {
    let body = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let parsed: toml::Value =
        toml::from_str(&body).with_context(|| format!("failed to parse {}", path.display()))?;
    if body.contains("[sandbox_workspace_write]") {
        anyhow::ensure!(
            parsed
                .get("sandbox_mode")
                .and_then(|v| v.as_str())
                .is_some(),
            "Codex config root sandbox_mode was captured by a table in {}",
            path.display()
        );
        anyhow::ensure!(
            parsed
                .get("approval_policy")
                .and_then(|v| v.as_str())
                .is_some(),
            "Codex config root approval_policy was captured by a table in {}",
            path.display()
        );
    }
    Ok(())
}

fn aida_agent_output_truthy() -> bool {
    std::env::var("AIDA_AGENT_OUTPUT")
        .ok()
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "false" | "no" | "off" | "human"
            )
        })
        .unwrap_or(false)
}

/// Doctor bridge: convert permission-posture warnings into normal doctor
/// findings so `aida doctor --category permission-posture` exits non-zero.
// trace:STORY-1127 | ai:codex
pub(crate) fn scan_permission_posture_findings(
    project_root: &std::path::Path,
) -> Vec<DoctorFinding> {
    permission_posture_report(project_root)
        .findings
        .into_iter()
        .map(|f| {
            // Applying contained posture cannot make a non-claude vendor
            // containable, so this one is not a safe heal.
            // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
            let vendor_refused = f.id == "default-headless-vendor-refused-under-containment";
            DoctorFinding {
                category: "permission-posture".to_string(),
                summary: format!("{}: {} ({})", f.agent, f.summary, f.severity),
                action: if vendor_refused {
                    format!(
                        "set [contained.vendors] codex = \"native\" in the trusted default-branch config for Codex (native sandbox, not AIDA-contained), set [agents] vendor = \"claude\", or turn containment off; current source: {}",
                        f.source
                    )
                } else {
                    format!(
                        "apply contained posture with `aida config permissions set contained`; current source: {}",
                        f.source
                    )
                },
                safe_heal: !vendor_refused,
                id: f.id,
            }
        })
        .collect()
}

// trace:BUG-2752 | ai:codex
pub(crate) fn setup_init_native_policy(root: &std::path::Path, initialized: bool) -> Result<()> {
    use crate::config_commit::{self, CommitMode};
    let vendor = crate::vendors::native_setup::KEY;
    let default = crate::forge::default_branch_of(root);
    let branch = aida_core::git_ops::current_branch(root)?;
    anyhow::ensure!(
        branch == default && branch != "HEAD",
        "run `aida init --agent {vendor}` on the trusted default branch ({default})"
    );
    if crate::agent_config::load_contained_vendor(root, vendor)?.is_none() {
        if let Some(hint) = crate::vendors::native_setup::unpublished_hint(root, &default) {
            println!("  {hint}");
            return Ok(());
        }
    }
    let clean = config_commit::config_is_clean(root);
    anyhow::ensure!(
        clean == Some(true),
        "review and commit .aida/config.toml on {default}, then rerun `aida init --agent {vendor}`"
    );
    if offer_init_codex_native(root, true, true, || {
        anyhow::ensure!(
            initialized || config_commit::init_refresh_mode() == CommitMode::Auto,
            "finish committing the scaffold, then rerun `aida init --agent {vendor}` on {default}"
        );
        crate::prompt_yes_no(crate::vendors::native_setup::PROMPT, false)
    })? {
        config_commit::finish_config_change(
            root,
            clean,
            CommitMode::Auto,
            "[AI:aida] chore(init): opt into native sandbox",
        );
        if aida_core::git_ops::has_remote(root, "origin") {
            let destination = crate::cast_recording::shell_quote(&format!("refs/heads/{default}"));
            println!("  After committing, publish the policy with: git push origin {destination}:{destination}");
        }
    }
    Ok(())
}

// trace:BUG-2513 | ai:codex
pub(crate) fn offer_init_codex_native(
    project_root: &std::path::Path,
    selected: bool,
    interactive: bool,
    consent: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    if !selected || !interactive {
        return Ok(false);
    }
    let path = crate::config_path_for_project(project_root);
    let mut doc = load_edit_doc(&path)?;
    if let Some(contained) = doc.get("contained") {
        anyhow::ensure!(
            contained.is_table(),
            "[contained] must be a table; leaving config unchanged"
        );
        if let Some(vendors) = contained.get("vendors") {
            anyhow::ensure!(
                vendors.is_table() || vendors.is_inline_table(),
                "[contained.vendors] must be a table; leaving config unchanged"
            );
        }
    }
    if doc
        .get("contained")
        .and_then(|v| v.get("vendors"))
        .and_then(|v| v.get(crate::vendors::native_setup::KEY))
        .is_some()
    {
        return Ok(false);
    }
    if !consent()? {
        return Ok(false);
    }
    anyhow::ensure!(
        load_edit_doc(&path)?.to_string() == doc.to_string(),
        "project config changed during the native sandbox prompt; rerun init"
    );
    let contained = ensure_root_table(&mut doc, "contained");
    if !contained.contains_key("vendors") {
        contained.insert("vendors", Item::Table(Table::new()));
    }
    contained["vendors"]
        .as_table_like_mut()
        .expect("validated table")
        .insert(crate::vendors::native_setup::KEY, value("native"));
    save_edit_doc(&path, &doc)?;
    eprintln!("  {}", crate::vendors::native_setup::WRITTEN);
    Ok(true)
}

/// Offer the contained-posture repair at a terminal. `codex` is whether the
/// project's agent selection includes Codex; without it, Codex findings are
/// not offered and no Codex config is written.
// trace:TASK-1233 | ai:codex
// trace:STORY-2838 | ai:claude
pub(crate) fn maybe_offer_permission_posture_fix(
    project_root: &std::path::Path,
    codex: bool,
) -> Result<()> {
    let mut report = permission_posture_report(project_root);
    if !codex {
        report
            .findings
            .retain(|f| !crate::vendors::init_allowlists::is_codex(&f.agent));
    }
    if report.findings.is_empty() {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(());
    }

    eprintln!();
    eprintln!("{}", "Project setup — agent permission posture".bold());
    for finding in &report.findings {
        eprintln!(
            "  {} {}: {} ({})",
            crate::glyph(crate::glyphs::Glyph::Warning).yellow(),
            finding.agent.cyan(),
            finding.summary,
            finding.source.dimmed()
        );
    }
    let accepted = crate::prompt_yes_no(
        crate::vendors::init_allowlists::posture_fix_prompt(codex),
        true,
    )?;
    if !accepted {
        eprintln!(
            "  {} left permission posture unchanged; run {} anytime.",
            "Note:".dimmed(),
            "aida config permissions set contained".cyan()
        );
        return Ok(());
    }

    let result = apply_permission_posture_for_selection(
        project_root,
        ConfigPermissionTier::Contained,
        PermissionPostureScope::Local,
        codex,
    )?;
    eprintln!("  {} contained permission posture written.", "+".green());
    for path in result.edited_paths {
        eprintln!("    wrote {}", path.display());
    }
    Ok(())
}

// trace:STORY-1127 | ai:codex
pub(crate) fn permission_posture_report(project_root: &std::path::Path) -> PermissionPostureReport {
    let codex = codex_config_posture(project_root);
    let mut agents = Vec::new();
    for agent in ["claude", "codex", "antigravity"] {
        agents.push(permission_posture_for_agent(project_root, agent, &codex));
    }
    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    if let Some((vendor, source)) = configured_headless_vendor(project_root) {
        let row_agent = match vendor {
            crate::session::HeadlessVendor::Agy => "antigravity",
            other => other.as_str(),
        };
        if let Some(row) = agents
            .iter_mut()
            .find(|row| row.agent == row_agent && row.refused_under_containment)
        {
            row.findings.push(PermissionPostureFinding {
                severity: "high".to_string(),
                id: "default-headless-vendor-refused-under-containment".to_string(),
                agent: row_agent.to_string(),
                summary: format!(
                    "[agents] vendor = {} cannot launch with [agents] contained / [contained] enable = true; {}",
                    aida_core::toml_quote::toml_string(vendor.as_str()),
                    row.net_effect
                ),
                source,
            });
        }
    }
    let findings = agents
        .iter()
        .flat_map(|a| a.findings.iter().cloned())
        .collect();
    let confirm = crate::bypass_confirm::load(project_root);
    PermissionPostureReport {
        agents,
        findings,
        roles: Vec::new(),
        roles_error: None,
        confirm_bypass: if confirm.on { "on" } else { "off" }.to_string(),
        confirm_bypass_source: confirm.source,
    }
}

/// `show`'s report for `found`; only here, roles from the root a launch uses.
// trace:STORY-4487 | ai:claude
pub(crate) fn permission_posture_show_report(found: &std::path::Path) -> PermissionPostureReport {
    let mut report = permission_posture_report(&main_worktree_root_from(found));
    let launch_root = crate::agent_launch_project_root_from(found);
    match crate::agent_config::role_containment_rows(&launch_root) {
        Ok(roles) => report.roles = roles,
        Err(error) => report.roles_error = Some(format!("{error:#}")),
    }
    report
}

// trace:TASK-3779 | ai:codex
fn render_permission_posture_report(report: &PermissionPostureReport, verbose: bool) {
    println!("{}", "Permission Posture:".blue().bold());
    if verbose {
        println!(
            "  Confirm bypass: {} ({})",
            report.confirm_bypass, report.confirm_bypass_source
        );
    }
    println!(
        "  {:<12} {:<10} {:<12} {}",
        "agent".cyan(),
        "tier".cyan(),
        "launch".cyan(),
        "net effect".cyan()
    );
    for row in &report.agents {
        println!("{}", permission_summary_row(row));
        if !verbose {
            continue;
        }
        println!(
            "    flags={} · prompts={} · sandbox={}",
            row.flags.join(" "),
            row.prompts,
            row.sandboxed
        );
        println!("    effect: {}", row.net_effect);
        // trace:BUG-2513 | ai:codex
        println!(
            "    launch readiness (configured containment policy): {}",
            row.launch_readiness
        );
        if let Some(fix) = &row.launch_fix {
            println!("    fix: {fix}");
        }
        println!(
            "    launch: interactive flags={} prompts={} · headless flags={} prompts={}",
            truncate_middle(&row.interactive_flags.join(" "), 72).dimmed(),
            row.interactive_prompts.dimmed(),
            truncate_middle(&row.headless_flags.join(" "), 72).dimmed(),
            row.headless_prompts.dimmed()
        );
        println!(
            "    scope: tier={} · flags={} · sandbox={} · network={} · writable_roots={}",
            row.tier_source.dimmed(),
            row.flags_source.dimmed(),
            row.sandbox_source.dimmed(),
            row.network.dimmed(),
            if row.writable_roots.is_empty() {
                "(none)".dimmed().to_string()
            } else {
                row.writable_roots.join(", ").dimmed().to_string()
            }
        );
        for finding in &row.findings {
            let sev = if finding.severity == "high" {
                finding.severity.red().bold().to_string()
            } else {
                finding.severity.yellow().to_string()
            };
            println!(
                "    {} {}: {}",
                "finding".yellow().bold(),
                sev,
                finding.summary
            );
        }
    }
    // trace:STORY-4487 | ai:claude
    role_lines(report).iter().for_each(|l| println!("{l}"));
    if verbose && report.findings.is_empty() {
        println!();
        println!(
            "  {}Consistency check: no dangerous permission-posture inconsistencies detected (see launch readiness above)",
            crate::glyphs::terminal_marker(crate::glyph(crate::glyphs::Glyph::Check)).green()
        );
    }
}

// trace:STORY-4487 | ai:claude — names and errors come from agents.toml: escaped.
fn role_lines(report: &PermissionPostureReport) -> Vec<String> {
    let rows = report.roles.iter().map(|r| {
        let state = ["no override", "uncontained"][usize::from(r.uncontained)];
        let (name, effect) = (r.role.escape_debug().to_string(), role_effect(r));
        format!("    {name:<12} {state:<12} {effect}")
    });
    let mut lines: Vec<_> = rows.collect();
    let error = report.roles_error.as_deref().map(str::escape_debug);
    lines.extend(error.map(|e| format!("    error: {e}")));
    let heading = (!lines.is_empty()).then(|| format!("  {}", "Roles:".cyan()));
    heading.into_iter().chain(lines).collect()
}

// trace:STORY-4487 | ai:claude
fn role_effect(role: &crate::agent_config::RoleContainment) -> String {
    let name = role.role.escape_debug();
    let ask = format!("asks for uncontained launches with `aida agent new <vendor> --role {name}` (not with --spec, --bg, --sandbox, --permission-mode or --no-default-flags); a contained parent can still refuse it");
    match (role.uncontained, role.user, role.project) {
        (true, _, Some(false)) => {
            format!("{ask}; the user's file sets it, the project's `false` is ignored")
        }
        (true, ..) => ask,
        (false, Some(false), Some(true)) => {
            "project `true` overrides it; follows the general setting".into()
        }
        (false, _, Some(false)) => "project `contained = false` ignored: only \
             ~/.aida/agents.toml can turn containment off; follows the general setting"
            .to_string(),
        _ => "follows the general setting".to_string(),
    }
}

// trace:TASK-3779 | ai:codex
fn permission_summary_row(row: &PermissionPostureRow) -> String {
    let (readiness, effect) = if row.refused_under_containment {
        ("refused", "launch blocked by containment policy")
    } else {
        ("configured", row.net_effect.as_str())
    };
    format!(
        "  {:<12} {:<10} {:<12} {}",
        row.agent, row.tier, readiness, effect
    )
}

fn truncate_middle(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let left = keep / 2;
    let right = keep.saturating_sub(left);
    let start: String = s.chars().take(left).collect();
    let end: String = s
        .chars()
        .rev()
        .take(right)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{start}…{end}")
}

fn permission_posture_for_agent(
    project_root: &std::path::Path,
    agent: &str,
    codex: &CodexConfigPosture,
) -> PermissionPostureRow {
    let per_tool = agent_default_flags_with_source(project_root, agent);
    let bypass = agents_bool_with_source(project_root, "bypass").unwrap_or(ScopedValue {
        value: false,
        source: PolicySource::Default,
    });
    let contained = agents_contained_with_source(project_root).unwrap_or(ScopedValue {
        value: false,
        source: PolicySource::Default,
    });

    // trace:TASK-2631 | ai:codex
    let boundary = crate::session::containment_posture_in(project_root, agent, contained.value);
    let native = matches!(boundary, Ok(crate::session::ContainmentPosture::Native));
    let (tier, tier_source, flags, flags_source) = if native {
        (
            "native".to_string(),
            "trusted default-branch [contained.vendors] codex = \"native\"".to_string(),
            display_tool_contained_flags(agent),
            "trusted default-branch [contained.vendors]".to_string(),
        )
    } else if let Some(flags) = per_tool {
        // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
        let codex_flags = codex_flag_posture(if agent == "codex" { &flags.value } else { &[] });
        let codex_flag_sandbox = codex_flags.effective_sandbox();
        let tier = if flags.value.iter().any(|f| nuclear_permission_flag(f)) {
            "bypass"
        } else if let Some(mode) = codex_flag_sandbox {
            match mode {
                "danger-full-access" => "bypass",
                "workspace-write" | "read-only" => "contained",
                _ => "native",
            }
        } else if agent != "codex" && flags.value.iter().any(|f| contained_permission_flag(f)) {
            "contained"
        } else {
            "native"
        };
        (
            tier.to_string(),
            flags.source.plain_label(),
            flags.value,
            flags.source.plain_label(),
        )
    } else if contained.value {
        (
            "contained".to_string(),
            contained.source.plain_label(),
            display_tool_contained_flags(agent),
            contained.source.plain_label(),
        )
    } else if bypass.value {
        (
            "bypass".to_string(),
            bypass.source.plain_label(),
            display_tool_bypass_flags(agent),
            bypass.source.plain_label(),
        )
    } else {
        (
            "native".to_string(),
            PolicySource::Default.plain_label(),
            Vec::new(),
            PolicySource::Default.plain_label(),
        )
    };

    let (interactive_flags, headless_flags) = launch_kind_permission_flags(agent, &tier, &flags);
    let interactive_prompts = prompts_for_agent_flags(agent, &tier, &interactive_flags, codex);
    let headless_prompts = prompts_for_agent_flags(agent, &tier, &headless_flags, codex);

    let mut findings = Vec::new();
    let codex_sandbox_mode = codex
        .sandbox_mode
        .as_ref()
        .map(|v| v.value.as_str())
        .unwrap_or("native-default");
    let codex_approval = codex
        .approval_policy
        .as_ref()
        .map(|v| v.value.as_str())
        .unwrap_or("native-default");
    let codex_has_workspace_table = codex.workspace_table_source.is_some();
    let network = if agent == "codex" {
        match &codex.network_access {
            Some(v) => format!("{} ({})", v.value, v.source.plain_label()),
            None => "native-default".to_string(),
        }
    } else {
        "native/tool-specific".to_string()
    };
    let writable_roots = if agent == "codex" {
        codex
            .writable_roots
            .as_ref()
            .map(|v| v.value.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let prompts = if interactive_prompts == headless_prompts {
        interactive_prompts.clone()
    } else {
        format!("interactive {interactive_prompts}; headless {headless_prompts}")
    };
    // A codex launch flag beats `sandbox_mode` in ~/.codex/config.toml, so
    // the flag value (either spelling) decides the sandbox when present.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    let codex_flags = codex_flag_posture(if agent == "codex" { &flags } else { &[] });
    let codex_flag_sandbox = codex_flags.effective_sandbox();
    let codex_mode_sandboxed = |mode: &str| match mode {
        "danger-full-access" => "no",
        "workspace-write" | "read-only" => "yes",
        _ => "native",
    };
    let (sandboxed, sandbox_source) = if let Some(mode) = codex_flag_sandbox {
        let state = codex_mode_sandboxed(mode);
        let state = if state == "yes" && tier == "contained" && !codex_has_workspace_table {
            "intended"
        } else {
            state
        };
        (
            state.to_string(),
            format!("default_flags {mode} ({flags_source})"),
        )
    } else if tier == "bypass" {
        ("no".to_string(), tier_source.clone())
    } else if tier == "contained" {
        if agent == "codex" && !codex_has_workspace_table {
            ("intended".to_string(), tier_source.clone())
        } else {
            ("yes".to_string(), tier_source.clone())
        }
    } else if agent == "codex" {
        match &codex.sandbox_mode {
            Some(mode) => (
                codex_mode_sandboxed(&mode.value).to_string(),
                format!(
                    "sandbox_mode {} ({})",
                    mode.value,
                    mode.source.plain_label()
                ),
            ),
            None => ("native".to_string(), "native-default".to_string()),
        }
    } else {
        ("native".to_string(), "native-default".to_string())
    };
    // BUG-2144: only claude runs an AIDA-contained session; every other
    // vendor's launch is refused while containment is on, whatever its flags.
    // trace:TASK-2631 | ai:codex
    let refused_under_containment = contained.value && boundary.is_err();

    if tier == "bypass" && !codex_has_workspace_table {
        findings.push(PermissionPostureFinding {
            severity: "high".to_string(),
            id: format!("{agent}-full-access-no-sandbox"),
            agent: agent.to_string(),
            summary:
                "FULL ACCESS: bypass posture with no Codex sandbox_workspace_write table visible"
                    .to_string(),
            source: tier_source.clone(),
        });
    }
    if tier == "contained" && !codex_has_workspace_table {
        findings.push(PermissionPostureFinding {
            severity: "high".to_string(),
            id: format!("{agent}-contained-missing-codex-sandbox-table"),
            agent: agent.to_string(),
            summary:
                "contained posture is configured, but Codex lacks [sandbox_workspace_write]; network/cargo may silently break"
                    .to_string(),
            source: tier_source.clone(),
        });
    }
    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    if agent == "codex" {
        if let Some(configured) = &codex.sandbox_mode {
            let nuclear = flags.iter().any(|f| nuclear_permission_flag(f));
            let widened = codex_flag_sandbox.is_some_and(|mode| {
                match (
                    codex_sandbox_rank(mode),
                    codex_sandbox_rank(&configured.value),
                ) {
                    (Some(flag_rank), Some(config_rank)) => flag_rank > config_rank,
                    _ => false,
                }
            });
            if nuclear || widened {
                findings.push(PermissionPostureFinding {
                    severity: "high".to_string(),
                    id: "codex-sandbox-overridden-by-default-flags".to_string(),
                    agent: agent.to_string(),
                    summary: format!(
                        "Codex sandbox_mode is {} ({}), but default_flags override it with {}",
                        configured.value,
                        configured.source.plain_label(),
                        if nuclear {
                            "full access (sandbox and approvals bypassed)".to_string()
                        } else {
                            format!("--sandbox {}", codex_flag_sandbox.unwrap_or_default())
                        }
                    ),
                    source: flags_source.clone(),
                });
            }
        }
    }

    let nuclear = flags.iter().any(|f| nuclear_permission_flag(f));
    let sandboxed = if refused_under_containment {
        "refused".to_string()
    } else {
        sandboxed
    };
    let net_effect = if refused_under_containment {
        format!(
            "refused under containment: {}; flags apply only when containment is off",
            boundary
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default()
        )
    } else if native {
        crate::session::ContainmentPosture::Native
            .label()
            .to_string()
    } else if tier == "bypass" && agent == "codex" && !nuclear {
        format!("unsandboxed (--sandbox danger-full-access); prompts {prompts}")
    } else if tier == "bypass" {
        "no prompts; unsandboxed".to_string()
    } else if tier == "contained" {
        "AIDA-contained launch".to_string()
    } else if agent == "codex" {
        format!("codex sandbox={codex_sandbox_mode}; approval={codex_approval}")
    } else {
        "tool native defaults".to_string()
    };

    // trace:BUG-2513 | ai:codex
    let launch_readiness = match &boundary {
        Err(error) => format!("refused: {error}"),
        Ok(posture) => format!(
            "ready: {} (launch prerequisites still apply)",
            posture.label()
        ),
    };
    let launch_fix = boundary.as_ref().err().map(|_| {
        if agent == crate::vendors::native_setup::KEY {
            crate::vendors::native_setup::FIX.to_string()
        } else {
            crate::vendors::native_setup::OTHER_FIX.to_string()
        }
    });
    PermissionPostureRow {
        launch_readiness,
        launch_fix,
        agent: agent.to_string(),
        tier,
        tier_source,
        flags,
        interactive_flags,
        headless_flags,
        flags_source,
        prompts,
        interactive_prompts,
        headless_prompts,
        sandboxed,
        sandbox_source,
        refused_under_containment,
        network,
        writable_roots,
        net_effect,
        findings,
    }
}

fn display_tool_bypass_flags(agent: &str) -> Vec<String> {
    match agent {
        "claude" => vec!["--permission-mode".into(), "bypassPermissions".into()],
        "codex" => vec!["--dangerously-bypass-approvals-and-sandbox".into()],
        "antigravity" => vec!["--dangerously-skip-permissions".into()],
        _ => Vec::new(),
    }
}

fn display_tool_contained_flags(agent: &str) -> Vec<String> {
    match agent {
        "claude" => vec!["--settings".into(), "<contained-settings>".into()],
        "codex" => vec![
            "--sandbox".into(),
            "workspace-write".into(),
            "--ask-for-approval".into(),
            "never".into(),
        ],
        _ => Vec::new(),
    }
}

// trace:BUG-1178 | ai:codex
fn display_tool_headless_contained_flags(agent: &str) -> Vec<String> {
    match agent {
        "claude" => vec![
            "--permission-mode".into(),
            "dontAsk".into(),
            "--settings".into(),
            "<contained-settings>".into(),
        ],
        _ => display_tool_contained_flags(agent),
    }
}

// trace:BUG-1178 | ai:codex
fn launch_kind_permission_flags(
    agent: &str,
    tier: &str,
    flags: &[String],
) -> (Vec<String>, Vec<String>) {
    if tier == "contained" && agent == "claude" && flags == display_tool_contained_flags(agent) {
        (
            display_tool_contained_flags(agent),
            display_tool_headless_contained_flags(agent),
        )
    } else {
        (flags.to_vec(), flags.to_vec())
    }
}

// trace:BUG-1178 | ai:codex
fn prompts_for_agent_flags(
    agent: &str,
    tier: &str,
    flags: &[String],
    codex: &CodexConfigPosture,
) -> String {
    // A codex `--ask-for-approval` flag (either spelling) beats
    // `approval_policy`; `--sandbox danger-full-access` alone still prompts.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    let codex_flags = codex_flag_posture(flags);
    let codex_approval = codex_flags
        .approval
        .as_deref()
        .or(codex.approval_policy.as_ref().map(|v| v.value.as_str()))
        .unwrap_or("native-default");
    if agent == "codex" && !codex_flags.bypass && codex_flags.sandbox.is_some() {
        if codex_approval == "never" {
            "no".to_string()
        } else {
            "native".to_string()
        }
    } else if tier == "bypass"
        || flags
            .iter()
            .any(|f| f == "bypassPermissions" || f.contains("dontAsk"))
    {
        "no".to_string()
    } else if agent == "codex" && codex_approval == "never" {
        "no".to_string()
    } else {
        "native".to_string()
    }
}

fn nuclear_permission_flag(flag: &str) -> bool {
    matches!(
        flag,
        "bypassPermissions"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--dangerously-skip-permissions"
    )
}

fn contained_permission_flag(flag: &str) -> bool {
    matches!(flag, "dontAsk" | "--sandbox" | "--settings")
}

/// The codex posture a set of launch flags selects, read by value. The
/// tokens come from the launch path's own posture parser
/// ([`crate::agent_launch::split_posture_flags`]), so `--sandbox X` and
/// `--sandbox=X` classify the same here as they launch.
// trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
#[derive(Debug, Default)]
struct CodexFlagPosture {
    sandbox: Option<String>,
    approval: Option<String>,
    bypass: bool,
    full_auto: bool,
}

impl CodexFlagPosture {
    /// The sandbox mode the launch runs under, if the flags pick one. The
    /// bypass flag is full access; `--full-auto` is workspace-write.
    fn effective_sandbox(&self) -> Option<&str> {
        if self.bypass {
            Some("danger-full-access")
        } else if let Some(mode) = self.sandbox.as_deref() {
            Some(mode)
        } else if self.full_auto {
            Some("workspace-write")
        } else {
            None
        }
    }
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
fn codex_flag_posture(flags: &[String]) -> CodexFlagPosture {
    let (_, posture) = crate::agent_launch::split_posture_flags("codex", flags.to_vec());
    let mut out = CodexFlagPosture::default();
    let mut tokens = posture.into_iter();
    while let Some(arg) = tokens.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (arg, None),
        };
        match name.as_str() {
            // Last occurrence wins, as it does for the vendor CLI.
            "--sandbox" => out.sandbox = inline.or_else(|| tokens.next()),
            "--ask-for-approval" => out.approval = inline.or_else(|| tokens.next()),
            "--dangerously-bypass-approvals-and-sandbox" => out.bypass = true,
            "--full-auto" => out.full_auto = true,
            _ => {}
        }
    }
    out
}

/// Codex sandbox modes ordered by how much they allow.
fn codex_sandbox_rank(mode: &str) -> Option<u8> {
    match mode {
        "read-only" => Some(0),
        "workspace-write" => Some(1),
        "danger-full-access" => Some(2),
        _ => None,
    }
}

/// The configured default headless vendor and where it was set, ignoring
/// per-invocation overrides (`--vendor`, `AIDA_HEADLESS_VENDOR`). Same
/// config precedence as `session::resolve_headless_vendor`.
// trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
fn configured_headless_vendor(
    project_root: &std::path::Path,
) -> Option<(crate::session::HeadlessVendor, String)> {
    let cfg = read_project_config_value(project_root);
    if let Some(v) = config_lookup(cfg.as_ref(), "orchestrator", "headless_vendor")
        .and_then(|v| v.as_str())
        .and_then(crate::session::HeadlessVendor::parse)
    {
        return Some((
            v,
            ".aida/config.toml [orchestrator] headless_vendor".to_string(),
        ));
    }
    aida_core::agents_config::resolve_default_vendor(project_root)
        .as_deref()
        .and_then(crate::session::HeadlessVendor::parse)
        .map(|v| (v, "[agents] vendor".to_string()))
}

fn agent_default_flags_with_source(
    project_root: &std::path::Path,
    agent: &str,
) -> Option<ScopedValue<Vec<String>>> {
    let global = aida_home_dir().map(|h| h.join(".aida/agents.toml"));
    let project = project_root.join(".aida/agents.toml");
    let global_flags = global
        .as_deref()
        .and_then(|p| agent_default_flags_from_file(p, agent));
    let project_flags = agent_default_flags_from_file(&project, agent);
    match (project_flags, global_flags) {
        (Some(value), _) => Some(ScopedValue {
            value,
            source: PolicySource::ProjectAgents,
        }),
        (None, Some(value)) => Some(ScopedValue {
            value,
            source: PolicySource::GlobalAgents,
        }),
        (None, None) => None,
    }
}

fn agent_default_flags_from_file(path: &std::path::Path, agent: &str) -> Option<Vec<String>> {
    let value = parse_agents_toml(path).ok().flatten()?;
    let flags = value
        .get("agents")?
        .get(agent)?
        .get("default_flags")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect::<Vec<_>>();
    Some(flags)
}

fn agents_bool_with_source(project_root: &std::path::Path, key: &str) -> Option<ScopedValue<bool>> {
    let global = aida_home_dir().map(|h| h.join(".aida/agents.toml"));
    let project = project_root.join(".aida/agents.toml");
    let global_value = global
        .as_deref()
        .and_then(|p| read_agents_bool_from_file(p, key).ok().flatten());
    let project_value = read_agents_bool_from_file(&project, key).ok().flatten();
    match (project_value, global_value) {
        (Some(value), _) => Some(ScopedValue {
            value,
            source: PolicySource::ProjectAgents,
        }),
        (None, Some(value)) => Some(ScopedValue {
            value,
            source: PolicySource::GlobalAgents,
        }),
        (None, None) => None,
    }
}

fn agents_contained_with_source(project_root: &std::path::Path) -> Option<ScopedValue<bool>> {
    let legacy = agents_bool_with_source(project_root, "contained");
    let cfg = read_project_config_value(project_root);
    let unified = config_lookup(cfg.as_ref(), "contained", "enable").and_then(|v| v.as_bool());
    unified
        .map(|value| ScopedValue {
            value,
            source: PolicySource::ProjectConfig,
        })
        .or(legacy)
}

fn policy_source_from_plain(label: &str) -> PolicySource {
    match label {
        ".aida/config.toml" => PolicySource::ProjectConfig,
        ".aida/agents.toml" => PolicySource::ProjectAgents,
        "~/.aida/agents.toml" => PolicySource::GlobalAgents,
        "~/.aida/config.toml" => PolicySource::GlobalConfig,
        ".codex/config.toml" => PolicySource::ProjectCodexConfig,
        "~/.codex/config.toml" => PolicySource::GlobalCodexConfig,
        ".mcp.json" => PolicySource::ProjectMcpJson,
        _ => PolicySource::Default,
    }
}

fn codex_config_posture(project_root: &std::path::Path) -> CodexConfigPosture {
    let global = aida_home_dir().map(|h| h.join(".codex/config.toml"));
    let project = project_root.join(".codex/config.toml");
    let global_cfg = global.as_deref().and_then(read_toml_file);
    let project_cfg = read_toml_file(&project);
    let get_string = |key: &str| {
        scoped_root_string(project_cfg.as_ref(), PolicySource::ProjectCodexConfig, key).or_else(
            || scoped_root_string(global_cfg.as_ref(), PolicySource::GlobalCodexConfig, key),
        )
    };
    let get_workspace_bool = |key: &str| {
        scoped_table_bool(
            project_cfg.as_ref(),
            PolicySource::ProjectCodexConfig,
            "sandbox_workspace_write",
            key,
        )
        .or_else(|| {
            scoped_table_bool(
                global_cfg.as_ref(),
                PolicySource::GlobalCodexConfig,
                "sandbox_workspace_write",
                key,
            )
        })
    };
    let get_workspace_array = |key: &str| {
        scoped_table_string_array(
            project_cfg.as_ref(),
            PolicySource::ProjectCodexConfig,
            "sandbox_workspace_write",
            key,
        )
        .or_else(|| {
            scoped_table_string_array(
                global_cfg.as_ref(),
                PolicySource::GlobalCodexConfig,
                "sandbox_workspace_write",
                key,
            )
        })
    };
    CodexConfigPosture {
        sandbox_mode: get_string("sandbox_mode"),
        approval_policy: get_string("approval_policy"),
        workspace_table_source: if project_cfg
            .as_ref()
            .and_then(|v| v.get("sandbox_workspace_write"))
            .and_then(|v| v.as_table())
            .is_some()
        {
            Some(PolicySource::ProjectCodexConfig)
        } else if global_cfg
            .as_ref()
            .and_then(|v| v.get("sandbox_workspace_write"))
            .and_then(|v| v.as_table())
            .is_some()
        {
            Some(PolicySource::GlobalCodexConfig)
        } else {
            None
        },
        network_access: get_workspace_bool("network_access"),
        writable_roots: get_workspace_array("writable_roots"),
    }
}

fn read_toml_file(path: &std::path::Path) -> Option<toml::Value> {
    let body = std::fs::read_to_string(path).ok()?;
    toml::from_str(&body).ok()
}

fn scoped_root_string(
    cfg: Option<&toml::Value>,
    source: PolicySource,
    key: &str,
) -> Option<ScopedValue<String>> {
    let value = cfg?.get(key)?.as_str()?.trim().to_string();
    (!value.is_empty()).then_some(ScopedValue { value, source })
}

fn scoped_table_bool(
    cfg: Option<&toml::Value>,
    source: PolicySource,
    table: &str,
    key: &str,
) -> Option<ScopedValue<bool>> {
    Some(ScopedValue {
        value: cfg?.get(table)?.get(key)?.as_bool()?,
        source,
    })
}

fn scoped_table_string_array(
    cfg: Option<&toml::Value>,
    source: PolicySource,
    table: &str,
    key: &str,
) -> Option<ScopedValue<Vec<String>>> {
    Some(ScopedValue {
        value: cfg?
            .get(table)?
            .get(key)?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        source,
    })
}

/// The central config-policy registry (BUG-533 slice 2 / TASK-793). Returns one
/// [`PolicySection`] per known config section, each carrying its resolved knob
/// rows. This is the **single source of truth** consumed by `aida config show`
/// ([`render_effective_policy`]); adding a knob is a one-spot edit here and it
/// appears in `config show` automatically — no separate renderer edit, which is
/// exactly the drift that produced BUG-533.
///
/// Each section's resolution reuses the existing reader helpers
/// (`load_agents_contained`, `IntakeConfig::load`, `seats::*`,
/// `glyphs::active_*`, `workflow_hints::enabled`, …) so the rendered values
/// match what the rest of the binary actually reads — the registry is a view
/// over the real readers, not a parallel re-derivation.
// trace:TASK-793 trace:BUG-533 | ai:claude
fn policy_registry(project_root: &std::path::Path) -> Vec<PolicySection> {
    let cfg = read_project_config_value(project_root);
    let mut sections: Vec<PolicySection> = Vec::new();

    // --- Agent permission posture (security-relevant — lead with it). ---
    // Resolution: global ~/.aida/agents.toml base, project .aida/agents.toml
    // override; default false (faithful native posture). trace:STORY-495
    sections.push({
        let mut rows = Vec::new();
        let global_path = aida_home_dir().map(|h| h.join(".aida/agents.toml"));
        let project_agents = project_root.join(".aida/agents.toml");
        let global_bypass = global_path
            .as_deref()
            .and_then(|p| read_agents_bypass_from_file(p).ok().flatten());
        let project_bypass = read_agents_bypass_from_file(&project_agents).ok().flatten();
        let (effective, source) = match (project_bypass, global_bypass) {
            (Some(v), _) => (v, PolicySource::ProjectAgents),
            (None, Some(v)) => (v, PolicySource::GlobalAgents),
            (None, None) => (false, PolicySource::Default),
        };
        let rendered = if effective {
            format!("{} (agents skip permission prompts)", "bypass".red().bold())
        } else {
            format!("{} (Claude prompts; faithful launcher)", "native".green())
        };
        rows.push(PolicyRow {
            key: "bypass",
            value: rendered,
            source,
        });
        let selection_with_source =
            crate::init_cmd::read_enabled_agent_selection_with_source(project_root);
        let selection = selection_with_source
            .as_ref()
            .map(|s| s.selection)
            .unwrap_or(crate::init_cmd::AgentSelection {
                claude: true,
                codex: true,
                antigravity: true,
            });
        let enabled_source = selection_with_source
            .as_ref()
            .map(|s| {
                if s.path == project_root.join(".aida/agents.toml") {
                    PolicySource::ProjectAgents
                } else if s.path == project_root.join(".aida/config.toml") {
                    PolicySource::ProjectConfig
                } else {
                    PolicySource::GlobalAgents
                }
            })
            .unwrap_or(PolicySource::Default);
        for (key, enabled) in [
            ("claude", selection.claude),
            ("codex", selection.codex),
            ("antigravity", selection.antigravity),
        ] {
            rows.push(PolicyRow {
                key,
                value: if enabled {
                    "enabled".to_string()
                } else {
                    "disabled".to_string()
                },
                source: enabled_source,
            });
        }
        PolicySection {
            section: "agents",
            header: "[agents] — enabled project profiles + permission posture".to_string(),
            rows,
        }
    });

    // --- Contained posture (sandbox enable + egress allowlist). After TASK-798
    // unified the posture under `[contained]` (`enable` alias of legacy
    // `[agents] contained`, plus `allowed_hosts`), surface both rows here so
    // `aida config show` reflects the resolved sandbox/egress stance. Reuses the
    // existing resolution helpers rather than re-deriving. trace:TASK-802 | ai:claude
    sections.push({
        let mut rows = Vec::new();
        // trace:BUG-2486 | ai:codex — display the configured value, even if invalid.
        let floor = config_lookup(
            cfg.as_ref(),
            "contained",
            crate::vendors::codex_auth_hints::MIN_GRANT_KEY,
        );
        rows.push(PolicyRow {
            key: crate::vendors::codex_auth_hints::MIN_GRANT_KEY,
            value: floor.map(|v| v.to_string()).unwrap_or_else(|| {
                crate::launch::contained::codex_auth::DEFAULT_MIN_GRANT_SECS.to_string()
            }),
            source: if floor.is_some() {
                PolicySource::ProjectConfig
            } else {
                PolicySource::Default
            },
        });

        // `enable`: resolve the source by precedence (last-wins, mirroring
        // load_agents_contained): unified `[contained] enable` overrides legacy
        // `[agents] contained` (project, then global); else default false.
        let unified = config_lookup(cfg.as_ref(), "contained", "enable").and_then(|v| v.as_bool());
        let project_agents = project_root.join(".aida/agents.toml");
        let project_legacy = read_agents_bool_from_file(&project_agents, "contained")
            .ok()
            .flatten();
        let global_legacy = aida_home_dir()
            .and_then(|h| {
                read_agents_bool_from_file(&h.join(".aida/agents.toml"), "contained").ok()
            })
            .flatten();
        let effective = load_agents_contained(project_root).unwrap_or(false);
        let source = if unified.is_some() || project_legacy.is_some() {
            PolicySource::ProjectConfig
        } else if global_legacy.is_some() {
            PolicySource::GlobalAgents
        } else {
            PolicySource::Default
        };
        let rendered = if effective {
            format!("{} (agents run sandboxed)", "enabled".green())
        } else {
            format!("{} (agents run unsandboxed)", "disabled".dimmed())
        };
        rows.push(PolicyRow {
            key: "enable",
            value: rendered,
            source,
        });

        // `allowed_hosts`: the egress allowlist; empty = no egress restriction.
        let hosts = crate::session::contained_allowed_hosts(project_root);
        let (value, source) = if hosts.is_empty() {
            (
                "(none — no egress restriction)".dimmed().to_string(),
                PolicySource::Default,
            )
        } else {
            (hosts.join(", "), PolicySource::ProjectConfig)
        };
        rows.push(PolicyRow {
            key: "allowed_hosts",
            value,
            source,
        });

        // TASK-866 (SPIKE-68): surface the three bwrap-specific knobs that were
        // previously invisible here — operators conflate `enable` (Claude Code's
        // native --settings sandbox) with `os_wrap` (the bwrap OS boundary). Each
        // reuses the existing session.rs resolver rather than re-deriving.

        // `os_wrap`: the bwrap OS-sandbox master switch. Distinct from `enable`;
        // default OFF (the OS boundary is strictly opt-in). trace:TASK-866 | ai:claude
        let os_wrap = crate::session::os_wrap_enabled(project_root);
        let (value, source) = if os_wrap {
            (
                format!("{} (the bwrap OS sandbox)", "true".green()),
                PolicySource::ProjectConfig,
            )
        } else {
            (
                "false (default; the bwrap OS sandbox — off unless set)"
                    .dimmed()
                    .to_string(),
                PolicySource::Default,
            )
        };
        rows.push(PolicyRow {
            key: "os_wrap",
            value,
            source,
        });

        // `read_allowlist`: strict read-confinement paths under os_wrap. Empty =
        // no read confinement (binds the host root ro). trace:TASK-866 | ai:claude
        let read_allowlist = crate::session::contained_read_allowlist(project_root);
        let (value, source) = if read_allowlist.is_empty() {
            (
                "(none — no read confinement)".dimmed().to_string(),
                PolicySource::Default,
            )
        } else {
            (read_allowlist.join(", "), PolicySource::ProjectConfig)
        };
        rows.push(PolicyRow {
            key: "read_allowlist",
            value,
            source,
        });

        // `managed_domains_only`: hard egress deny (managed set + allowed_hosts),
        // no approval prompt. Default OFF. trace:TASK-866 | ai:claude
        let managed_only = crate::session::contained_managed_domains_only(project_root);
        let (value, source) = if managed_only {
            (
                format!(
                    "{} (hard egress deny — managed set + allowed_hosts)",
                    "true".green()
                ),
                PolicySource::ProjectConfig,
            )
        } else {
            (
                "false (default; egress not hard-denied)"
                    .dimmed()
                    .to_string(),
                PolicySource::Default,
            )
        };
        rows.push(PolicyRow {
            key: "managed_domains_only",
            value,
            source,
        });

        PolicySection {
            section: "contained",
            header: "[contained] — sandbox + egress posture".to_string(),
            rows,
        }
    });

    // --- Computed permission posture (STORY-1127). Compact rows for `aida
    // config show` / `aida config menu`; the menu can cycle the tier through
    // the same writer as `aida config permissions set` (STORY-1131). The
    // detailed table and JSON live at `aida config permissions show`.
    // trace:STORY-1127 trace:STORY-1131 | ai:codex
    sections.push({
        let report = permission_posture_report(project_root);
        let rows = report
            .agents
            .into_iter()
            .map(|row| PolicyRow {
                key: match row.agent.as_str() {
                    "claude" => "claude",
                    "codex" => "codex",
                    "antigravity" => "antigravity",
                    _ => "unknown",
                },
                value: format!("{} ({})", row.tier, row.net_effect),
                source: policy_source_from_plain(&row.tier_source),
            })
            .collect();
        PolicySection {
            section: "permissions",
            header: "[permissions] — computed per-agent launch posture (detail command available)"
                .to_string(),
            rows,
        }
    });

    // --- Local AIDA MCP registration (ADR-30 / STORY-1131). This is a derived
    // row over `.mcp.json` presence, not a persistent config knob.
    // trace:STORY-1131 | ai:codex
    sections.push({
        let registered = local_aida_mcp_registered(project_root);
        let (value, source) = if registered {
            (
                "yes (local .mcp.json)".to_string(),
                PolicySource::ProjectMcpJson,
            )
        } else {
            ("no".to_string(), PolicySource::Default)
        };
        PolicySection {
            section: "mcp",
            header: "[mcp] — project-local MCP registration".to_string(),
            rows: vec![PolicyRow {
                key: "aida_registered",
                value,
                source,
            }],
        }
    });

    // --- Mailbox act-on-mail policy. trace:TASK-782 ---
    sections.push({
        let raw = config_lookup(cfg.as_ref(), "mailbox", "act_on_mail")
            .and_then(|v| v.as_str())
            .and_then(aida_core::mailbox::ActOnMail::parse);
        let (value, source) = match raw {
            Some(aida_core::mailbox::ActOnMail::SurfaceAndRecommend) => (
                "surface-and-recommend".to_string(),
                PolicySource::ProjectConfig,
            ),
            Some(aida_core::mailbox::ActOnMail::EscalatePerCascade) => (
                "escalate-per-cascade".to_string(),
                PolicySource::ProjectConfig,
            ),
            None => ("surface-and-recommend".to_string(), PolicySource::Default),
        };
        // STORY-643 / BUG-3039: the report asks the one decision the copying
        // places use. trace:STORY-643 trace:BUG-3039 | ai:claude
        use crate::store_push_pull::{mailbox_autosync_opt_out, AUTOSYNC_OFF_BY_ENV};
        let set_here = config_lookup(cfg.as_ref(), "mailbox", "autosync").is_some();
        let (autosync_value, autosync_source) = match mailbox_autosync_opt_out(project_root) {
            Some(AUTOSYNC_OFF_BY_ENV) => ("false", PolicySource::Env("AIDA_MAILBOX_AUTOSYNC")),
            Some(_) => ("false", PolicySource::ProjectConfig),
            None if set_here => ("true", PolicySource::ProjectConfig),
            None => ("true", PolicySource::Default),
        };
        PolicySection {
            section: "mailbox",
            header: "[mailbox]".to_string(),
            rows: vec![
                PolicyRow {
                    key: "act_on_mail",
                    value,
                    source,
                },
                PolicyRow {
                    key: "autosync",
                    value: autosync_value.to_string(),
                    source: autosync_source,
                },
            ],
        }
    });

    // --- Burndown launcher visibility. trace:TASK-1159 ---
    sections.push({
        let project = config_lookup(cfg.as_ref(), "burndown", "verbose").and_then(|v| v.as_bool());
        let global_path = aida_home_dir().map(|h| h.join(".aida/config.toml"));
        let global_cfg = global_path
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|body| {
                toml::from_str::<toml::Value>(&body).ok().and_then(|v| {
                    config_lookup(Some(&v), "burndown", "verbose").and_then(|b| b.as_bool())
                })
            });
        let (effective, source) = match (project, global_cfg) {
            (Some(v), _) => (v, PolicySource::ProjectConfig),
            (None, Some(v)) => (v, PolicySource::GlobalConfig),
            (None, None) => (false, PolicySource::Default),
        };
        // TASK-1172: ready-set ordering, resolved on the same project → global →
        // default ladder. Only the two recognized values are surfaced; anything
        // else reads as the default rather than echoing a typo back as policy.
        let order_of = |v: Option<&toml::Value>| -> Option<String> {
            v.and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| s == "priority" || s == "queue")
        };
        let order_project = order_of(config_lookup(cfg.as_ref(), "burndown", "order"));
        let order_global = aida_home_dir()
            .map(|h| h.join(".aida/config.toml"))
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|body| toml::from_str::<toml::Value>(&body).ok())
            .and_then(|v| order_of(config_lookup(Some(&v), "burndown", "order")));
        let (order_value, order_source) = match (order_project, order_global) {
            (Some(v), _) => (v, PolicySource::ProjectConfig),
            (None, Some(v)) => (v, PolicySource::GlobalConfig),
            (None, None) => ("priority".to_string(), PolicySource::Default),
        };
        PolicySection {
            section: "burndown",
            header: "[burndown]".to_string(),
            rows: vec![
                PolicyRow {
                    key: "verbose",
                    value: effective.to_string(),
                    source,
                },
                PolicyRow {
                    key: "order",
                    value: order_value,
                    source: order_source,
                },
            ],
        }
    });

    // --- Advisor calibration mode. trace:STORY-347 ---
    sections.push({
        let raw =
            config_lookup(cfg.as_ref(), "advisor", "calibration_mode").and_then(|v| v.as_str());
        let (value, source) = match raw {
            Some(s)
                if matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "on" | "true" | "1" | "yes"
                ) =>
            {
                ("on".to_string(), PolicySource::ProjectConfig)
            }
            Some(_) => ("off".to_string(), PolicySource::ProjectConfig),
            None => ("off".to_string(), PolicySource::Default),
        };
        PolicySection {
            section: "advisor",
            header: "[advisor]".to_string(),
            rows: vec![PolicyRow {
                key: "calibration_mode",
                value,
                source,
            }],
        }
    });

    // --- Mass-change review mode. trace:STORY-1415 | ai:claude ---
    sections.push({
        let now = chrono::Utc::now();
        let rec = crate::mass_change::read_record(project_root);
        let st = crate::mass_change::state_at(&rec, now);
        let configured = config_lookup(cfg.as_ref(), "review", "mass_change_mode").is_some();
        let value = match st {
            crate::mass_change::MassChangeState::Off => "off".to_string(),
            crate::mass_change::MassChangeState::Unclocked => {
                "on (never clocked: inactive)".to_string()
            }
            crate::mass_change::MassChangeState::Expired { .. } => "expired (inactive)".to_string(),
            crate::mass_change::MassChangeState::Active { expires_at, .. } => {
                format!("on until {}", expires_at.format("%Y-%m-%d %H:%M UTC"))
            }
        };
        // Spec-authored acceptance commands: the effective policy comes from
        // the same loader graded review uses, so what `config show` says is
        // exactly what the next review will honour. trace:STORY-1476 | ai:claude
        let (run_value, allow_value, exec_source) =
            match crate::acceptance_command_policy_global_quiet() {
                Ok(policy) => (
                    "true".to_string(),
                    format!("[{}]", policy.allow.join(", ")),
                    PolicySource::GlobalConfig,
                ),
                Err(reason) => {
                    // Match the resolver used by acceptance_command_policy_global_quiet;
                    // otherwise AIDA_HOME could make the displayed source disagree
                    // with the policy that graded review actually reads.
                    // trace:TASK-1545 | ai:codex
                    let declared = crate::home_dir()
                        .map(|h| h.join(".aida/config.toml"))
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .and_then(|body| toml::from_str::<toml::Value>(&body).ok())
                        .is_some_and(|v| {
                            config_lookup(Some(&v), "review", "run_acceptance_commands").is_some()
                                || config_lookup(Some(&v), "review", "acceptance_command_allow")
                                    .is_some()
                        });
                    (
                        if declared {
                            format!("false ({reason})")
                        } else {
                            "false".to_string()
                        },
                        "(none)".to_string(),
                        if declared {
                            PolicySource::GlobalConfig
                        } else {
                            PolicySource::Default
                        },
                    )
                }
            };
        PolicySection {
            section: "review",
            header: "[review]".to_string(),
            rows: vec![
                PolicyRow {
                    key: "mass_change_mode",
                    value,
                    source: if configured {
                        PolicySource::ProjectConfig
                    } else {
                        PolicySource::Default
                    },
                },
                PolicyRow {
                    key: "run_acceptance_commands",
                    value: run_value,
                    source: exec_source,
                },
                PolicyRow {
                    key: "acceptance_command_allow",
                    value: allow_value,
                    source: exec_source,
                },
                solo_human_policy_row(project_root),
                // trace:STORY-2913 | ai:claude — the effective list, from the
                // same loader the review writer uses.
                {
                    use crate::gate::kernel_deps::review_blocking::Source;
                    let effective =
                        crate::gate::kernel_deps::review_blocking::effective(project_root);
                    PolicyRow {
                        key: "blocking_tiers",
                        value: crate::review_blocking::describe(&effective),
                        source: match effective.source {
                            Source::DefaultBranch => PolicySource::DefaultBranchConfig,
                            _ => PolicySource::Default,
                        },
                    }
                },
                // trace:STORY-2821 | ai:claude
                {
                    let configured = config_lookup(cfg.as_ref(), "review", "stale_base");
                    PolicyRow {
                        key: "stale_base",
                        value: match crate::review_helpers::read_stale_base_policy(project_root) {
                            Ok(policy) => policy.as_str().to_string(),
                            Err(error) => format!("invalid ({error:#})"),
                        },
                        source: if configured.is_some() {
                            PolicySource::ProjectConfig
                        } else {
                            PolicySource::Default
                        },
                    }
                },
            ],
        }
    });

    // --- Untraced-acceptance-criteria gate at `aida queue done`. trace:TASK-1290 (no env) ---
    sections.push({
        let configured =
            config_lookup(cfg.as_ref(), "protocol", "enforce").and_then(|v| v.as_str());
        let (value, source) = match configured {
            Some(s) if s.eq_ignore_ascii_case("refuse") => {
                ("refuse".to_string(), PolicySource::ProjectConfig)
            }
            Some(_) => (
                "warn (unrecognized value, default)".to_string(),
                PolicySource::Default,
            ),
            None => ("warn (default)".to_string(), PolicySource::Default),
        };
        PolicySection {
            section: "protocol",
            header: "[protocol]".to_string(),
            rows: vec![PolicyRow {
                key: "enforce",
                value,
                source,
            }],
        }
    });

    // --- Archive auto-sweep. trace:STORY-441 (env: AIDA_AUTO_ARCHIVE) ---
    sections.push({
        let env_off = std::env::var("AIDA_AUTO_ARCHIVE")
            .map(|v| v.trim() == "0")
            .unwrap_or(false);
        let configured =
            config_lookup(cfg.as_ref(), "archive", "auto_after_days").and_then(|v| v.as_integer());
        let (value, source) = if env_off {
            (
                "disabled".to_string(),
                PolicySource::Env("AIDA_AUTO_ARCHIVE"),
            )
        } else {
            match configured {
                Some(days) => {
                    let clamped = days.max(7);
                    (format!("after {clamped} days"), PolicySource::ProjectConfig)
                }
                None => ("disabled (unset)".to_string(), PolicySource::Default),
            }
        };
        PolicySection {
            section: "archive",
            header: "[archive]".to_string(),
            rows: vec![PolicyRow {
                key: "auto_after_days",
                value,
                source,
            }],
        }
    });

    // --- List view-tier hints. trace:BUG-783 (no env) ---
    sections.push({
        let configured =
            config_lookup(cfg.as_ref(), "list", "show_hidden_hints").and_then(|v| v.as_bool());
        let (value, source) = match configured {
            Some(true) => ("shown".to_string(), PolicySource::ProjectConfig),
            Some(false) => ("suppressed".to_string(), PolicySource::ProjectConfig),
            None => ("suppressed (default)".to_string(), PolicySource::Default),
        };
        // STORY-1644: the default sort and the agent row cap.
        // trace:STORY-1644 | ai:claude
        let sort_cfg = config_lookup(cfg.as_ref(), "list", "default_sort")
            .and_then(|v| v.as_str().map(str::to_string));
        let (sort_value, sort_source) = match sort_cfg {
            Some(v) => (v, PolicySource::ProjectConfig),
            None => (
                format!("{} (default)", crate::LIST_DEFAULT_SORT),
                PolicySource::Default,
            ),
        };
        let env_limit = std::env::var(crate::AGENT_LIST_LIMIT_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok());
        let cfg_limit =
            config_lookup(cfg.as_ref(), "list", "agent_limit").and_then(|v| v.as_integer());
        let render_cap = |n: usize| {
            if n == 0 {
                "unbounded".to_string()
            } else {
                format!("{n} rows")
            }
        };
        let (limit_value, limit_source) = match (env_limit, cfg_limit) {
            (Some(n), _) => (
                render_cap(n),
                PolicySource::Env(crate::AGENT_LIST_LIMIT_ENV),
            ),
            (None, Some(n)) if n >= 0 => (render_cap(n as usize), PolicySource::ProjectConfig),
            _ => (
                format!("{} (default)", render_cap(crate::AGENT_LIST_DEFAULT_LIMIT)),
                PolicySource::Default,
            ),
        };
        PolicySection {
            section: "list",
            header: "[list]".to_string(),
            rows: vec![
                PolicyRow {
                    key: "show_hidden_hints",
                    value,
                    source,
                },
                PolicyRow {
                    key: "default_sort",
                    value: sort_value,
                    source: sort_source,
                },
                PolicyRow {
                    key: "agent_limit",
                    value: limit_value,
                    source: limit_source,
                },
            ],
        }
    });

    // --- History default row count. trace:STORY-1644 (env: AIDA_HISTORY_LIMIT) ---
    sections.push({
        let env_limit = std::env::var("AIDA_HISTORY_LIMIT")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0);
        let cfg_limit = config_lookup(cfg.as_ref(), "history", "limit")
            .and_then(|v| v.as_integer())
            .filter(|n| *n > 0);
        let (value, source) = match (env_limit, cfg_limit) {
            (Some(n), _) => (format!("{n} rows"), PolicySource::Env("AIDA_HISTORY_LIMIT")),
            (None, Some(n)) => (format!("{n} rows"), PolicySource::ProjectConfig),
            _ => (
                format!(
                    "{} rows (default)",
                    crate::history_timeline::HISTORY_DEFAULT_LIMIT
                ),
                PolicySource::Default,
            ),
        };
        PolicySection {
            section: "history",
            header: "[history]".to_string(),
            rows: vec![PolicyRow {
                key: "limit",
                value,
                source,
            }],
        }
    });

    // --- `aida land run` limits. trace:BUG-2571 | ai:claude ---
    sections.push({
        let (limits, _) = crate::land::run::Limits::from_config(cfg.as_ref());
        let row = |knob: &crate::land::run::LimitKnob, value: i64, unit: &str| {
            let raw = config_lookup(cfg.as_ref(), "land", knob.key);
            let used = raw.and_then(|raw| raw.as_integer()) == Some(value);
            PolicyRow {
                key: knob.key,
                value: match (raw.is_some(), used) {
                    (true, true) => format!("{value}{unit}"),
                    (true, false) => {
                        format!("{value}{unit} (default; the value set is out of range)")
                    }
                    (false, _) => format!("{value}{unit} (default)"),
                },
                source: if used {
                    PolicySource::ProjectConfig
                } else {
                    PolicySource::Default
                },
            }
        };
        PolicySection {
            section: "land",
            header: "[land]".to_string(),
            rows: vec![
                row(
                    &crate::land::run::MAX_REVIEWS,
                    limits.max_reviews as i64,
                    "",
                ),
                row(&crate::land::run::MAX_LANES, limits.max_lanes as i64, ""),
                row(
                    &crate::land::run::REVIEW_TIMEOUT_SECS,
                    limits.review_timeout_secs,
                    " s",
                ),
                // trace:TASK-3796 | ai:claude
                {
                    use crate::land::housekeeping::{Unattended, AUTO_RELEASE_KEY};
                    let raw = config_lookup(cfg.as_ref(), "land", AUTO_RELEASE_KEY);
                    let on = Unattended::from_config(cfg.as_ref()) == Unattended::ReleaseAndReset;
                    let (value, source) = match (raw.and_then(|raw| raw.as_bool()), on) {
                        (Some(_), true) => ("on".to_string(), PolicySource::ProjectConfig),
                        (Some(_), false) => ("off".to_string(), PolicySource::ProjectConfig),
                        (None, _) if raw.is_some() => (
                            "off (default; the value set is not true or false)".to_string(),
                            PolicySource::Default,
                        ),
                        (None, _) => ("off (default)".to_string(), PolicySource::Default),
                    };
                    PolicyRow {
                        key: AUTO_RELEASE_KEY,
                        value,
                        source,
                    }
                },
                // trace:STORY-2768 | ai:claude
                row(
                    &crate::land::run::WIP_MAX,
                    crate::land::run::wip_max_from(cfg.as_ref()),
                    "",
                ),
            ],
        }
    });

    // --- `[landing]`: the effective policy, from the default branch.
    // trace:STORY-2897 | ai:claude ---
    sections.push({
        let policy = crate::landing_policy::load_reporting(project_root);
        let row = |key: &'static str, value: String| {
            use crate::landing_policy::Origin;
            let origin = policy.origin(key);
            PolicyRow {
                key,
                value: match origin {
                    Origin::Explicit => value,
                    Origin::Default => format!("{value} (default)"),
                    Origin::Invalid => format!("{value} (default; the value set is not valid)"),
                },
                source: match origin {
                    Origin::Explicit => PolicySource::ProjectConfig,
                    _ => PolicySource::Default,
                },
            }
        };
        // Only the user setting is shown; the internal landing controls are
        // not (TASK-3818). trace:TASK-3818 | ai:claude
        PolicySection {
            section: "landing",
            header: "[landing]".to_string(),
            rows: vec![
                row("mode", policy.mode.as_str().to_string()),
                row(
                    "watch_host",
                    policy.watch_host.as_deref().unwrap_or("every clone").into(),
                ),
                // trace:STORY-2897 | ai:claude
                row(
                    "red_main.fix_window",
                    crate::landing_policy::duration_text(policy.red_main_fix_window),
                ),
                // trace:TASK-3912 | ai:claude
                row("max_prs_per_train", policy.auto_train_max().to_string()),
                row("train_ci", policy.train_ci.as_str().to_string()),
                // trace:STORY-3181 | ai:claude
                row(
                    crate::landing_policy::AUTO_TRAIN_SUPERVISED_KEY,
                    policy.auto_train_supervised_under_mandate.to_string(),
                ),
            ],
        }
    });

    // trace:STORY-3038 | ai:codex
    sections.push({
        let policy = crate::gate::unset_mode::UnsetModePolicy::load(project_root);
        PolicySection {
            section: "gate.unset_mode",
            header: "[gate.unset_mode]".to_string(),
            rows: vec![PolicyRow {
                key: "default",
                value: policy.default.as_str().into(),
                source: if policy.configured_default {
                    PolicySource::DefaultBranchConfig
                } else {
                    PolicySource::Default
                },
            }],
        }
    });

    // --- Telemetry. trace:STORY-122 (env: AIDA_TELEMETRY) ---
    sections.push({
        let env_off = std::env::var("AIDA_TELEMETRY")
            .map(|v| matches!(v.trim(), "0" | "false" | "no" | "off"))
            .unwrap_or(false);
        let configured =
            config_lookup(cfg.as_ref(), "telemetry", "enabled").and_then(|v| v.as_bool());
        let (value, source) = if env_off {
            ("disabled".to_string(), PolicySource::Env("AIDA_TELEMETRY"))
        } else {
            match configured {
                Some(true) => ("enabled".to_string(), PolicySource::ProjectConfig),
                Some(false) => ("disabled".to_string(), PolicySource::ProjectConfig),
                None => ("enabled".to_string(), PolicySource::Default),
            }
        };
        PolicySection {
            section: "telemetry",
            header: "[telemetry]".to_string(),
            rows: vec![PolicyRow {
                key: "enabled",
                value,
                source,
            }],
        }
    });

    // --- Field study (SPIKE-67): observe-only rule-adherence study. This is the
    // formerly-DRIFTED knob STORY-671 closes — it was declared nowhere and never
    // appeared in `config show`. Resolution reuses `field_study::is_enabled` (the
    // real reader) for the effective value; the source mirrors telemetry's env >
    // config > default precedence, with the AIDA_TELEMETRY=0 kill-switch noted.
    // trace:STORY-671 trace:SPIKE-67 (env: AIDA_FIELD_STUDY) | ai:claude ---
    sections.push({
        let env_on = std::env::var("AIDA_FIELD_STUDY")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);
        let configured = crate::field_study::parse_field_study_enabled(
            &std::fs::read_to_string(config_path_for_project(project_root)).unwrap_or_default(),
        );
        let effective = crate::field_study::is_enabled(Some(project_root));
        // The global telemetry kill-switch forces the study off regardless of
        // the field's own opt-in — surface that so the value reads honestly.
        let telemetry_off = !crate::usage::is_enabled(Some(project_root));
        let (value, source) = if telemetry_off {
            (
                "disabled (AIDA_TELEMETRY kill-switch)".to_string(),
                PolicySource::Env("AIDA_TELEMETRY"),
            )
        } else if env_on {
            ("enabled".to_string(), PolicySource::Env("AIDA_FIELD_STUDY"))
        } else if let Some(b) = configured {
            (
                if b { "enabled" } else { "disabled" }.to_string(),
                PolicySource::ProjectConfig,
            )
        } else {
            (
                if effective {
                    "enabled"
                } else {
                    "disabled (unset)"
                }
                .to_string(),
                PolicySource::Default,
            )
        };
        PolicySection {
            section: "field_study",
            header: "[field_study] — observe-only rule-adherence study".to_string(),
            rows: vec![PolicyRow {
                key: "enabled",
                value,
                source,
            }],
        }
    });

    // --- Intake policy. trace:STORY-560 ---
    sections.push({
        let intake = crate::intake::IntakeConfig::load(project_root);
        let default = crate::intake::IntakeConfig::default();
        let src = |is_default: bool| {
            if is_default {
                PolicySource::Default
            } else {
                PolicySource::ProjectConfig
            }
        };
        PolicySection {
            section: "intake",
            header: "[intake]".to_string(),
            rows: vec![
                PolicyRow {
                    key: "disposition_bias",
                    value: intake.disposition_bias.as_str().to_string(),
                    source: src(intake.disposition_bias == default.disposition_bias),
                },
                PolicyRow {
                    key: "on_apply",
                    value: intake.on_apply.as_str().to_string(),
                    source: src(intake.on_apply == default.on_apply),
                },
                PolicyRow {
                    key: "do_not_approve_classes",
                    value: intake.do_not_approve_classes.join(", "),
                    source: src(intake.do_not_approve_classes == default.do_not_approve_classes),
                },
            ],
        }
    });

    // --- Ultraplan suggestion mode. trace:TASK-304 (surfaced for STORY-677) ---
    sections.push({
        let mode = read_ultraplan_config(project_root).mode;
        let configured = config_lookup(cfg.as_ref(), "ultraplan", "mode")
            .and_then(|v| v.as_str())
            .and_then(UltraplanMode::from_token)
            .is_some();
        let (value, source) = (
            match mode {
                UltraplanMode::Never => "never".to_string(),
                UltraplanMode::OnDemand => "on-demand".to_string(),
                UltraplanMode::Suggested => "suggested".to_string(),
            },
            if configured {
                PolicySource::ProjectConfig
            } else {
                PolicySource::Default
            },
        );
        PolicySection {
            section: "ultraplan",
            header: "[ultraplan]".to_string(),
            rows: vec![PolicyRow {
                key: "mode",
                value,
                source,
            }],
        }
    });

    // --- Presence settings. trace:STORY-561 ---
    sections.push({
        let render_str = |section: &str, key: &str, default: &str| match config_lookup(
            cfg.as_ref(),
            section,
            key,
        )
        .and_then(|v| v.as_str())
        {
            Some(s) => (s.trim().to_string(), PolicySource::ProjectConfig),
            None => (default.to_string(), PolicySource::Default),
        };
        let mut rows = Vec::new();
        for (key, default) in [
            ("consumers", "on"),
            ("away_drain", "headless-both"),
            ("home_offer", "surface"),
            ("questions", "quiet-when-away"),
        ] {
            let (value, source) = render_str("presence", key, default);
            rows.push(PolicyRow { key, value, source });
        }
        PolicySection {
            section: "presence",
            header: "[presence]".to_string(),
            rows,
        }
    });

    // --- Workflow hints. trace:STORY-106 (env: AIDA_HINTS) ---
    sections.push({
        let env = std::env::var("AIDA_HINTS").ok().filter(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on" | "false" | "0" | "no" | "off"
            )
        });
        let configured =
            config_lookup(cfg.as_ref(), "hints", "workflow_hints").and_then(|v| v.as_bool());
        let effective = workflow_hints::enabled(Some(project_root));
        let source = if env.is_some() {
            PolicySource::Env("AIDA_HINTS")
        } else if configured.is_some() {
            PolicySource::ProjectConfig
        } else {
            PolicySource::Default
        };
        PolicySection {
            section: "hints",
            header: "[hints]".to_string(),
            rows: vec![PolicyRow {
                key: "workflow_hints",
                value: if effective {
                    "enabled".to_string()
                } else {
                    "disabled".to_string()
                },
                source,
            }],
        }
    });

    // --- UI glyphs/theme rendering (EPIC-45 / STORY-633). The glyph profile +
    // theme are read by the `glyphs` module via its own precedence chain
    // (`AIDA_GLYPHS` env > project > user > default); surface the resolved
    // values so `config show` covers the visible-rendering knobs too. Reuses
    // the module's own resolvers — no parallel parse. trace:TASK-793 | ai:claude
    sections.push({
        let mut rows = Vec::new();

        // `glyphs` profile: env > project `[ui] glyphs` > user > default unicode.
        let env_glyphs = std::env::var("AIDA_GLYPHS")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let project_glyphs =
            config_lookup(cfg.as_ref(), "ui", "glyphs").and_then(|v| v.as_str().map(String::from));
        let profile = crate::glyphs::active_profile(Some(project_root));
        let glyphs_source = if env_glyphs.is_some() {
            PolicySource::Env("AIDA_GLYPHS")
        } else if project_glyphs.is_some() {
            PolicySource::ProjectConfig
        } else {
            PolicySource::Default
        };
        rows.push(PolicyRow {
            key: "glyphs",
            value: profile.name().to_string(),
            source: glyphs_source,
        });

        // `theme`: project `[ui] theme` > user > none. `AIDA_GLYPHS` does not
        // name a theme, so there is no env tier here (mirrors `active_theme`).
        let project_theme =
            config_lookup(cfg.as_ref(), "ui", "theme").and_then(|v| v.as_str().map(String::from));
        let (theme_value, theme_source) = match crate::glyphs::active_theme(Some(project_root)) {
            Some(t) => {
                let source = if project_theme.is_some() {
                    PolicySource::ProjectConfig
                } else {
                    PolicySource::GlobalConfig
                };
                (t.name.to_string(), source)
            }
            None => ("(none)".dimmed().to_string(), PolicySource::Default),
        };
        rows.push(PolicyRow {
            key: "theme",
            value: theme_value,
            source: theme_source,
        });

        PolicySection {
            section: "ui",
            header: "[ui] — glyph profile + theme".to_string(),
            rows,
        }
    });

    // --- Seat policy: which configurable buckets show on the operator vs the
    // advisor worklist. trace:STORY-620 ---
    sections.push({
        let project_cfg = project_root.join(".aida/config.toml");
        let global_cfg = aida_home_dir().map(|h| h.join(".aida/config.toml"));
        let mut rows = Vec::new();
        for &key in seats::CONFIGURABLE_KEYS {
            // Re-derive the source by precedence (project > user-global >
            // default) so the row shows where the effective value came from.
            let project = seats::seat_in_file(&project_cfg, key);
            let global = global_cfg
                .as_deref()
                .and_then(|p| seats::seat_in_file(p, key));
            let (seat, source) = match (project, global) {
                (Some(s), _) => (s, PolicySource::ProjectConfig),
                (None, Some(s)) => (s, PolicySource::GlobalConfig),
                (None, None) => (seats::default_seat(key), PolicySource::Default),
            };
            rows.push(PolicyRow {
                key,
                value: seat.as_str().to_string(),
                source,
            });
        }
        PolicySection {
            section: "seats",
            header: "[seats] — operator (aida human) vs advisor (aida advisor) worklist"
                .to_string(),
            rows,
        }
    });

    // --- Team RBAC guardrail (STORY-647): the gated-op permission map, the
    // protected-tag set + its required role, and strict mode. GUARDRAIL, NOT
    // SECURITY — the store is a shared branch; this stops accidents + leaves an
    // audit trail, it is not access control. Resolution reuses the same
    // `permissions::TeamPermissions` reader the gates consult, so `config show`
    // reflects what the binary actually enforces. trace:STORY-647 | ai:claude
    sections.push({
        let team = permissions::TeamPermissions::from_config(cfg.as_ref());
        let mut rows = Vec::new();
        let team_present = cfg
            .as_ref()
            .map(|c| c.get("team").is_some())
            .unwrap_or(false);
        let src = |configured: bool| {
            if configured {
                PolicySource::ProjectConfig
            } else {
                PolicySource::Default
            }
        };
        rows.push(PolicyRow {
            key: "strict",
            value: if team.strict {
                "true (non-rostered = least-privilege; refusals roster-authoritative)".to_string()
            } else {
                "false (slice-1: env/default fallback)".to_string()
            },
            source: src(team_present
                && cfg
                    .as_ref()
                    .and_then(|c| c.get("team"))
                    .and_then(|t| t.get("strict"))
                    .is_some()),
        });
        rows.push(PolicyRow {
            key: "protected_tags",
            value: team.protected_tags_display(),
            source: src(cfg
                .as_ref()
                .and_then(|c| c.get("team"))
                .and_then(|t| t.get("protected_tags"))
                .is_some()),
        });
        // The per-op minimum roles (the permission map).
        for (op, key) in permissions::POLICY_DISPLAY_OPS {
            rows.push(PolicyRow {
                key,
                value: team.min_role(*op),
                source: src(cfg
                    .as_ref()
                    .and_then(|c| c.get("team"))
                    .and_then(|t| t.get("permissions"))
                    .and_then(|p| p.get(key))
                    .is_some()),
            });
        }
        rows.push(PolicyRow {
            key: "protected_role",
            value: team.min_role(permissions::GatedOp::ProtectedSpec),
            source: src(cfg
                .as_ref()
                .and_then(|c| c.get("team"))
                .and_then(|t| t.get("protected_role"))
                .is_some()),
        });
        PolicySection {
            section: "team",
            header:
                "[team] — RBAC guardrail (NOT security: shared store; stops accidents + audits)"
                    .to_string(),
            rows,
        }
    });

    // --- [seat] — seat authority grant policies (TASK-1787). ---
    // trace:TASK-1787 | ai:antigravity
    // trace:STORY-2828 | ai:claude — one loader for every lifetime cap.
    {
        use crate::gate::seat_authority::{self as seat, CapSource};
        let source = |cap: &seat::HourCap| match cap.source {
            CapSource::Default => PolicySource::Default,
            CapSource::Global => PolicySource::GlobalConfig,
            CapSource::Project => PolicySource::ProjectConfig,
        };
        let grant = seat::resolve_hour_cap(
            Some(project_root),
            ("seat", "max_grant_hours"),
            seat::DEFAULT_MAX_GRANT_HOURS,
        );
        let inline = seat::resolve_hour_cap(
            Some(project_root),
            seat::INLINE_GRANT_MAX_KEY,
            seat::INLINE_PARENT_MAX.num_hours() as u32,
        );
        // The inline grant never outlives the seat maximum.
        let inline = if grant.hours < inline.hours {
            grant
        } else {
            inline
        };
        let mandate = seat::resolve_hour_cap(
            Some(project_root),
            seat::MANDATE_MAX_TTL_KEY,
            crate::gate::mandate::MAX_TTL.num_hours() as u32,
        );
        // trace:STORY-4485 | ai:claude — every seat that has a built-in default.
        let seats = "advisor product implementer integrator reviewer".split(' ');
        let delegation = |key: &'static str| {
            let resolved = seat::resolve_default_delegations(Some(project_root), key);
            let value = seat_list_text(&resolved.seats);
            let source = match resolved.source {
                CapSource::Default => PolicySource::Default,
                CapSource::Global => PolicySource::GlobalConfig,
                CapSource::Project => PolicySource::ProjectConfig,
            };
            PolicyRow { key, value, source }
        };
        sections.push(PolicySection {
            section: "seat",
            header: "[seat] — seat authority grant policy".to_string(),
            rows: vec![
                PolicyRow {
                    key: "max_grant_hours",
                    value: format!("{}h", grant.hours),
                    source: source(&grant),
                },
                PolicyRow {
                    key: "inline_grant_max_hours",
                    value: format!("{}h", inline.hours),
                    source: source(&inline),
                },
            ],
        });
        // trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
        sections.push(PolicySection {
            section: "seat.default_delegations",
            header: "[seat.default_delegations] — default delegated seats on `aida role enter`"
                .to_string(),
            rows: seats.map(delegation).collect(),
        });
        sections.push(PolicySection {
            section: "mandate",
            header: "[mandate] — mandate lifetime cap".to_string(),
            rows: vec![PolicyRow {
                key: "max_ttl_hours",
                value: format!("{}h", mandate.hours),
                source: source(&mandate),
            }],
        });
    }

    sections
}

/// Handle `aida config hints [true|false]` — show or persist the
/// `[hints] workflow_hints` setting.
// trace:STORY-106 | ai:claude
pub(crate) fn handle_config_hints(arg: Option<&str>, storage: &Storage) -> Result<()> {
    let project_root = storage
        .path()
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("could not resolve project root from storage path"))?;

    match arg {
        None => {
            let effective = workflow_hints::enabled(Some(&project_root));
            // BUG-93: only attribute the source to the env var when its value
            // is one `enabled()` actually recognizes. `enabled()` silently
            // ignores unrecognized values (`AIDA_HINTS=garbage`) and falls
            // through to config/default, so claiming "(env)" there is wrong.
            let env = std::env::var("AIDA_HINTS").ok().filter(|s| {
                matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes" | "on" | "false" | "0" | "no" | "off"
                )
            });
            println!(
                "Workflow hints: {}",
                if effective {
                    "enabled".green().to_string()
                } else {
                    "disabled".yellow().to_string()
                }
            );
            if let Some(v) = env {
                println!("  source: AIDA_HINTS={} (env)", v);
            } else {
                println!("  source: .aida/config.toml (or default if unset)");
            }
        }
        Some(raw) => {
            let value = match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => true,
                "false" | "0" | "no" | "off" => false,
                _ => anyhow::bail!("Invalid value `{}` — use `true` or `false`.", raw),
            };
            let prior = workflow_hints::persist_setting(&project_root, value)?;
            println!(
                "{} workflow_hints {} {}",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                if value { "enabled" } else { "disabled" },
                match prior {
                    Some(p) if p == value => "(no change)".dimmed().to_string(),
                    Some(p) => format!("(was {})", p).dimmed().to_string(),
                    None => "(was unset, using default)".dimmed().to_string(),
                }
            );
            if std::env::var("AIDA_HINTS").is_ok() {
                eprintln!(
                    "{} AIDA_HINTS env var is set — it overrides this config until unset.",
                    "Note:".yellow()
                );
            }
        }
    }
    Ok(())
}

/// A one-line explanation + built-in default for a config knob, keyed by
/// `(section, key)` — DERIVED from the central [`CONFIG_KNOBS`] registry
/// (STORY-671). The framing matches `docs/environment-variables.md` and the
/// `aida config show` rationale so the TUI carries the same human story the docs
/// do. Knobs with no declaration fall back to a generic placeholder.
// trace:STORY-671 trace:STORY-661 | ai:claude
fn config_knob_doc(section: &str, key: &str) -> (&'static str, &'static str) {
    match config_knob_spec(section, key) {
        Some(spec) => (spec.doc, spec.default),
        None => ("(no description available)", "(see config show)"),
    }
}

// trace:STORY-4485 | ai:claude — a list of seats as `config show` and the menu print it.
fn seat_list_text(seats: &[String]) -> String {
    seats
        .is_empty()
        .then(|| "(none)".into())
        .unwrap_or_else(|| seats.join(", "))
}

/// `aida config menu` — assemble the configurable-item rows from the live
/// policy registry (the same source `aida config show` walks) and launch the
/// navigable TUI. Read + navigate only for this slice; inline editing is a
/// follow-up. The registry resolves every knob's value + source directly from
/// `.aida/config.toml`, the global files, and the `AIDA_*` env knobs, so this
/// is a view over the real readers — never a parallel re-derivation.
///
/// No-TTY degrades gracefully: prints a pointer to `aida config show` and
/// exits 0, mirroring how `aida tui` / `aida --asciinema` handle a missing
/// terminal.
// trace:STORY-661 | ai:claude
#[cfg(feature = "tui")]
pub(crate) fn handle_config_menu_command() -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        println!("config menu needs a TTY; use `aida config show` to view config from here.");
        return Ok(());
    }

    let project_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let items = build_config_menu_items(&project_root);
    // STORY-669: the edit callback lives cli-side (the tui crate stays free of
    // an aida-cli dependency) — it writes through `config_edit::set_kv` and
    // re-resolves the row from the live registry.
    aida_tui::run_config_menu(items, |item, requested| {
        cli_edit_config_knob(&project_root, item, requested)
    })
}

/// Stub for binaries built without the `tui` feature — `aida config menu`
/// points the user at `aida config show` rather than half-running.
// trace:STORY-661 | ai:claude
#[cfg(not(feature = "tui"))]
pub(crate) fn handle_config_menu_command() -> Result<()> {
    println!("config menu requires a build with the TUI enabled; use `aida config show`.");
    Ok(())
}

/// Project the policy registry into plain-text [`aida_tui::ConfigMenuItem`]
/// rows: strip ANSI from the resolved value, flatten the source to a plain
/// scope label, and attach the per-knob default + explanation.
// trace:STORY-661
#[cfg(feature = "tui")]
fn build_config_menu_items(project_root: &std::path::Path) -> Vec<aida_tui::ConfigMenuItem> {
    use crate::gate::seat_authority::builtin_default_delegations;
    let mut items = Vec::new();
    for section in policy_registry(project_root) {
        for row in &section.rows {
            let (explanation, default) = config_knob_doc(section.section, row.key);
            let default = match section.section {
                "seat.default_delegations" => seat_list_text(&builtin_default_delegations(row.key)),
                _ => default.to_string(), // trace:STORY-4485 | ai:claude — a seat's own default
            };
            let edit = config_knob_edit_kind(section.section, row.key);
            let read_only_reason = config_knob_readonly_reason(section.section, row.key);
            items.push(aida_tui::ConfigMenuItem {
                section: section.section.to_string(),
                name: row.key.to_string(),
                value: menu_row_value(section.section, row.key, &row.value),
                default: default.to_string(),
                scope: row.source.plain_label(),
                explanation: explanation.to_string(),
                edit,
                read_only_reason,
            });
        }
    }
    items
}

/// The edit metadata the menu's write-back path needs for a config knob, keyed
/// by `(section, key)` — DERIVED from the central [`CONFIG_KNOBS`] registry
/// (STORY-671). Returns the editable [`EditSafety`] variants (`Bool` / `Enum` /
/// `Integer`) only; a `ReadOnly` declaration or an undeclared knob yields `None`
/// so the editor refuses it. This replaces the former hand-maintained
/// `config_knob_meta` table — the SAFE set is now whatever the registry declares
/// editable.
// trace:STORY-671 trace:STORY-669 trace:STORY-677 | ai:claude
#[cfg(feature = "tui")]
fn config_knob_meta(section: &str, key: &str) -> Option<EditSafety> {
    match config_knob_spec(section, key)?.edit {
        edit @ (EditSafety::Bool { .. }
        | EditSafety::Enum { .. }
        | EditSafety::Integer { .. }
        | EditSafety::Duration { .. }) => Some(edit),
        EditSafety::ReadOnly { .. } => None,
    }
}

/// Project a knob's registry edit-safety into the TUI [`aida_tui::EditKind`].
/// A `ReadOnly` declaration or an undeclared knob → `ReadOnly`.
// trace:STORY-671 trace:STORY-677 | ai:claude
#[cfg(feature = "tui")]
pub(crate) fn config_knob_edit_kind(section: &str, key: &str) -> aida_tui::EditKind {
    match config_knob_spec(section, key).map(|s| s.edit) {
        Some(EditSafety::Bool { .. }) => aida_tui::EditKind::Bool,
        Some(EditSafety::Enum { allowed }) => {
            aida_tui::EditKind::Enum(allowed.iter().map(|s| s.to_string()).collect())
        }
        Some(EditSafety::Integer { min, max }) => aida_tui::EditKind::Integer { min, max },
        Some(EditSafety::Duration { .. }) => aida_tui::EditKind::Duration,
        Some(EditSafety::ReadOnly { .. }) | None => aida_tui::EditKind::ReadOnly,
    }
}

/// The registry-declared reason a knob is `ReadOnly`, for the `?` help
/// overlay's operational-consequence line (STORY-1470). `None` for an
/// editable knob or an undeclared one — the overlay simply omits the line.
// trace:STORY-1470 | ai:claude
#[cfg(feature = "tui")]
fn config_knob_readonly_reason(section: &str, key: &str) -> Option<String> {
    match config_knob_spec(section, key)?.edit {
        EditSafety::ReadOnly { reason } => Some(reason.to_string()),
        EditSafety::Bool { .. }
        | EditSafety::Enum { .. }
        | EditSafety::Integer { .. }
        | EditSafety::Duration { .. } => None,
    }
}

/// Re-resolve one knob's (value, scope) strings from the live registry, exactly
/// as `build_config_menu_items` does — so a freshly-written value shows live in
/// the menu.
// trace:STORY-669 | ai:claude
#[cfg(feature = "tui")]
fn resolve_config_menu_row(
    project_root: &std::path::Path,
    section: &str,
    key: &str,
) -> Option<(String, String)> {
    for s in policy_registry(project_root) {
        if s.section != section {
            continue;
        }
        for row in &s.rows {
            if row.key == key {
                return Some((
                    menu_row_value(section, key, &row.value),
                    row.source.plain_label(),
                ));
            }
        }
    }
    None
}

/// The cli-side edit callback the config menu invokes on Enter/Space over an
/// editable row (STORY-669, extended STORY-677). `requested` is `None` for a
/// `Bool` toggle (this fn flips the stored value) and `Some(value)` for the
/// enum value cycled to or the integer typed in — the TUI derives those; this
/// fn just writes the TOML value through the section-preserving writer to the
/// file the value currently lives in, then re-resolves the row. Env-shadowed
/// knobs are refused (the var still wins).
// trace:STORY-669 trace:STORY-677
#[cfg(feature = "tui")]
pub(crate) fn cli_edit_config_knob(
    project_root: &std::path::Path,
    item: &aida_tui::ConfigMenuItem,
    requested: Option<&str>,
) -> aida_tui::EditOutcome {
    use aida_tui::EditOutcome;

    // Env-shadowed: writing config.toml wouldn't change the effective value.
    if item.scope.contains("(env)") {
        let var = item
            .scope
            .split_whitespace()
            .next()
            .unwrap_or("the env var");
        return EditOutcome::Blocked(format!("overridden by {var} — unset it to edit"));
    }
    if item.section == "agents" && matches!(item.name.as_str(), "claude" | "codex" | "antigravity")
    {
        return cli_edit_agent_profile(project_root, item);
    }
    if item.section == "permissions"
        && matches!(item.name.as_str(), "claude" | "codex" | "antigravity")
    {
        return cli_edit_permission_posture(project_root, item, requested);
    }
    if item.section == "mcp" && item.name == "aida_registered" {
        return cli_toggle_local_aida_mcp_registration(project_root);
    }
    let Some(meta) = config_knob_meta(&item.section, &item.name) else {
        return EditOutcome::Blocked(format!("{} is not editable here", item.name));
    };
    if let EditSafety::Duration { min_secs, max_secs } = meta {
        return cli_edit_duration_knob(project_root, item, requested, min_secs, max_secs);
    }

    // Write to the file the value currently lives in: user-scoped → the global
    // config; project or unset → the project config.
    let scope = if item.scope.starts_with("~/.aida") {
        crate::glyph_config::Scope::User
    } else {
        crate::glyph_config::Scope::Project
    };
    let path = match capture_glyph_exec(scope)
        .and_then(|exec| crate::glyph_config::config_path_for(scope, &exec))
    {
        Ok(p) => p,
        Err(e) => return EditOutcome::Blocked(format!("cannot resolve config path: {e}")),
    };

    // Derive the toml value to write per edit kind. Bool toggles the current
    // stored value (read back from disk, not the rendered row, so a failed
    // write surfaces honestly); enum/integer write the TUI-supplied value.
    let new_value: toml_edit::Value = match meta {
        EditSafety::Bool { default } => {
            let current = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| toml::from_str::<toml::Value>(&s).ok())
                .and_then(|cfg| {
                    config_lookup(Some(&cfg), &item.section, &item.name).and_then(|v| v.as_bool())
                })
                .unwrap_or(default);
            toml_edit::Value::from(!current)
        }
        EditSafety::Enum { allowed } => {
            let Some(v) = requested else {
                return EditOutcome::Blocked(format!("no value supplied for {}", item.name));
            };
            if !allowed.contains(&v) {
                return EditOutcome::Blocked(format!(
                    "{v:?} is not an allowed value for {}",
                    item.name
                ));
            }
            toml_edit::Value::from(v)
        }
        EditSafety::Integer { min, max } => {
            let Some(v) = requested else {
                return EditOutcome::Blocked(format!("no value supplied for {}", item.name));
            };
            let Ok(n) = v.parse::<i64>() else {
                return EditOutcome::Blocked(format!("{v:?} is not an integer"));
            };
            if n < min || n > max {
                return EditOutcome::Blocked(format!("{n} is out of range [{min}, {max}]"));
            }
            toml_edit::Value::from(n)
        }
        EditSafety::Duration { .. } => {
            return EditOutcome::Blocked(format!("{} is a duration knob", item.name));
        }
        // `config_knob_meta` filters ReadOnly out above, so this is unreachable —
        // but matched explicitly so a new EditSafety variant trips the compiler.
        EditSafety::ReadOnly { reason } => {
            return EditOutcome::Blocked(format!("{} is read-only: {reason}", item.name));
        }
    };

    if let Err(e) = crate::config_edit::set_kv(&path, &item.section, &item.name, new_value.clone())
    {
        return EditOutcome::Blocked(format!("write failed: {e}"));
    }

    match resolve_config_menu_row(project_root, &item.section, &item.name) {
        Some((value, scope)) => EditOutcome::Updated { value, scope },
        None => EditOutcome::Updated {
            value: rendered_toml_value(&new_value),
            scope: path.display().to_string(),
        },
    }
}

/// Write a validated duration knob to the project config. A dotted key
/// (`red_main.fix_window`) goes to its nested table (`[landing.red_main]`).
/// Landing policy is read from the default branch, so the new value takes
/// effect once the edit lands there.
// trace:STORY-2897 | ai:claude
#[cfg(feature = "tui")]
fn cli_edit_duration_knob(
    project_root: &std::path::Path,
    item: &aida_tui::ConfigMenuItem,
    requested: Option<&str>,
    min_secs: u64,
    max_secs: u64,
) -> aida_tui::EditOutcome {
    use aida_tui::EditOutcome;
    let Some(value) = requested.map(str::trim).filter(|v| !v.is_empty()) else {
        return EditOutcome::Blocked(format!("no value supplied for {}", item.name));
    };
    let Some(secs) = crate::presence::parse_duration_secs(value) else {
        return EditOutcome::Blocked(format!(
            "{value:?} is not a duration such as 2h or 90m — {} unchanged",
            item.name
        ));
    };
    if !(min_secs..=max_secs).contains(&secs) {
        return EditOutcome::Blocked(format!(
            "{value} is outside {}m..{}m — {} unchanged",
            min_secs / 60,
            max_secs / 60,
            item.name
        ));
    }
    let parts: Vec<&str> = item.name.split('.').collect();
    let Some((key, nested)) = parts.split_last() else {
        return EditOutcome::Blocked(format!("{} has no key", item.name));
    };
    let mut tables = vec![item.section.as_str()];
    tables.extend(nested.iter().copied());
    let path = crate::config_init::config_path_for_project(project_root);
    if let Err(e) =
        crate::config_edit::set_nested(&path, &tables, key, toml_edit::Value::from(value))
    {
        return EditOutcome::Blocked(format!("write failed: {e}"));
    }
    EditOutcome::Updated {
        value: format!("{value} (in effect once it is on the default branch)"),
        scope: path.display().to_string(),
    }
}

#[cfg(feature = "tui")]
fn menu_row_value(section: &str, key: &str, raw: &str) -> String {
    let plain = strip_ansi_color(raw);
    if section == "permissions" && matches!(key, "claude" | "codex" | "antigravity") {
        plain
            .split_whitespace()
            .next()
            .unwrap_or(plain.as_str())
            .to_string()
    } else if section == "mcp" && key == "aida_registered" {
        plain
            .split_whitespace()
            .next()
            .unwrap_or(plain.as_str())
            .to_string()
    } else {
        plain
    }
}

#[cfg(feature = "tui")]
fn cli_edit_permission_posture(
    project_root: &std::path::Path,
    item: &aida_tui::ConfigMenuItem,
    requested: Option<&str>,
) -> aida_tui::EditOutcome {
    use aida_tui::EditOutcome;

    let Some(requested) = requested else {
        return EditOutcome::Blocked(format!("no tier supplied for {}", item.name));
    };
    let tier = match requested {
        "contained" => ConfigPermissionTier::Contained,
        "native" => ConfigPermissionTier::Native,
        // The menu runs in raw mode and cannot take a typed [y/N], so it never
        // writes bypass itself: it hands the person to the gated command.
        // trace:BUG-1667 | ai:claude
        "bypass" => {
            return EditOutcome::Blocked(
                "bypass needs a typed confirmation: quit the menu and run \
                 `aida config permissions set bypass` in a terminal"
                    .to_string(),
            )
        }
        other => return EditOutcome::Blocked(format!("{other:?} is not an allowed tier")),
    };
    let scope = if item.scope.starts_with("~/.") {
        PermissionPostureScope::User
    } else {
        PermissionPostureScope::Local
    };
    if let Err(e) = apply_permission_posture(project_root, tier, scope) {
        return EditOutcome::Blocked(format!("write failed: {e}"));
    }
    match resolve_config_menu_row(project_root, &item.section, &item.name) {
        Some((value, scope)) => EditOutcome::Updated { value, scope },
        None => EditOutcome::Updated {
            value: requested.to_string(),
            scope: scope.label().to_string(),
        },
    }
}

// trace:STORY-1131 | ai:codex
fn local_aida_mcp_registered(project_root: &std::path::Path) -> bool {
    read_local_mcp_json(project_root)
        .ok()
        .flatten()
        .and_then(|root| {
            root.get("mcpServers")
                .and_then(|servers| servers.get("aida"))
                .cloned()
        })
        .is_some()
}

#[cfg(feature = "tui")]
fn cli_toggle_local_aida_mcp_registration(project_root: &std::path::Path) -> aida_tui::EditOutcome {
    use aida_tui::EditOutcome;

    let result = if local_aida_mcp_registered(project_root) {
        remove_local_aida_mcp_registration(project_root)
    } else {
        add_local_aida_mcp_registration(project_root)
    };
    if let Err(e) = result {
        return EditOutcome::Blocked(format!("MCP registration toggle failed: {e}"));
    }
    match resolve_config_menu_row(project_root, "mcp", "aida_registered") {
        Some((value, scope)) => EditOutcome::Updated { value, scope },
        None => EditOutcome::Updated {
            value: if local_aida_mcp_registered(project_root) {
                "yes".to_string()
            } else {
                "no".to_string()
            },
            scope: ".mcp.json".to_string(),
        },
    }
}

// trace:STORY-1131 | ai:codex
pub(crate) fn add_local_aida_mcp_registration(project_root: &std::path::Path) -> Result<()> {
    let mut root = read_local_mcp_json(project_root)?.unwrap_or_else(|| serde_json::json!({}));
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!(".mcp.json must be a JSON object"))?;
    let servers = root_obj
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("mcpServers must be a JSON object"))?;
    let aida_exe = resolve_aida_exe();
    servers_obj.insert(
        "aida".to_string(),
        serde_json::json!({
            "command": aida_exe.to_string_lossy(),
            "args": ["mcp-serve"],
            "description": "AIDA — spec graph + coordination surface (STORY-361)"
        }),
    );
    write_local_mcp_json(project_root, &root)
}

// trace:STORY-1131 | ai:codex
pub(crate) fn remove_local_aida_mcp_registration(project_root: &std::path::Path) -> Result<()> {
    let Some(mut root) = read_local_mcp_json(project_root)? else {
        return Ok(());
    };
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!(".mcp.json must be a JSON object"))?;
    if let Some(servers) = root_obj
        .get_mut("mcpServers")
        .and_then(serde_json::Value::as_object_mut)
    {
        servers.remove("aida");
    }
    write_local_mcp_json(project_root, &root)
}

// trace:STORY-1131 | ai:codex
fn read_local_mcp_json(project_root: &std::path::Path) -> Result<Option<serde_json::Value>> {
    let path = project_root.join(".mcp.json");
    match std::fs::read_to_string(&path) {
        Ok(body) => serde_json::from_str(&body)
            .map(Some)
            .with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

// trace:STORY-1131 | ai:codex
fn write_local_mcp_json(project_root: &std::path::Path, root: &serde_json::Value) -> Result<()> {
    // `.mcp.json` is harness settings the product branch often tracks.
    // trace:STORY-1741 | ai:claude
    aida_core::scaffolding::refuse_in_adopted_worktree(project_root)?;
    let path = project_root.join(".mcp.json");
    let body = serde_json::to_string_pretty(root)?;
    aida_core::write_atomic(&path, format!("{body}\n"))
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(feature = "tui")]
fn cli_edit_agent_profile(
    project_root: &std::path::Path,
    item: &aida_tui::ConfigMenuItem,
) -> aida_tui::EditOutcome {
    use aida_tui::EditOutcome;

    let mut selection = crate::init_cmd::read_enabled_agent_selection(project_root).unwrap_or(
        crate::init_cmd::AgentSelection {
            claude: true,
            codex: true,
            antigravity: true,
        },
    );
    let currently_enabled = match item.name.as_str() {
        "claude" => selection.claude,
        "codex" => selection.codex,
        "antigravity" => selection.antigravity,
        _ => return EditOutcome::Blocked(format!("unknown agent profile {}", item.name)),
    };
    let enabling = !currently_enabled;
    match item.name.as_str() {
        "claude" => selection.claude = enabling,
        "codex" => selection.codex = enabling,
        "antigravity" => selection.antigravity = enabling,
        _ => {}
    }

    if let Err(e) = crate::init_cmd::write_enabled_agent_selection(project_root, selection) {
        return EditOutcome::Blocked(format!("write failed: {e}"));
    }
    if enabling {
        if let Err(e) = scaffold_enabled_agent_profile(project_root, &item.name) {
            return EditOutcome::Blocked(format!("enabled, but scaffold failed: {e}"));
        }
    }

    match resolve_config_menu_row(project_root, &item.section, &item.name) {
        Some((value, scope)) => EditOutcome::Updated { value, scope },
        None => EditOutcome::Updated {
            value: if enabling { "enabled" } else { "disabled" }.to_string(),
            scope: ".aida/config.toml".to_string(),
        },
    }
}

#[cfg(feature = "tui")]
pub(crate) fn scaffold_enabled_agent_profile(
    project_root: &std::path::Path,
    profile: &str,
) -> Result<()> {
    let mut selection = crate::init_cmd::AgentSelection {
        claude: false,
        codex: false,
        antigravity: false,
    };
    match profile {
        "claude" => selection.claude = true,
        "codex" => selection.codex = true,
        "antigravity" => selection.antigravity = true,
        _ => return Ok(()),
    }
    let mut config = ScaffoldConfig::default();
    selection.apply_to_scaffold_config(&mut config, false);
    let db_path = aida_core::db::project_cache_path(project_root);
    let mut scaffolder = aida_core::scaffolding::Scaffolder::with_database(
        project_root.to_path_buf(),
        config,
        db_path,
    );
    let store = aida_core::RequirementsStore::default();
    // trace:STORY-1741 | ai:claude
    let preview = scaffolder.preview_for_write(&store)?;
    // Codex and Antigravity share the portable `.agents/skills` pack; a
    // legacy per-vendor pack appears in the preview only when it already
    // exists. A pack's delivered-skills manifest is recorded only when this
    // run actually wrote a skill into it, so a manifest never lands in a
    // pack that received nothing (e.g. one holding only other tools'
    // skills). Recorded on every exit, including an early IO error.
    // trace:TASK-1503 | ai:claude
    // trace:BUG-1639 | ai:claude
    let mut written_packs = std::collections::BTreeSet::new();
    let result =
        write_enabled_agent_profile_files(project_root, profile, &preview, &mut written_packs);
    for plan in &preview.skill_packs {
        if !written_packs.contains(&plan.pack) {
            continue;
        }
        if let Some(warning) = &plan.warning {
            eprintln!("warning: {warning}");
            continue;
        }
        if let Err(e) = plan.record(project_root, &std::collections::BTreeSet::new()) {
            eprintln!(
                "warning: could not record delivered skills in {} ({e})",
                plan.pack.display()
            );
        }
    }
    result
}

/// Write the files of one newly enabled agent profile that do not exist
/// yet, noting each skill pack that received a skill.
// trace:BUG-1639 | ai:claude
#[cfg(feature = "tui")]
fn write_enabled_agent_profile_files(
    project_root: &std::path::Path,
    profile: &str,
    preview: &aida_core::ScaffoldPreview,
    written_packs: &mut std::collections::BTreeSet<std::path::PathBuf>,
) -> Result<()> {
    for artifact in &preview.artifacts {
        let rel = artifact.path.to_string_lossy().replace('\\', "/");
        let wanted = match profile {
            "claude" => rel == "CLAUDE.md" || rel == ".mcp.json" || rel.starts_with(".claude/"),
            "codex" => {
                rel == "AGENTS.md"
                    || rel.starts_with(".codex/")
                    || rel.starts_with(".agents/skills/")
            }
            "antigravity" => {
                rel == "AGENTS.md"
                    || rel.starts_with(".antigravity/")
                    || rel.starts_with(".agents/skills/")
            }
            _ => false,
        };
        if !wanted {
            continue;
        }
        let dest = project_root.join(&artifact.path);
        if dest.exists() {
            continue;
        }
        // Never write through a symlinked file or skill directory.
        // trace:BUG-1645 | ai:claude
        if aida_core::scaffolding::symlink_blocking_write(project_root, &artifact.path, &dest)
            .is_some()
        {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(dest, &artifact.content)?;
        if let Some((pack, _)) = aida_core::scaffolding::refresh::skill_in_pack(&artifact.path) {
            written_packs.insert(pack);
        }
    }
    Ok(())
}

/// Render a freshly-written toml value as the plain fallback display string
/// (used only when the live re-resolve can't find the row).
// trace:STORY-677
#[cfg(feature = "tui")]
fn rendered_toml_value(v: &toml_edit::Value) -> String {
    match v {
        toml_edit::Value::String(s) => s.value().to_string(),
        toml_edit::Value::Integer(i) => i.value().to_string(),
        toml_edit::Value::Boolean(b) => b.value().to_string(),
        other => other.to_string().trim().to_string(),
    }
}

// Capture at the config command boundary; the path resolver has no ambient inputs.
// trace:STORY-2538 | ai:codex
fn capture_glyph_exec(
    scope: crate::glyph_config::Scope,
) -> Result<aida_core::exec_context::ExecContext> {
    use aida_core::exec_context::{Environment, ExecContext, SystemClock, ToolPaths};
    let environment = Environment::capture();
    let home = crate::home_dir();
    #[cfg(test)]
    let home = environment
        .get("AIDA_TEST_HOME")
        .map(|path| std::path::PathBuf::from(path).join("home"))
        .or(home);
    let root = match scope {
        crate::glyph_config::Scope::Project => crate::find_project_root()
            .context("not inside an AIDA project — run `aida init`, or use `--user`")?,
        crate::glyph_config::Scope::User => std::path::PathBuf::new(),
    };
    Ok(ExecContext::new(
        environment,
        home,
        root.clone(),
        root,
        ToolPaths::default(),
        std::sync::Arc::new(SystemClock::default()),
    ))
}

/// Handle `aida config glyph ...` — the CLI surface over the glyph registry,
/// themes, and per-symbol override table (EPIC-45 phase 4). Pure ergonomics +
/// theme presets + a format-preserving TOML writer on top of the tested
/// resolution layer in [`crate::glyphs`] / [`crate::glyph_config`]. Adds NO new
/// resolution logic.
// trace:STORY-633 | ai:claude
pub(crate) fn handle_config_glyph(cmd: &GlyphCommand) -> Result<()> {
    use crate::glyph_config::{self, Scope};
    use crate::glyphs::{self, Glyph};

    let project_root = find_project_root().ok();

    match cmd {
        // List every glyph with its currently-resolved rendering + the unicode
        // registry default — the missing discoverability surface.
        GlyphCommand::List => {
            println!("{}", "Glyphs (name | current | unicode default)".bold());
            println!(
                "  Resolution: [glyphs] override > [ui] theme > [ui] glyphs profile > default"
            );
            if let Some(theme) = glyphs::active_theme(project_root.as_deref()) {
                println!("  Active theme: {}", theme.name.cyan());
            }
            println!();
            for g in Glyph::ALL {
                let current = glyphs::resolve_with_theme(g, project_root.as_deref());
                let default = g.unicode();
                let changed = current != default;
                let marker = if changed {
                    " *".yellow().to_string()
                } else {
                    String::new()
                };
                println!(
                    "  {:<14} {:<8} {}{}",
                    g.name().cyan(),
                    current,
                    default.dimmed(),
                    marker
                );
            }
            println!();
            println!(
                "  {} = differs from the unicode default. Customize: `aida config glyph set <name> <value>` or `aida config glyph theme <name>`.",
                "*".yellow()
            );
        }

        // Theme: no NAME (or `list`) → list embedded themes with a preview row.
        // A NAME → apply that theme (writing a reference, or --expand the bundle).
        GlyphCommand::Theme { name, expand, user } => {
            let list_mode = matches!(name.as_deref(), None | Some("list"));
            if list_mode {
                println!("{}", "Available glyph themes:".bold());
                println!();
                // Implicit default first.
                println!(
                    "  {:<12} {}",
                    "unicode".cyan(),
                    "Default — full emoji/unicode (no theme set).".dimmed()
                );
                for t in glyphs::THEMES {
                    // One-line preview: a handful of representative glyphs as
                    // this theme would render them.
                    let preview: String = [
                        Glyph::Check,
                        Glyph::Cross,
                        Glyph::Arrow,
                        Glyph::Done,
                        Glyph::Robot,
                    ]
                    .iter()
                    .map(|g| t.render(*g))
                    .collect::<Vec<_>>()
                    .join(" ");
                    println!("  {:<12} {}", t.name.cyan(), preview);
                    println!("  {:<12} {}", "", t.description.dimmed());
                }
                println!();
                println!(
                    "  Apply: `aida config glyph theme <name>` (add `--expand` to materialize into [glyphs])."
                );
                return Ok(());
            }

            let raw = name.as_deref().unwrap();
            let scope = if *user { Scope::User } else { Scope::Project };

            // "unicode" = clear any theme (return to the implicit default).
            if raw.eq_ignore_ascii_case("unicode") {
                let path = glyph_config::config_path_for(scope, &capture_glyph_exec(scope)?)?;
                // Clearing = unset the [ui] theme key by setting nothing; we
                // model it via expand-free path: just drop the reference.
                clear_theme_reference(&path)?;
                println!(
                    "{} cleared theme → unicode default ({})",
                    crate::glyph(crate::glyphs::Glyph::Check).green(),
                    scope_label(scope, &path)
                );
                return Ok(());
            }

            let theme = glyphs::theme_by_name(raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown theme `{}` — valid themes: {} (and `unicode` to reset)",
                    raw,
                    glyphs::valid_theme_names()
                )
            })?;

            let path = glyph_config::config_path_for(scope, &capture_glyph_exec(scope)?)?;
            if *expand {
                let base = match theme.base {
                    glyphs::GlyphProfile::Unicode => "unicode",
                    glyphs::GlyphProfile::Ascii => "ascii",
                };
                let bundle: Vec<(&str, &str)> =
                    theme.bundle.iter().map(|(g, s)| (g.name(), *s)).collect();
                glyph_config::expand_theme(&path, base, &bundle)?;
                println!(
                    "{} expanded theme `{}` into [glyphs] ({})",
                    crate::glyph(crate::glyphs::Glyph::Check).green(),
                    theme.name,
                    scope_label(scope, &path)
                );
            } else {
                glyph_config::set_theme(&path, theme.name)?;
                println!(
                    "{} theme = {} ({})",
                    crate::glyph(crate::glyphs::Glyph::Check).green(),
                    theme.name.cyan(),
                    scope_label(scope, &path)
                );
            }
        }

        GlyphCommand::Set { name, value, user } => {
            let glyph = Glyph::from_name(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown glyph `{}` — valid names: {}",
                    name,
                    valid_glyph_names()
                )
            })?;
            let scope = if *user { Scope::User } else { Scope::Project };
            let path = glyph_config::config_path_for(scope, &capture_glyph_exec(scope)?)?;
            glyph_config::set_override(&path, glyph.name(), value)?;
            println!(
                "{} {} = {} ({})",
                crate::glyph(crate::glyphs::Glyph::Check).green(),
                glyph.name().cyan(),
                value,
                scope_label(scope, &path)
            );
        }

        GlyphCommand::Unset { name, user } => {
            let glyph = Glyph::from_name(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown glyph `{}` — valid names: {}",
                    name,
                    valid_glyph_names()
                )
            })?;
            let scope = if *user { Scope::User } else { Scope::Project };
            let path = glyph_config::config_path_for(scope, &capture_glyph_exec(scope)?)?;
            let removed = glyph_config::unset_override(&path, glyph.name())?;
            if removed {
                println!(
                    "{} unset {} ({})",
                    crate::glyph(crate::glyphs::Glyph::Check).green(),
                    glyph.name().cyan(),
                    scope_label(scope, &path)
                );
            } else {
                println!(
                    "{} no override for {} ({})",
                    "·".dimmed(),
                    glyph.name(),
                    scope_label(scope, &path)
                );
            }
        }

        GlyphCommand::Reset { user } => {
            let scope = if *user { Scope::User } else { Scope::Project };
            let path = glyph_config::config_path_for(scope, &capture_glyph_exec(scope)?)?;
            let removed = glyph_config::reset_overrides(&path)?;
            if removed {
                println!(
                    "{} cleared all glyph overrides ({})",
                    crate::glyph(crate::glyphs::Glyph::Check).green(),
                    scope_label(scope, &path)
                );
            } else {
                println!(
                    "{} no glyph overrides to clear ({})",
                    "·".dimmed(),
                    scope_label(scope, &path)
                );
            }
        }
    }
    Ok(())
}

/// Drop the `[ui] theme` key, preserving the rest of the file. Used by
/// `aida config glyph theme unicode` to return to the implicit default.
// trace:STORY-633 | ai:claude
pub(crate) fn clear_theme_reference(path: &std::path::Path) -> Result<()> {
    use toml_edit::DocumentMut;
    let body = match std::fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut doc: DocumentMut = body.parse()?;
    if let Some(ui) = doc.get_mut("ui").and_then(|i| i.as_table_mut()) {
        ui.remove("theme");
    }
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(path, doc.to_string())?;
    Ok(())
}

/// The comma-separated valid glyph names, for `set`/`unset` error messages.
// trace:STORY-633 | ai:claude
fn valid_glyph_names() -> String {
    crate::glyphs::Glyph::ALL
        .iter()
        .map(|g| g.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A short "(scope: path)" suffix for glyph-command confirmations.
// trace:STORY-633 | ai:claude
fn scope_label(scope: crate::glyph_config::Scope, path: &std::path::Path) -> String {
    let which = match scope {
        crate::glyph_config::Scope::Project => "project",
        crate::glyph_config::Scope::User => "user",
    };
    format!("{}: {}", which, path.display())
}

/// Handle `aida config user` — show or update `~/.aida/preferences.toml`.
// trace:STORY-44 | ai:claude
pub(crate) fn handle_config_user(
    node_id: Option<&str>,
    email: Option<&str>,
    emit_toml: bool,
) -> Result<()> {
    let mut prefs = aida_core::UserPreferences::load()?;
    let mut changed = false;

    if let Some(id) = node_id {
        if id.is_empty() {
            if prefs.preferred_node_id.is_some() {
                prefs.preferred_node_id = None;
                changed = true;
            }
        } else {
            aida_core::node::validate_node_id(id)
                .map_err(|m| anyhow::anyhow!("invalid node id: {}", m))?;
            if prefs.preferred_node_id.as_deref() != Some(id) {
                prefs.preferred_node_id = Some(id.to_string());
                changed = true;
            }
        }
    }

    if let Some(em) = email {
        if em.is_empty() {
            if prefs.email.is_some() {
                prefs.email = None;
                changed = true;
            }
        } else if prefs.email.as_deref() != Some(em) {
            prefs.email = Some(em.to_string());
            changed = true;
        }
    }

    if changed {
        let path = prefs.save()?;
        println!("{} Saved preferences to {}", "".green(), path.display());
    }

    if emit_toml {
        print!("{}", toml::to_string_pretty(&prefs).unwrap_or_default());
        return Ok(());
    }

    let path_display = aida_core::UserPreferences::path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<unknown home dir>".to_string());
    println!("User preferences ({})", path_display);
    if prefs.is_empty() {
        println!("  (no preferences set — try `aida config user --node-id JM`)");
    } else {
        println!(
            "  preferred_node_id: {}",
            prefs.preferred_node_id.as_deref().unwrap_or("(unset)")
        );
        println!(
            "  email:             {}",
            prefs.email.as_deref().unwrap_or("(unset)")
        );
    }
    Ok(())
}

/// BUG-533: `aida config show` effective-policy renderer helpers.
#[cfg(test)]
mod bug_533_config_show_tests {
    use super::*;

    // trace:TASK-HOME-2140 | ai:codex
    #[test]
    fn train_ci_config_show_uses_trusted_default_branch() {
        const FIXTURE: &str = "AIDA_TEST_TRAIN_CI_SHOW_ROOT";
        if let Some(root) = aida_core::exec_context::Environment::capture().get(FIXTURE) {
            let storage = Storage::new(std::path::PathBuf::from(root).join("requirements.yaml"));
            handle_config_command(&ConfigCommand::Show { section: None }, &storage).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let output = crate::test_git::git_command()
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@localhost",
                ])
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        git(&["init", "-qb", "main"]);
        std::fs::create_dir(root.join(".aida")).unwrap();
        let config = root.join(".aida/config.toml");
        let name = module_path!().split_once("::").unwrap().1;
        for (trusted, expected) in [
            ("skip-identical", "skip-identical"),
            ("bogus", "always (default; the value set is not valid)"),
        ] {
            std::fs::write(&config, format!("[landing]\ntrain_ci = {trusted:?}\n")).unwrap();
            git(&["add", "-f", ".aida/config.toml"]);
            git(&["commit", "-qm", "trusted landing config"]);
            git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
            std::fs::write(&config, "[landing]\ntrain_ci = \"skip-disjoint\"\n").unwrap();
            git(&["commit", "-qam", "conflicting checkout config"]);
            let output = std::process::Command::new(crate::test_exec::current_test_runner())
                .args([
                    "--nocapture",
                    "--exact",
                    &format!("{name}::train_ci_config_show_uses_trusted_default_branch"),
                ])
                .current_dir(root)
                .env(FIXTURE, root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = strip_ansi_color(&String::from_utf8_lossy(&output.stdout));
            assert!(
                stdout.contains(&format!("train_ci: {expected}  ")),
                "{stdout}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr
                    .lines()
                    .any(|line| line.contains("warning: `[landing] train_ci`")
                        && line.contains("using `always`")),
                trusted == "bogus",
                "{stderr}"
            );
        }
    }

    #[test]
    fn config_lookup_finds_nested_key() {
        let cfg: toml::Value = "[telemetry]\nenabled = false\n".parse().unwrap();
        let v = config_lookup(Some(&cfg), "telemetry", "enabled").and_then(|v| v.as_bool());
        assert_eq!(v, Some(false));
    }

    #[test]
    fn config_lookup_absent_section_is_none() {
        let cfg: toml::Value = "[other]\nx = 1\n".parse().unwrap();
        assert!(config_lookup(Some(&cfg), "telemetry", "enabled").is_none());
        assert!(config_lookup(None, "telemetry", "enabled").is_none());
    }

    #[test]
    fn read_project_config_value_missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_project_config_value(dir.path()).is_none());
    }

    #[test]
    fn read_project_config_value_parses_existing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[archive]\nauto_after_days = 30\n",
        )
        .unwrap();
        let cfg = read_project_config_value(dir.path()).unwrap();
        let days =
            config_lookup(Some(&cfg), "archive", "auto_after_days").and_then(|v| v.as_integer());
        assert_eq!(days, Some(30));
    }

    #[test]
    fn policy_source_labels_distinct() {
        // Labels carry ANSI color codes; assert the underlying text differs so
        // a default never reads the same as an env override.
        assert_ne!(
            PolicySource::Default.label(),
            PolicySource::ProjectConfig.label()
        );
        assert_ne!(
            PolicySource::ProjectConfig.label(),
            PolicySource::GlobalAgents.label()
        );
        assert!(PolicySource::Env("AIDA_TELEMETRY")
            .label()
            .contains("AIDA_TELEMETRY"));
    }

    // STORY-671 / TASK-793 anti-drift tests: `CONFIG_KNOBS` is the single source
    // of truth. `config show` (via policy_registry), `config menu` (default +
    // explanation + EditKind), and `config edit` validation all derive from it.
    // These assert the live-rendered registry stays in lockstep with the
    // declared knob table, so a knob added in code without a declaration — or a
    // declaration with no resolver — fails CI instead of silently vanishing (the
    // exact failure that produced BUG-533). trace:STORY-671 trace:TASK-793

    // trace:BUG-2486 | ai:codex
    #[test]
    fn bug_2486_minimum_grant_visible_and_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::vendors::codex_auth_hints::MIN_GRANT_KEY;
        let spec = config_knob_spec("contained", key).unwrap();
        assert_eq!(spec.default, "1800");
        assert!(config_knob_readonly_reason("contained", key).is_some());
        for expected in ["1800", "600"] {
            if expected == "600" {
                std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
                std::fs::write(
                    dir.path().join(".aida/config.toml"),
                    format!("[contained]\n{key} = 600\n"),
                )
                .unwrap();
            }
            let sections = policy_registry(dir.path());
            let row = sections
                .iter()
                .find(|s| s.section == "contained")
                .unwrap()
                .rows
                .iter()
                .find(|r| r.key == key)
                .unwrap();
            assert_eq!(row.value, expected);
            if expected == "600" {
                assert!(matches!(row.source, PolicySource::ProjectConfig));
            } else {
                assert!(matches!(row.source, PolicySource::Default));
            }
        }
    }

    /// Every section a [`KnobSpec`] declares must be emitted by
    /// `policy_registry` — i.e. `aida config show` renders a live row for every
    /// declared section. A new section declared in `CONFIG_KNOBS` but with no
    /// resolution branch in the registry trips here.
    #[test]
    fn policy_registry_covers_known_sections() {
        let dir = tempfile::tempdir().unwrap();
        let rendered: std::collections::HashSet<&'static str> = policy_registry(dir.path())
            .iter()
            .map(|s| s.section)
            .collect();
        for section in known_config_sections() {
            assert!(
                rendered.contains(section),
                "config section `[{section}]` is declared in CONFIG_KNOBS but \
                 `policy_registry` does not emit it — add its resolution branch so \
                 `aida config show` renders it (anti-drift, STORY-671)"
            );
        }
    }

    /// The reverse guard: every section the registry emits must be declared in
    /// `CONFIG_KNOBS` (no stray/typo'd section name) AND the two section sets
    /// must be the same size, so neither can quietly drift out of sync. This is
    /// the true auto-discovery: a `[section]` resolved in `policy_registry` with
    /// no `KnobSpec` declaration fails CI.
    // `aida config` lists the reviewer stale-base policy with its three
    // values, and shows the configured one. trace:STORY-2821 | ai:claude
    #[test]
    fn story2821_config_lists_the_stale_base_policy_and_its_values() {
        let spec = config_knob_spec("review", "stale_base").expect("declared knob");
        assert_eq!(spec.default, "refuse-on-overlap");
        let EditSafety::Enum { allowed } = spec.edit else {
            panic!("the policy is an enum knob")
        };
        assert_eq!(allowed, ["refuse-on-overlap", "refuse-on-conflict", "warn"]);
        for value in allowed {
            assert!(spec.doc.contains(value), "doc names {value}");
        }
        let row = |root: &std::path::Path| {
            policy_registry(root)
                .into_iter()
                .find(|s| s.section == "review")
                .and_then(|s| s.rows.into_iter().find(|r| r.key == "stale_base"))
                .map(|r| (r.value, matches!(r.source, PolicySource::ProjectConfig)))
                .expect("`config show` renders the row")
        };
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(row(dir.path()), ("refuse-on-overlap".to_string(), false));
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        let config = dir.path().join(".aida").join("config.toml");
        std::fs::write(&config, "[review]\nstale_base = \"warn\"\n").unwrap();
        assert_eq!(row(dir.path()), ("warn".to_string(), true));
        std::fs::write(&config, "[review]\nstale_base = \"never\"\n").unwrap();
        let (value, _) = row(dir.path());
        assert!(
            value.starts_with("invalid") && value.contains("refuse-on-conflict"),
            "{value}"
        );
    }

    // trace:STORY-4485 | ai:claude
    #[test]
    fn story_4485_config_show_lists_the_default_delegations_of_every_seat() {
        let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let rows = || {
            let section = policy_registry(dir.path()).into_iter();
            let mut found = section.filter(|s| s.section == "seat.default_delegations");
            let rows = found.next().expect("the section is shown").rows.into_iter();
            rows.map(|r| format!("{} = {} ({:?})", r.key, r.value, r.source))
                .collect::<Vec<_>>()
        };
        let own = |seat: &str| format!("{seat} = {seat} (Default)");
        let mut want =
            vec!["advisor = advisor, implementer, integrator, reviewer (Default)".into()];
        want.extend(["product", "implementer", "integrator", "reviewer"].map(own));
        assert_eq!(rows(), want);
        let entry = |root: &std::path::Path, line: &str| {
            std::fs::create_dir_all(root.join(".aida")).unwrap();
            let body = format!("[seat.default_delegations]\n{line}\n");
            std::fs::write(root.join(".aida/config.toml"), body).unwrap();
        };
        entry(home.path(), "product = []");
        entry(dir.path(), "implementer = [\"reviewer\"]");
        want[1] = "product = (none) (GlobalConfig)".into();
        want[2] = "implementer = (none) (ProjectConfig)".into();
        assert_eq!(rows(), want);
    }

    #[cfg(feature = "tui")]
    #[test]
    fn story_4485_the_menu_shows_each_seats_own_built_in_default() {
        // trace:STORY-4485 | ai:claude
        let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let items = || build_config_menu_items(dir.path()).into_iter();
        let rows = || {
            let rows = items().filter(|i| i.section == "seat.default_delegations");
            rows.map(|i| format!("{}: {} / {} ({})", i.name, i.value, i.default, i.scope))
                .collect::<Vec<_>>()
        };
        let own = |seat: &str| format!("{seat}: {seat} / {seat} (default)");
        let four = "advisor, implementer, integrator, reviewer";
        let mut want = vec![format!("advisor: {four} / {four} (default)")];
        want.extend(["product", "implementer", "integrator", "reviewer"].map(own));
        assert_eq!(rows(), want);
        std::fs::create_dir_all(home.path().join(".aida")).unwrap();
        let body = "[seat.default_delegations]\nproduct = []\n";
        std::fs::write(home.path().join(".aida/config.toml"), body).unwrap();
        want[1] = "product: (none) / product (~/.aida/config.toml)".into();
        assert_eq!(rows(), want);
        let inline = items().find(|i| i.name == "inline_grant_max_hours");
        let registry = config_knob_spec("seat", "inline_grant_max_hours").unwrap();
        assert_eq!(inline.unwrap().default, registry.default);
    }

    #[test]
    fn policy_registry_emits_only_known_sections() {
        let dir = tempfile::tempdir().unwrap();
        let sections = policy_registry(dir.path());
        let known: std::collections::HashSet<&'static str> =
            known_config_sections().into_iter().collect();
        for s in &sections {
            assert!(
                known.contains(s.section),
                "`policy_registry` emits section `[{}]` which is not declared in \
                 CONFIG_KNOBS — add a KnobSpec for it (anti-drift, STORY-671)",
                s.section
            );
        }
        // Each registered section appears exactly once and the counts match, so
        // neither set can carry an entry the other lacks.
        assert_eq!(
            sections.len(),
            known.len(),
            "policy_registry section count != CONFIG_KNOBS section count — \
             the registry and the declared knob table have diverged (STORY-671)"
        );
    }

    /// Every emitted section must carry at least one knob row — an empty section
    /// header in `config show` is a bug (the renderer would print a bare
    /// `[section]` with nothing under it).
    // trace:TASK-793
    #[test]
    fn policy_registry_sections_have_rows() {
        let dir = tempfile::tempdir().unwrap();
        for s in policy_registry(dir.path()) {
            assert!(
                !s.rows.is_empty(),
                "config section `[{}]` rendered no knob rows",
                s.section
            );
        }
    }

    /// Per-knob anti-drift (STORY-671): every concrete row `policy_registry`
    /// renders must resolve to a `KnobSpec` declaration — directly or via the
    /// section wildcard. A knob rendered in `config show` (and therefore offered
    /// in `config menu`) with no declaration would carry no doc/default/edit
    /// metadata, which is exactly the per-knob drift STORY-671 closes.
    #[test]
    fn every_rendered_knob_has_a_declaration() {
        let dir = tempfile::tempdir().unwrap();
        for s in policy_registry(dir.path()) {
            for row in &s.rows {
                assert!(
                    config_knob_spec(s.section, row.key).is_some(),
                    "config knob `[{}] {}` is rendered by policy_registry but has \
                     no KnobSpec declaration — declare it in CONFIG_KNOBS so its \
                     doc/default/edit-kind are not generic placeholders (STORY-671)",
                    s.section,
                    row.key
                );
            }
        }
    }

    /// The formerly-drifted `[field_study] enabled` knob (SPIKE-67) must now
    /// appear in `aida config show` — regression guard for STORY-671 acceptance
    /// criterion 3. It was invisible before because it was never added to the
    /// old hand-maintained lists.
    // trace:STORY-671
    #[test]
    fn field_study_enabled_appears_in_config_show() {
        let dir = tempfile::tempdir().unwrap();
        let found = policy_registry(dir.path())
            .iter()
            .any(|s| s.section == "field_study" && s.rows.iter().any(|r| r.key == "enabled"));
        assert!(
            found,
            "`[field_study] enabled` is declared in CONFIG_KNOBS but not rendered \
             by policy_registry — the SPIKE-67 knob regressed back to invisible \
             (STORY-671 acceptance #3)"
        );
    }

    // trace:TASK-3171 | ai:codex
    #[test]
    fn agent_tuning_section_reports_seat_and_independent_env_override() {
        let env = aida_core::exec_context::Environment::from_pairs([
            ("AIDA_AGENT_MODEL".into(), " ".into()),
            ("AIDA_AGENT_EFFORT".into(), "high".into()),
        ]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".aida")).unwrap();
        std::fs::write(dir.path().join(".aida/config.toml"),
            "[agents.claude]\nmodel = 'base'\ntiers = ['base', 'review']\n[agents.claude.seats.reviewer]\nmodel = 'review'\neffort = 'low'").unwrap();
        let section = agent_tuning_section(dir.path(), &aida_core::vendors::PROFILES[0], &env);
        assert!(section.contains(
            "reviewer: model=review (.aida/config.toml), effort=high (AIDA_AGENT_EFFORT)"
        ));
        assert!(section.contains("implementer: model=base (.aida/config.toml)"));
        assert!(section.contains(r#"tiers: ["base", "review"]"#));
    }

    #[test]
    fn agents_enabled_profiles_appear_in_config_show() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[agents]\nenabled = [\"codex\"]\n",
        )
        .unwrap();
        let agents = policy_registry(dir.path())
            .into_iter()
            .find(|s| s.section == "agents")
            .expect("agents section");
        let value_for = |key: &str| {
            agents
                .rows
                .iter()
                .find(|r| r.key == key)
                .map(|r| r.value.as_str())
                .unwrap_or("")
                .to_string()
        };
        assert_eq!(value_for("claude"), "disabled");
        assert_eq!(value_for("codex"), "enabled");
        assert_eq!(value_for("antigravity"), "disabled");
    }

    // trace:TASK-3779 | ai:codex
    #[test]
    fn permission_summary_row_keeps_refusal_compact() {
        let dir = tempfile::tempdir().unwrap();
        let report = permission_posture_report(dir.path());
        let mut row = report.agents[0].clone();
        row.refused_under_containment = true;
        row.net_effect = "refused under containment: lengthy private diagnostic".into();
        let summary = permission_summary_row(&row);
        assert_eq!(summary.lines().count(), 1);
        assert!(summary.contains("refused"));
        assert!(summary.contains("launch blocked by containment policy"));
        assert!(!summary.contains("private diagnostic"));
        row.refused_under_containment = false;
        row.net_effect = "native sandbox".into();
        let summary = permission_summary_row(&row);
        assert!(summary.contains("configured"));
        assert!(summary.contains("native sandbox"));
    }

    #[test]
    fn permission_posture_flags_full_access_without_codex_sandbox_table() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(home.path().join(".aida")).unwrap();
        std::fs::write(
            home.path().join(".aida/agents.toml"),
            "[agents]\nbypass = true\n",
        )
        .unwrap();

        let report = permission_posture_report(dir.path());

        assert!(
            report
                .findings
                .iter()
                .any(|f| f.severity == "high" && f.id == "claude-full-access-no-sandbox"),
            "bypass without a Codex sandbox table must be called out loudly: {report:?}"
        );
    }

    #[test]
    fn permission_posture_flags_contained_without_codex_sandbox_table() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[contained]\nenable = true\n",
        )
        .unwrap();

        let report = permission_posture_report(dir.path());

        assert!(
            report.findings.iter().any(|f| {
                f.severity == "high" && f.id == "codex-contained-missing-codex-sandbox-table"
            }),
            "contained without [sandbox_workspace_write] must be flagged: {report:?}"
        );
    }

    // trace:BUG-1178 | ai:codex
    #[test]
    fn permission_posture_shows_claude_contained_per_launch_kind() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[contained]\nenable = true\n",
        )
        .unwrap();

        let report = permission_posture_report(dir.path());
        let claude = report
            .agents
            .iter()
            .find(|row| row.agent == "claude")
            .expect("claude row");

        assert_eq!(claude.tier, "contained");
        assert_eq!(claude.interactive_prompts, "native");
        assert_eq!(claude.headless_prompts, "no");
        assert!(!claude
            .interactive_flags
            .windows(2)
            .any(|w| w[0] == "--permission-mode" && w[1] == "dontAsk"));
        assert!(claude
            .headless_flags
            .windows(2)
            .any(|w| w[0] == "--permission-mode" && w[1] == "dontAsk"));
    }

    // trace:STORY-4487 | ai:claude
    #[test]
    fn permission_posture_lists_role_containment() {
        use crate::agent_config::RoleContainment;
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::create_dir_all(home.path().join(".aida")).unwrap();
        let write = |root: &std::path::Path, body: &str| {
            std::fs::write(root.join(".aida/agents.toml"), body).unwrap()
        };
        let empty = serde_json::to_value(permission_posture_show_report(dir.path())).unwrap();
        assert_eq!(empty["roles"], serde_json::json!([]));
        assert!(empty.get("roles_error").is_none());
        let row = |role: &str, user, project, uncontained| RoleContainment {
            role: role.into(),
            user,
            project,
            uncontained,
        };
        write(home.path(), "[agents.roles.advisor]\ncontained = false\n[agents.roles.implementer]\ncontained = true\n[agents.roles.product]\ncontained = false\n");
        write(dir.path(), "[agents.roles.product]\ncontained = true\n[agents.roles.reviewer]\ncontained = false\n");
        let report = permission_posture_show_report(dir.path());
        assert_eq!(report.roles_error, None);
        assert_eq!(
            report.roles,
            vec![
                row("advisor", Some(false), None, true),
                row("implementer", Some(true), None, false),
                row("product", Some(false), Some(true), false),
                row("reviewer", None, Some(false), false),
            ]
        );
        assert_eq!(role_effect(&report.roles[1]), "follows the general setting");
        assert!(role_effect(&report.roles[2]).contains("project `true` overrides it"));
        assert!(role_effect(&report.roles[3]).contains("ignored"));
        write(home.path(), "[agents.roles.both]\ncontained = false\n[agents.roles.\"e\\u001b]0;x\\u0007\"]\ncontained = false\n");
        write(dir.path(), "[agents.roles.both]\ncontained = false\n");
        let report = permission_posture_show_report(dir.path());
        assert!(role_effect(&report.roles[0]).ends_with("the project's `false` is ignored"));
        let raw = |r: &PermissionPostureReport, s| role_lines(r).join("\n").contains(s);
        assert!(!raw(&report, "e\u{1b}") && raw(&report, r"e\u{1b}]0;x"));
        let bad = "[agents.roles.\"p\\u001b\"]\ncontained = \"no\"\n";
        write(dir.path(), bad);
        let report = permission_posture_show_report(dir.path());
        assert!(!raw(&report, "p\u{1b}") && raw(&report, r"p\u{1b}"));
        assert!(report
            .roles_error
            .as_deref()
            .is_some_and(|e| e.contains("must be a boolean")));
        assert_eq!(report.agents.len(), 3);
    }

    // Main checkout without `.aida/config.toml`: a launch, so the list, reads `linked`.
    // trace:STORY-4487 | ai:claude
    #[test]
    fn permission_posture_roles_come_from_the_launch_root() {
        let (repo, home) = (
            crate::test_git::submodule::repo(),
            tempfile::tempdir().unwrap(),
        );
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let linked = home.path().join("linked");
        let git = |args: &[&str]| crate::test_git::submodule::git(repo.path(), args);
        git(&["worktree", "add", "-q", linked.to_str().unwrap()]);
        for dir in [linked.join(".aida"), home.path().join(".aida")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let role = |contained| format!("[agents.roles.advisor]\ncontained = {contained}\n");
        std::fs::write(linked.join(".aida/config.toml"), "").unwrap();
        std::fs::write(linked.join(".aida/agents.toml"), role(true)).unwrap();
        std::fs::write(home.path().join(".aida/agents.toml"), role(false)).unwrap();
        let report = permission_posture_show_report(&linked);
        let one_contained = matches!(report.roles.as_slice(), [r] if !r.uncontained);
        assert!(one_contained, "{report:?}");
    }

    #[test]
    fn permission_posture_accepts_codex_workspace_sandbox_table() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[contained]\nenable = true\n",
        )
        .unwrap();
        std::fs::write(
            home.path().join(".codex/config.toml"),
            "sandbox_mode = \"workspace-write\"\n\
             approval_policy = \"on-request\"\n\
             [sandbox_workspace_write]\n\
             network_access = true\n\
             writable_roots = [\"/tmp/cache\"]\n",
        )
        .unwrap();

        let report = permission_posture_report(dir.path());

        assert!(
            report.findings.is_empty(),
            "workspace-write table satisfies contained diagnostics: {report:?}"
        );
        let codex = report
            .agents
            .iter()
            .find(|row| row.agent == "codex")
            .expect("codex row");
        assert_eq!(codex.network, "true (~/.codex/config.toml)");
        assert_eq!(codex.writable_roots, vec!["/tmp/cache".to_string()]);
    }

    fn codex_row(report: &PermissionPostureReport) -> &PermissionPostureRow {
        report
            .agents
            .iter()
            .find(|row| row.agent == "codex")
            .expect("codex row")
    }

    // Both flag spellings × every sandbox mode classify by value.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    #[test]
    fn permission_posture_classifies_codex_sandbox_flag_by_value_in_both_forms() {
        for (mode, tier, sandboxed) in [
            ("danger-full-access", "bypass", "no"),
            ("workspace-write", "contained", "yes"),
            ("read-only", "contained", "yes"),
        ] {
            for flags in [
                format!("[\"--sandbox\", \"{mode}\", \"--ask-for-approval\", \"never\"]"),
                format!("[\"--sandbox={mode}\", \"--ask-for-approval=never\"]"),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let home = tempfile::tempdir().unwrap();
                let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
                std::fs::create_dir_all(home.path().join(".aida")).unwrap();
                std::fs::create_dir_all(home.path().join(".codex")).unwrap();
                std::fs::write(
                    home.path().join(".aida/agents.toml"),
                    format!("[agents.codex]\ndefault_flags = {flags}\n"),
                )
                .unwrap();
                std::fs::write(
                    home.path().join(".codex/config.toml"),
                    "sandbox_mode = \"workspace-write\"\n[sandbox_workspace_write]\nnetwork_access = true\n",
                )
                .unwrap();

                let report = permission_posture_report(dir.path());
                let codex = codex_row(&report);

                assert_eq!(codex.tier, tier, "{flags}: {codex:?}");
                assert_eq!(codex.sandboxed, sandboxed, "{flags}: {codex:?}");
                assert_eq!(codex.prompts, "no", "{flags}: {codex:?}");
                assert_eq!(
                    codex.sandbox_source,
                    format!("default_flags {mode} (~/.aida/agents.toml)"),
                    "the flag beats sandbox_mode: {codex:?}"
                );
                let widened = codex.findings.iter().any(|f| {
                    f.severity == "high" && f.id == "codex-sandbox-overridden-by-default-flags"
                });
                assert_eq!(
                    widened,
                    mode == "danger-full-access",
                    "{flags}: only a flag wider than sandbox_mode is a finding: {codex:?}"
                );
            }
        }
    }

    // The observed case: user agents.toml is workspace-write, the untracked
    // project agents.toml overrides it with full access.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    #[test]
    fn permission_posture_project_full_access_flags_override_user_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(home.path().join(".aida")).unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            home.path().join(".aida/agents.toml"),
            "[agents.codex]\ndefault_flags = [\"--sandbox\", \"workspace-write\", \"--ask-for-approval\", \"never\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".aida/agents.toml"),
            "[agents.codex]\ndefault_flags = [\"--ask-for-approval=never\", \"--sandbox=danger-full-access\"]\n",
        )
        .unwrap();
        std::fs::write(
            home.path().join(".codex/config.toml"),
            "sandbox_mode = \"workspace-write\"\n[sandbox_workspace_write]\nnetwork_access = true\n",
        )
        .unwrap();

        let report = permission_posture_report(dir.path());
        let codex = codex_row(&report);

        assert_eq!(codex.tier, "bypass", "{codex:?}");
        assert_eq!(codex.sandboxed, "no", "{codex:?}");
        assert_eq!(codex.flags_source, ".aida/agents.toml");
        assert_eq!(
            codex.sandbox_source,
            "default_flags danger-full-access (.aida/agents.toml)"
        );
        let doctor = scan_permission_posture_findings(dir.path());
        assert!(
            doctor
                .iter()
                .any(|f| f.id == "codex-sandbox-overridden-by-default-flags"),
            "doctor's permission-posture category must report the widening: {doctor:?}"
        );
    }

    // trace:BUG-2513 | ai:codex
    #[test]
    fn bug_2513_init_native_requires_consent_and_preserves_policy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".aida/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original =
            "# retain comment\n[contained]\nenable = true\n[contained.vendors]\nclaude = 'aida'\n";
        std::fs::write(&path, original).unwrap();
        for (selected, interactive) in [(false, true), (true, false)] {
            assert!(
                !offer_init_codex_native(root.path(), selected, interactive, || panic!(
                    "must not prompt"
                ))
                .unwrap()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
        assert!(!offer_init_codex_native(root.path(), true, true, || Ok(false)).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(offer_init_codex_native(root.path(), true, true, || Ok(true)).unwrap());
        let written = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&written).unwrap();
        assert_eq!(
            parsed["contained"]["vendors"]["codex"].as_str(),
            Some("native")
        );
        assert_eq!(
            parsed["contained"]["vendors"]["claude"].as_str(),
            Some("aida")
        );
        assert!(written.starts_with("# retain comment"));
        for policy in ["native", "aida", "invalid"] {
            let body = format!("[contained.vendors]\ncodex = '{policy}'\n");
            std::fs::write(&path, &body).unwrap();
            assert!(!offer_init_codex_native(root.path(), true, true, || panic!(
                "existing policy"
            ))
            .unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
    }

    // trace:BUG-2513 | ai:codex
    #[test]
    fn bug_2513_init_native_preserves_inline_tables_and_refuses_malformed_policy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".aida/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[contained]\nvendors = { claude = 'aida' }\n").unwrap();
        assert!(offer_init_codex_native(root.path(), true, true, || Ok(true)).unwrap());
        let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            parsed["contained"]["vendors"]["claude"].as_str(),
            Some("aida")
        );
        assert_eq!(
            parsed["contained"]["vendors"]["codex"].as_str(),
            Some("native")
        );
        for body in [
            "contained = false\n",
            "[contained]\nvendors = 'invalid'\n",
            "[contained\n",
        ] {
            std::fs::write(&path, body).unwrap();
            assert!(
                offer_init_codex_native(root.path(), true, true, || panic!("invalid policy"))
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
    }

    // trace:BUG-b6b1278890774ef993d2ebc327862470-028 | ai:claude
    #[test]
    fn permission_posture_marks_uncontainable_vendors_refused_under_containment() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        std::fs::create_dir_all(home.path().join(".aida")).unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            home.path().join(".aida/agents.toml"),
            "[agents]\ncontained = true\n[agents.codex]\ndefault_flags = [\"--sandbox=danger-full-access\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".aida/config.toml"),
            "[agents]\nvendor = \"codex\"\n",
        )
        .unwrap();

        let report = permission_posture_report(dir.path());
        let row = |agent: &str| report.agents.iter().find(|r| r.agent == agent).unwrap();

        assert!(!row("claude").refused_under_containment);
        // trace:BUG-2513 | ai:codex
        assert!(row("claude").launch_readiness.starts_with("ready:"));
        assert!(row("claude").launch_fix.is_none());
        assert!(row("codex")
            .launch_fix
            .as_deref()
            .unwrap()
            .contains("aida init --agent codex"));
        assert!(
            serde_json::to_value(row("codex")).unwrap()["launch_readiness"]
                .as_str()
                .unwrap()
                .starts_with("refused:")
        );
        for agent in ["codex", "antigravity"] {
            assert!(row(agent).refused_under_containment, "{:?}", row(agent));
            assert_eq!(row(agent).sandboxed, "refused");
            assert!(row(agent).launch_readiness.starts_with("refused:"));
            assert!(row(agent)
                .net_effect
                .starts_with("refused under containment"));
        }
        assert!(
            report.findings.iter().any(|f| f.severity == "high"
                && f.id == "default-headless-vendor-refused-under-containment"
                && f.agent == "codex"),
            "a codex default vendor cannot drain while contained: {report:?}"
        );
        let doctor = scan_permission_posture_findings(dir.path());
        let vendor = doctor
            .iter()
            .find(|f| f.id == "default-headless-vendor-refused-under-containment")
            .expect("doctor reports the refused default vendor");
        assert!(
            !vendor.safe_heal,
            "contained posture cannot fix the vendor: {vendor:?}"
        );
    }

    // trace:STORY-1128 | ai:codex
    #[test]
    fn permissions_set_contained_is_parseable_idempotent_and_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".aida/agents.toml"),
            "[agents]\nclaude = true\n[agents.antigravity]\ndefault_flags = []\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".codex/config.toml"),
            "model = \"gpt-5\"\n[mcp_servers.aida]\ncommand = \"aida\"\n",
        )
        .unwrap();

        let first = apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
        )
        .unwrap();
        let agents_once = std::fs::read_to_string(dir.path().join(".aida/agents.toml")).unwrap();
        let codex_once = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
        )
        .unwrap();

        assert_eq!(
            agents_once,
            std::fs::read_to_string(dir.path().join(".aida/agents.toml")).unwrap()
        );
        assert_eq!(
            codex_once,
            std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap()
        );
        toml::from_str::<toml::Value>(&agents_once).unwrap();
        let parsed_codex: toml::Value = toml::from_str(&codex_once).unwrap();
        // trace:TASK-b6b1278890774ef993d2ebc327862470-729 | ai:codex
        assert_eq!(
            parsed_codex["sandbox_workspace_write"]["writable_roots"]
                .as_array()
                .unwrap(),
            &Vec::<toml::Value>::new()
        );
        assert_eq!(
            parsed_codex.get("sandbox_mode").and_then(|v| v.as_str()),
            Some("workspace-write")
        );
        assert_eq!(
            parsed_codex
                .get("sandbox_workspace_write")
                .and_then(|v| v.get("network_access"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert!(dir.path().join(".aida/agents.toml.bak").exists());
        assert!(dir.path().join(".codex/config.toml.bak").exists());
        assert_eq!(first.edited_paths.len(), 2);
        assert_eq!(first.backup_paths.len(), 2);
    }

    // trace:TASK-b6b1278890774ef993d2ebc327862470-729 | ai:codex
    #[test]
    fn permissions_set_contained_clears_legacy_codex_home_write_grants_in_both_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let legacy = "sandbox_mode = \"workspace-write\"\napproval_policy = \"never\"\n\
                      model = \"gpt-5\"\n\
                      [sandbox_workspace_write]\nnetwork_access = true\n\
                      writable_roots = [\"~/.cargo\", \"~/.rustup\", \"~/.aida\"]\n\
                      [mcp_servers.aida]\ncommand = \"aida\"\n";
        for (scope, base) in [
            (PermissionPostureScope::Local, dir.path()),
            (PermissionPostureScope::User, home.path()),
        ] {
            let config = base.join(".codex/config.toml");
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(&config, legacy).unwrap();

            apply_permission_posture(dir.path(), ConfigPermissionTier::Contained, scope).unwrap();

            let body = std::fs::read_to_string(&config).unwrap();
            let parsed: toml::Value = toml::from_str(&body).unwrap();
            assert!(parsed["sandbox_workspace_write"]["writable_roots"]
                .as_array()
                .unwrap()
                .is_empty());
            assert_eq!(parsed["sandbox_mode"].as_str(), Some("workspace-write"));
            assert_eq!(parsed["approval_policy"].as_str(), Some("never"));
            assert_eq!(
                parsed["sandbox_workspace_write"]["network_access"].as_bool(),
                Some(true)
            );
            assert_eq!(parsed["model"].as_str(), Some("gpt-5"));
            assert_eq!(
                parsed["mcp_servers"]["aida"]["command"].as_str(),
                Some("aida")
            );
            assert_eq!(
                std::fs::read_to_string(backup_path(&config)).unwrap(),
                legacy
            );

            apply_permission_posture(dir.path(), ConfigPermissionTier::Contained, scope).unwrap();
            assert_eq!(std::fs::read_to_string(&config).unwrap(), body);
        }
    }

    // trace:STORY-1128 | ai:codex
    #[test]
    fn permissions_set_scope_selects_local_or_user_paths() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());

        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
        )
        .unwrap();
        assert!(dir.path().join(".aida/agents.toml").exists());
        assert!(dir.path().join(".codex/config.toml").exists());
        assert!(!home.path().join(".aida/agents.toml").exists());

        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::User,
        )
        .unwrap();
        assert!(home.path().join(".aida/agents.toml").exists());
        assert!(home.path().join(".codex/config.toml").exists());
    }

    // trace:STORY-1128 | ai:codex
    #[test]
    fn permissions_set_codex_table_stays_below_top_level_scalars() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".codex/config.toml"),
            "sandbox_mode = \"danger-full-access\"\napproval_policy = \"on-request\"\nmodel = \"gpt-5\"\n[mcp_servers.aida]\ncommand = \"aida\"\n",
        )
        .unwrap();

        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
        )
        .unwrap();

        let body = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        let parsed: toml::Value = toml::from_str(&body).unwrap();
        assert_eq!(
            parsed.get("sandbox_mode").and_then(|v| v.as_str()),
            Some("workspace-write"),
            "root scalar must remain root, not under a table: {body}"
        );
        assert!(
            body.find("model = \"gpt-5\"").unwrap()
                < body.find("[sandbox_workspace_write]").unwrap(),
            "workspace table must not land above leading root scalars: {body}"
        );
    }

    // trace:STORY-1128 | ai:codex
    #[test]
    fn permissions_set_native_removes_injected_posture() {
        let dir = tempfile::tempdir().unwrap();
        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
        )
        .unwrap();
        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Native,
            PermissionPostureScope::Local,
        )
        .unwrap();

        let agents = std::fs::read_to_string(dir.path().join(".aida/agents.toml")).unwrap();
        let codex = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        assert!(!agents.contains("default_flags"), "{agents}");
        assert!(!agents.contains("contained"), "{agents}");
        assert!(!agents.contains("bypass"), "{agents}");
        assert!(!codex.contains("sandbox_mode"), "{codex}");
        assert!(!codex.contains("approval_policy"), "{codex}");
        assert!(!codex.contains("sandbox_workspace_write"), "{codex}");
    }

    // trace:STORY-1128 | ai:codex
    #[test]
    fn permissions_set_bypass_is_the_only_tier_with_codex_nuclear_flag() {
        let dir = tempfile::tempdir().unwrap();
        apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
        )
        .unwrap();
        let contained = std::fs::read_to_string(dir.path().join(".aida/agents.toml")).unwrap();
        assert!(
            !contained.contains("--dangerously-bypass-approvals-and-sandbox"),
            "{contained}"
        );

        let mut input = std::io::Cursor::new(b"yes\n".to_vec());
        let mut out = Vec::new();
        set_permission_posture_gated(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::Local,
            true,
            &mut input,
            &mut out,
        )
        .unwrap();
        let bypass = std::fs::read_to_string(dir.path().join(".aida/agents.toml")).unwrap();
        assert!(
            bypass.contains("--dangerously-bypass-approvals-and-sandbox"),
            "{bypass}"
        );
    }

    /// The doc table is now a view over the registry (STORY-671): a declared
    /// knob's `(doc, default)` come straight from its `KnobSpec`, never the
    /// generic fallback. Spot-checks the consolidation kept the framing.
    #[test]
    fn config_knob_doc_derives_from_registry() {
        // A declared knob returns its own doc + default, not the placeholder.
        let (doc, default) = config_knob_doc("telemetry", "enabled");
        assert!(doc.contains("telemetry"), "doc should describe telemetry");
        assert_eq!(default, "enabled");
        // The section wildcard covers a data-driven key.
        let (seats_doc, _) = config_knob_doc("seats", "anything_at_all");
        assert!(seats_doc.contains("seat"), "seats.* wildcard should apply");
        // An undeclared section falls back to the placeholder.
        let (fallback, _) = config_knob_doc("no_such_section", "no_such_key");
        assert_eq!(fallback, "(no description available)");
    }

    // trace:STORY-1131 | ai:codex
    #[test]
    fn mcp_registration_row_reflects_local_file_presence() {
        let dir = tempfile::tempdir().unwrap();
        let section = policy_registry(dir.path())
            .into_iter()
            .find(|s| s.section == "mcp")
            .expect("mcp section");
        let row = section
            .rows
            .iter()
            .find(|r| r.key == "aida_registered")
            .expect("aida_registered row");
        assert_eq!(row.value, "no");
        assert!(matches!(row.source, PolicySource::Default));

        add_local_aida_mcp_registration(dir.path()).unwrap();
        let section = policy_registry(dir.path())
            .into_iter()
            .find(|s| s.section == "mcp")
            .expect("mcp section");
        let row = section
            .rows
            .iter()
            .find(|r| r.key == "aida_registered")
            .expect("aida_registered row");
        assert!(row.value.starts_with("yes"), "{}", row.value);
        assert!(matches!(row.source, PolicySource::ProjectMcpJson));
    }

    // trace:STORY-1131 | ai:codex
    #[test]
    fn mcp_registration_remove_preserves_unrelated_servers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{
  "mcpServers": {
    "aida": { "command": "aida", "args": ["mcp-serve"] },
    "other": { "command": "other" }
  },
  "keep": true
}"#,
        )
        .unwrap();

        remove_local_aida_mcp_registration(dir.path()).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap())
                .unwrap();
        assert!(parsed["mcpServers"].get("aida").is_none(), "{parsed}");
        assert_eq!(parsed["mcpServers"]["other"]["command"], "other");
        assert_eq!(parsed["keep"], true);
    }
}

/// STORY-671: the menu/edit surfaces derive their editability from `CONFIG_KNOBS`
/// too — these guards live in a `tui`-gated module so they compile only with the
/// editor present.
#[cfg(all(test, feature = "tui"))]
mod story_671_edit_kind_tests {
    use super::*;

    /// `config_knob_edit_kind` must derive from the registry: every editable
    /// `EditSafety` variant maps to the matching `EditKind`, and read-only /
    /// undeclared knobs map to `ReadOnly`.
    // trace:STORY-671
    #[test]
    fn edit_kind_derives_from_registry() {
        // Bool.
        assert_eq!(
            config_knob_edit_kind("telemetry", "enabled"),
            aida_tui::EditKind::Bool
        );
        // The formerly-drifted field_study knob is editable as a bool now.
        assert_eq!(
            config_knob_edit_kind("field_study", "enabled"),
            aida_tui::EditKind::Bool
        );
        // Enum carries its allowed set.
        assert_eq!(
            config_knob_edit_kind("ultraplan", "mode"),
            aida_tui::EditKind::Enum(vec![
                "never".to_string(),
                "on-demand".to_string(),
                "suggested".to_string(),
            ])
        );
        // Integer carries its range.
        assert_eq!(
            config_knob_edit_kind("archive", "auto_after_days"),
            aida_tui::EditKind::Integer { min: 7, max: 365 }
        );
        assert_eq!(
            config_knob_edit_kind("agents", "codex"),
            aida_tui::EditKind::Bool
        );
        assert_eq!(
            config_knob_edit_kind("permissions", "codex"),
            aida_tui::EditKind::Enum(vec![
                "native".to_string(),
                "contained".to_string(),
                "bypass".to_string(),
            ])
        );
        assert_eq!(
            config_knob_edit_kind("mcp", "aida_registered"),
            aida_tui::EditKind::Bool
        );
        // Read-only declarations and undeclared knobs are not editable.
        assert_eq!(
            config_knob_edit_kind("agents", "bypass"),
            aida_tui::EditKind::ReadOnly
        );
        assert_eq!(
            config_knob_edit_kind("contained", "enable"),
            aida_tui::EditKind::ReadOnly
        );
        assert_eq!(
            config_knob_edit_kind("no_such", "knob"),
            aida_tui::EditKind::ReadOnly
        );
    }

    /// `config_knob_meta` (the editor's write-back gate) returns the editable
    /// variants only — a read-only declaration yields `None` so the editor
    /// refuses it, preserving the STORY-669/677 read-only set.
    // trace:STORY-671
    #[test]
    fn config_knob_meta_filters_read_only() {
        assert!(matches!(
            config_knob_meta("telemetry", "enabled"),
            Some(EditSafety::Bool { default: true })
        ));
        assert!(matches!(
            config_knob_meta("archive", "auto_after_days"),
            Some(EditSafety::Integer { min: 7, max: 365 })
        ));
        // The read-only set stays read-only (no live edit).
        assert!(config_knob_meta("agents", "bypass").is_none());
        assert!(config_knob_meta("contained", "os_wrap").is_none());
        assert!(config_knob_meta("ui", "glyphs").is_none());
        assert!(config_knob_meta("seats", "anything").is_none());
    }

    /// STORY-1470: the `?` help overlay's operational-consequence line comes
    /// straight from the registry's `ReadOnly { reason }` — no separate
    /// hand-maintained table. An editable knob has no reason to surface.
    #[test]
    fn readonly_reason_derives_from_registry() {
        assert_eq!(
            config_knob_readonly_reason("agents", "bypass").as_deref(),
            Some("security-relevant — edit ~/.aida/agents.toml deliberately")
        );
        assert!(config_knob_readonly_reason("contained", "os_wrap").is_some());
        // Editable knobs carry no read-only reason.
        assert!(config_knob_readonly_reason("telemetry", "enabled").is_none());
        assert!(config_knob_readonly_reason("archive", "auto_after_days").is_none());
        // Undeclared knob: no reason either (falls back to a generic message
        // in the menu, not a fabricated one here).
        assert!(config_knob_readonly_reason("no_such", "knob").is_none());
    }

    // trace:STORY-1131 | ai:codex
    #[test]
    fn menu_permission_posture_edit_uses_posture_writer() {
        let dir = tempfile::tempdir().unwrap();
        let item = aida_tui::ConfigMenuItem {
            section: "permissions".to_string(),
            name: "codex".to_string(),
            value: "native".to_string(),
            default: "native".to_string(),
            scope: "default".to_string(),
            explanation: "".to_string(),
            edit: config_knob_edit_kind("permissions", "codex"),
            read_only_reason: None,
        };

        let outcome = cli_edit_permission_posture(dir.path(), &item, Some("contained"));
        match outcome {
            aida_tui::EditOutcome::Updated { value, .. } => assert_eq!(value, "contained"),
            aida_tui::EditOutcome::Blocked(reason) => panic!("{reason}"),
        }
        let codex = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        assert!(
            codex.contains("sandbox_mode = \"workspace-write\""),
            "{codex}"
        );
        assert!(dir.path().join(".aida/agents.toml.bak").exists());
    }

    // trace:STORY-1131 | ai:codex
    #[test]
    fn menu_mcp_toggle_adds_then_removes_local_registration() {
        let dir = tempfile::tempdir().unwrap();

        let added = cli_toggle_local_aida_mcp_registration(dir.path());
        match added {
            aida_tui::EditOutcome::Updated { value, .. } => assert_eq!(value, "yes"),
            aida_tui::EditOutcome::Blocked(reason) => panic!("{reason}"),
        }
        assert!(local_aida_mcp_registered(dir.path()));

        let removed = cli_toggle_local_aida_mcp_registration(dir.path());
        match removed {
            aida_tui::EditOutcome::Updated { value, .. } => assert_eq!(value, "no"),
            aida_tui::EditOutcome::Blocked(reason) => panic!("{reason}"),
        }
        assert!(!local_aida_mcp_registered(dir.path()));
    }
}

/// The human gate on `config permissions set bypass`: no terminal means no
/// write, a terminal needs an explicit yes, native/contained are ungated, the
/// menu never writes bypass, and no MCP tool reaches the posture writer.
// trace:BUG-1667 | ai:claude
#[cfg(test)]
mod bug_1667_bypass_gate_tests {
    use super::*;
    use std::io::{BufReader, Cursor, Read};

    const SEEDED_AGENTS: &str = "[agents]\nclaude = true\n";
    const SEEDED_CODEX: &str = "model = \"gpt-5\"\n";

    /// Seed both posture files under `base` so a refusal can be proven to leave
    /// them byte-for-byte unchanged (and to create no backup).
    fn seed(base: &std::path::Path) {
        std::fs::create_dir_all(base.join(".aida")).unwrap();
        std::fs::create_dir_all(base.join(".codex")).unwrap();
        std::fs::write(base.join(".aida/agents.toml"), SEEDED_AGENTS).unwrap();
        std::fs::write(base.join(".codex/config.toml"), SEEDED_CODEX).unwrap();
    }

    fn assert_untouched(base: &std::path::Path) {
        assert_eq!(
            std::fs::read_to_string(base.join(".aida/agents.toml")).unwrap(),
            SEEDED_AGENTS
        );
        assert_eq!(
            std::fs::read_to_string(base.join(".codex/config.toml")).unwrap(),
            SEEDED_CODEX
        );
        assert!(!base.join(".aida/agents.toml.bak").exists());
        assert!(!base.join(".codex/config.toml.bak").exists());
    }

    fn assert_bypass_written(base: &std::path::Path) {
        let agents = std::fs::read_to_string(base.join(".aida/agents.toml")).unwrap();
        let codex = std::fs::read_to_string(base.join(".codex/config.toml")).unwrap();
        assert!(agents.contains("bypass = true"), "{agents}");
        assert!(codex.contains("danger-full-access"), "{codex}");
    }

    fn gated(
        root: &std::path::Path,
        tier: ConfigPermissionTier,
        scope: PermissionPostureScope,
        at_terminal: bool,
        answer: &str,
    ) -> (Result<Option<PermissionPostureWriteResult>>, String) {
        let mut input = Cursor::new(answer.as_bytes().to_vec());
        let mut out = Vec::new();
        let r = set_permission_posture_gated(root, tier, scope, at_terminal, &mut input, &mut out);
        (r, String::from_utf8_lossy(&out).into_owned())
    }

    /// Pin the terminal seam (thread-local) for the real handler path.
    struct Seam(Option<crate::test_ambient::Ambient>);
    impl Seam {
        fn pin(root: &std::path::Path, stdin: bool, stdout: bool) -> Self {
            Seam(crate::test_ambient::replace(Some(
                crate::test_ambient::Ambient {
                    project_root: root.to_path_buf(),
                    stdin_is_terminal: stdin,
                    stdout_is_terminal: stdout,
                    stderr_is_terminal: false,
                },
            )))
        }
    }
    impl Drop for Seam {
        fn drop(&mut self) {
            crate::test_ambient::replace(self.0.take());
        }
    }

    fn set_cmd(tier: ConfigPermissionTier, user: bool) -> ConfigPermissionsCommand {
        ConfigPermissionsCommand::Set {
            tier: match tier {
                ConfigPermissionTier::Contained => ConfigPermissionSetTier::Contained,
                ConfigPermissionTier::Native => ConfigPermissionSetTier::Native,
                ConfigPermissionTier::Bypass => ConfigPermissionSetTier::Bypass,
            },
            role: None,
            user,
            local: !user,
        }
    }

    #[test]
    fn story_4487_set_role() {
        use ConfigPermissionSetTier::*;
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let home = tempfile::tempdir().unwrap();
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        seed(root);
        seed(home.path());
        let path = home.path().join(".aida/agents.toml");
        let backup = backup_path(&path);
        let original =
            "[agents.roles.advisor]\ncontained = true # keep\n[agents.roles.other]\nkey = 1\n";
        std::fs::write(&path, original).unwrap();
        let read = |path: &std::path::Path| std::fs::read_to_string(path).unwrap();
        let run = |tier, role: &str, local, answer: &str| {
            let mut out = Vec::new();
            set_role_posture(root, tier, role, local, &mut answer.as_bytes(), &mut out)?;
            Ok::<_, anyhow::Error>(String::from_utf8(out).unwrap())
        };
        for (stdin, stdout) in [(true, false), (false, true)] {
            let _seam = Seam::pin(root, stdin, stdout);
            assert!(run(Uncontained, "advisor", false, "y").is_err());
            assert_eq!(read(&path), original);
            assert!(!backup.exists());
        }
        let _seam = Seam::pin(root, true, true);
        for answer in ["n", "\n", ""] {
            let out = run(Uncontained, "advisor", false, answer).unwrap();
            assert!(out.contains("nothing was written"));
            assert_eq!(read(&path), original);
            assert!(!backup.exists());
        }
        let project_file = root.join(".aida/agents.toml");
        std::fs::write(&project_file, "[agents.roles.product]\ncontained = 'no'").unwrap();
        let out = run(Uncontained, "advisor", false, "y").unwrap();
        assert!(out.contains("without the sandbox and without permission prompts"));
        assert_eq!(read(&backup), original);
        assert_eq!(read(&path), original.replace("true", "false"));
        let active = |role| crate::agent_config::load_role_uncontained(root, role).unwrap();
        assert!(active("advisor"));
        assert!(!active("other"));
        std::fs::write(&project_file, original).unwrap();
        let out = run(Uncontained, "advisor", false, "yes").unwrap();
        assert!(out.contains("project `true` overrides it"));
        assert!(!active("advisor"));
        std::fs::write(&backup, "prior").unwrap();
        for invalid in ["[agents.roles.advisor]\ncontained = 'no'", "bad = \x1b"] {
            std::fs::write(&project_file, invalid).unwrap();
            let error = run(Contained, "advisor", false, "").unwrap_err();
            assert!(!error.to_string().chars().any(char::is_control));
            assert_eq!(read(&path), original.replace("true", "false"));
            assert_eq!(read(&backup), "prior");
        }
        std::fs::write(&project_file, original).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for (before, after) in [(0o664, 0o644), (0o600, 0o600)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(before)).unwrap();
            run(Uncontained, "advisor", false, "y").unwrap();
            for file in [&path, &backup] {
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, after);
            }
        }
        let _seam = Seam::pin(root, false, false);
        let out = run(Contained, "advisor", false, "").unwrap();
        assert!(out.contains("follows the general setting"));
        assert_eq!(read(&path), original);
        assert_eq!(read(&project_file), original);
        assert_eq!(read(&home.path().join(".codex/config.toml")), SEEDED_CODEX);
        let prior = read(&backup);
        for tier in [Native, Bypass] {
            assert!(run(tier, "advisor", false, "y").is_err());
        }
        assert!(run(Contained, "advisor", true, "").is_err());
        assert!(run(Contained, "a.b", false, "").is_err());
        assert!(run(Contained, "", false, "").is_err());
        let cmd = ConfigPermissionsCommand::Set {
            tier: Uncontained,
            role: None,
            user: true,
            local: false,
        };
        assert!(handle_config_permissions_command(&cmd).is_err());
        assert_eq!(read(&path), original);
        for body in ["[agents]\nroles = { other = {} }", "[agents]\n[agents]\n"] {
            std::fs::write(&path, body).unwrap();
            assert!(run(Contained, "advisor", false, "").is_err());
            assert_eq!(read(&path), body);
            assert_eq!(read(&backup), prior);
        }
        std::fs::remove_file(&path).unwrap();
        run(Contained, "advisor", false, "").unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);

        for _ in 0..20 {
            std::fs::write(&path, "").unwrap();
            let start = std::sync::Barrier::new(2);
            let set = |role| {
                start.wait();
                run(Contained, role, false, "").unwrap();
            };
            std::thread::scope(|scope| {
                scope.spawn(|| set("advisor"));
                set("product");
            });
            let has = |role| read(&path).contains(&format!("roles.{role}]\ncontained = true"));
            assert!(has("advisor") && has("product"), "{}", read(&path));
        }

        let foreign = path.clone();
        let edit = move || std::fs::write(foreign, "# foreign").unwrap();
        crate::agent_config::AFTER_READING.set(Some((project_file, Box::new(edit))));
        assert!(run(Contained, "advisor", false, "").is_err());
        assert_eq!(read(&path), "# foreign");
    }

    // Every writer of the user's agents.toml takes the one lock; a project's
    // takes none. trace:STORY-4487 | ai:claude
    #[test]
    fn story_4487_every_user_agents_writer_takes_the_lock() {
        use crate::agent_config::write_global_agents_permission_posture as first;
        use {crate::agent_config::AgentPermissionPosture as P, PermissionPostureScope::*};
        let (project, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (root, path) = (project.path(), home.path().join(".aida/agents.toml"));
        let bak = backup_path(&path);
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
        let apply = |scope| apply_permission_posture(root, ConfigPermissionTier::Native, scope);
        seed(root);
        seed(home.path());
        std::fs::write(&bak, "prior").unwrap();
        let held = lock_user_agents(&path).unwrap();
        let busy = format!("{:#}", apply(User).unwrap_err());
        assert!(busy.contains("another aida command is changing"), "{busy}");
        assert_eq!([read(&path), read(&bak)], [SEEDED_AGENTS, "prior"]);
        assert!(apply(Local).is_ok() && !root.join(".aida/agents.toml.lock").exists());
        drop(held);
        for posture in [P::Native, P::Bypass] {
            assert!(first(&path, posture).is_err() && read(&path) == SEEDED_AGENTS);
        }
        let (_seam, start) = (Seam::pin(root, false, false), std::sync::Barrier::new(2));
        let contained = ConfigPermissionSetTier::Contained;
        let role = || {
            start.wait();
            set_role_posture(root, contained, "advisor", false, &mut &[][..], &mut vec![]).unwrap()
        };
        let body = "[agents]\ncontained = true\n[agents.roles.advisor]\ncontained = false";
        for _ in 0..20 {
            std::fs::write(&path, body).unwrap();
            std::thread::scope(|s| drop((s.spawn(role), start.wait(), apply(User).unwrap())));
            let doc: toml::Value = read(&path).parse().unwrap();
            let advisor = doc["agents"]["roles"]["advisor"]["contained"].as_bool();
            let general = doc["agents"].get("contained");
            assert!(advisor == Some(true) && general.is_none(), "{doc}");
        }
    }

    /// The terminal check needs BOTH stdin and stdout to be terminals.
    #[test]
    fn bug_1667_terminal_check_requires_stdin_and_stdout() {
        let dir = tempfile::tempdir().unwrap();
        for (stdin, stdout, want) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let _seam = Seam::pin(dir.path(), stdin, stdout);
            assert_eq!(
                bypass_confirm_terminal(),
                want,
                "stdin={stdin} stdout={stdout}"
            );
        }
    }

    /// Without a terminal, `set bypass` (project-local) is an error, never reads
    /// the (would-be yes) input, and writes neither the AIDA nor the Codex file.
    #[test]
    fn bug_1667_config_permissions_set_bypass_refused_without_tty() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        let (r, _out) = gated(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::Local,
            false,
            "y\n",
        );
        let err = r.expect_err("bypass must be refused without a terminal");
        let msg = format!("{err:#}");
        assert!(msg.contains("interactive terminal"), "{msg}");
        assert!(msg.contains("Nothing was written"), "{msg}");
        assert!(!msg.contains("BUG-"), "no internal ids in user text: {msg}");
        assert_untouched(dir.path());
    }

    /// Same refusal for `--user`: the fake home's `~/.aida/agents.toml` and
    /// `~/.codex/config.toml` stay exactly as they were.
    #[test]
    fn bug_1667_config_permissions_set_bypass_user_refused_without_tty() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        seed(home.path());
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (r, _out) = gated(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::User,
            false,
            "y\n",
        );
        assert!(r.is_err());
        assert_untouched(home.path());
        assert!(!dir.path().join(".aida").exists());
        assert!(!dir.path().join(".codex").exists());
    }

    /// The real command handler consults the seam: with either stream not a
    /// terminal it exits with an error and writes nothing, for both scopes.
    #[test]
    fn bug_1667_handler_refuses_bypass_when_either_stream_is_not_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        seed(dir.path());
        seed(home.path());
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        for (stdin, stdout) in [(false, false), (true, false), (false, true)] {
            let _seam = Seam::pin(dir.path(), stdin, stdout);
            for user in [false, true] {
                let r =
                    handle_config_permissions_command(&set_cmd(ConfigPermissionTier::Bypass, user));
                assert!(r.is_err(), "stdin={stdin} stdout={stdout} user={user}");
            }
        }
        assert_untouched(dir.path());
        assert_untouched(home.path());
    }

    /// At a terminal, anything but an explicit yes writes nothing: `n`, an
    /// empty line, end of input, and a read error are all No.
    #[test]
    fn bug_1667_bypass_at_terminal_no_or_eof_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        for answer in ["n\n", "N\n", "no\n", "\n", "", "maybe\n"] {
            let (r, out) = gated(
                dir.path(),
                ConfigPermissionTier::Bypass,
                PermissionPostureScope::Local,
                true,
                answer,
            );
            assert!(r.unwrap().is_none(), "answer {answer:?} must not write");
            assert!(out.contains("[y/N]"), "{out}");
            assert!(out.contains("nothing was written"), "{out}");
        }

        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("closed"))
            }
        }
        let mut input = BufReader::new(Broken);
        let mut out = Vec::new();
        let r = set_permission_posture_gated(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::Local,
            true,
            &mut input,
            &mut out,
        );
        assert!(r.unwrap().is_none(), "a read error is a No");
        assert_untouched(dir.path());
    }

    /// At a terminal, an explicit yes writes bypass, for both scopes.
    #[test]
    fn bug_1667_bypass_at_terminal_yes_writes_both_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = gated(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::Local,
            true,
            "y\n",
        );
        assert!(r.unwrap().is_some());
        assert_bypass_written(dir.path());

        let home = tempfile::tempdir().unwrap();
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let (r, _) = gated(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::User,
            true,
            "YES\n",
        );
        assert!(r.unwrap().is_some());
        assert_bypass_written(home.path());
    }

    /// Native and contained only reduce access: no terminal needed, no prompt,
    /// stdin never read, through the gated writer and the real handler.
    #[test]
    fn bug_1667_config_permissions_set_native_allowed_without_tty() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        for scope in [PermissionPostureScope::Local, PermissionPostureScope::User] {
            for tier in [
                ConfigPermissionTier::Contained,
                ConfigPermissionTier::Native,
            ] {
                let (r, out) = gated(dir.path(), tier, scope, false, "");
                assert!(r.unwrap().is_some(), "{tier:?} {scope:?}");
                assert!(out.is_empty(), "no prompt for {tier:?}: {out}");
            }
        }
        let _seam = Seam::pin(dir.path(), false, false);
        for user in [false, true] {
            handle_config_permissions_command(&set_cmd(ConfigPermissionTier::Contained, user))
                .unwrap();
            handle_config_permissions_command(&set_cmd(ConfigPermissionTier::Native, user))
                .unwrap();
        }
        for base in [dir.path(), home.path()] {
            let codex = std::fs::read_to_string(base.join(".codex/config.toml")).unwrap();
            assert!(!codex.contains("danger-full-access"), "{codex}");
        }
    }

    /// The config menu's permission rows cannot write bypass (it cannot take a
    /// typed confirmation); they point at the gated command instead.
    #[cfg(feature = "tui")]
    #[test]
    fn bug_1667_config_menu_bypass_is_blocked_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        seed(dir.path());
        seed(home.path());
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        for agent in ["claude", "codex", "antigravity"] {
            for scope in ["default", "~/.aida/agents.toml", ".aida/agents.toml"] {
                let item = aida_tui::ConfigMenuItem {
                    section: "permissions".to_string(),
                    name: agent.to_string(),
                    value: "native".to_string(),
                    default: "native".to_string(),
                    scope: scope.to_string(),
                    explanation: String::new(),
                    edit: config_knob_edit_kind("permissions", agent),
                    read_only_reason: None,
                };
                // Through the menu's top-level edit callback, as the TUI calls it.
                match cli_edit_config_knob(dir.path(), &item, Some("bypass")) {
                    aida_tui::EditOutcome::Blocked(reason) => {
                        assert!(
                            reason.contains("aida config permissions set bypass"),
                            "{reason}"
                        );
                    }
                    aida_tui::EditOutcome::Updated { .. } => {
                        panic!("menu wrote bypass for {agent} ({scope})")
                    }
                }
            }
        }
        // The raw `[agents] bypass` knob stays read-only in the editor too.
        assert!(config_knob_meta("agents", "bypass").is_none());
        assert_untouched(dir.path());
        assert_untouched(home.path());
    }

    /// Audit guard: no MCP tool reaches the permission-posture writer. The MCP
    /// server does not shell out to `aida config`, so a source reference is the
    /// only route; fail if one appears.
    #[test]
    fn bug_1667_mcp_cannot_reach_the_posture_writer() {
        for (name, src) in [
            // trace:TASK-3429 | ai:codex
            ("mcp.rs", include_str!("../../aida-mcp/src/mcp.rs")),
            ("serve.rs", include_str!("../../aida-mcp/src/serve.rs")),
            ("mcp_translate.rs", include_str!("mcp_translate.rs")),
        ] {
            for needle in [
                "apply_permission_posture",
                "set_permission_posture_gated",
                "handle_config_permissions_command",
                "cli_edit_permission_posture",
                "ConfigPermissionTier",
            ] {
                assert!(!src.contains(needle), "{name} references {needle}");
            }
        }
    }

    /// trace:TASK-1531 | ai:codex
    /// Audit production sources so future call sites cannot bypass the gate.
    #[test]
    fn task_1531_bypass_writer_has_a_defence_in_depth_gate() {
        let src = include_str!("config_cmd.rs");
        let writer = src
            .split_once("pub(crate) fn apply_permission_posture(")
            .unwrap()
            .1
            .split_once("fn permission_posture_paths(")
            .unwrap()
            .0;
        assert!(writer.contains("tier == ConfigPermissionTier::Bypass"));
        assert!(writer.contains("anyhow::bail!"));
        // The selection-aware writer refuses bypass by itself too.
        // trace:STORY-2838 | ai:claude
        let selection = src
            .split_once("pub(crate) fn apply_permission_posture_for_selection(")
            .unwrap()
            .1
            .split_once("fn apply_confirmed_bypass_posture(")
            .unwrap()
            .0;
        assert!(selection.contains("tier == ConfigPermissionTier::Bypass"));
        assert!(selection.contains("anyhow::bail!"));

        // The gated function is the only production path with authority to
        // invoke the bypass writer. Audit other Rust modules with writer call
        // sites too, so a future direct bypass literal fails.
        //
        // Split on the first test MODULE, not on any `#[cfg(test)]`: this file
        // carries a bare `#[cfg(test)] fn known_config_sections()` at ~775,
        // far above the gate (~969) and the writer's caller (~1049), so
        // splitting on the attribute alone truncated `production` to a prefix
        // that contained none of the code this test audits — every assertion
        // below then read an empty slice.
        let production = src.split("#[cfg(test)]\nmod ").next().unwrap();
        let call = "apply_permission_posture(project_root, tier, scope)";
        let gate = production
            .split_once("pub(crate) fn set_permission_posture_gated(")
            .unwrap()
            .1
            .split_once("pub(crate) enum PermissionPostureScope")
            .unwrap()
            .0;
        assert!(gate.contains("confirm_bypass_at_terminal"));
        assert!(gate.contains(call));
        assert!(gate.contains("apply_confirmed_bypass_posture(project_root, scope)"));
        assert_eq!(
            production
                .matches(
                    "write_permission_posture(project_root, ConfigPermissionTier::Bypass, scope, true)"
                )
                .count(),
            1,
            "the dedicated bypass writer must have one gate-owned caller"
        );

        let lib_src = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}",
            include_str!("lib.rs"),
            concat!(
                include_str!("glyph_render.rs"),
                include_str!("cli_entry.rs"),
                include_str!("history_filter.rs"),
                include_str!("output_policy.rs"),
                include_str!("list_render.rs"),
                include_str!("agent_errors.rs"),
                include_str!("cast_recording.rs"),
                include_str!("argv_rewrite.rs"),
                include_str!("review_helpers.rs"),
                include_str!("finding_queue.rs"),
                include_str!("gitignore_entries.rs"),
                include_str!("store_write_policy.rs"),
                include_str!("status_policy.rs")
            ),
            concat!(
                include_str!("retire_legacy.rs"),
                "\n",
                include_str!("glossary_render.rs"),
                "\n",
                include_str!("role_file_helpers.rs"),
                "\n",
                include_str!("mailbox_errors.rs"),
                "\n",
                include_str!("human_route.rs"),
                "\n",
                include_str!("store_drift.rs"),
                "\n",
                include_str!("launch_defaults.rs"),
                "\n",
                include_str!("merge_hold_output.rs"),
                "\n",
                include_str!("history_reporting.rs")
            ),
            concat!(
                include_str!("ci_staleness.rs"),
                include_str!("ci_watch.rs"),
                include_str!("bounded_process.rs"),
                include_str!("forge_lookup.rs"),
                include_str!("store_lookup.rs"),
                include_str!("output_policy.rs"),
                include_str!("statusline_counts.rs"),
                include_str!("session_warnings.rs"),
                include_str!("status_policy.rs"),
                include_str!("orchestrator_badge.rs"),
                include_str!("default_branch.rs"),
                include_str!("plan_structure.rs"),
                include_str!("worktree_dirty.rs")
            ),
            concat!(concat!(
                include_str!("scoped_lease.rs"),
                "\n",
                include_str!("pull_lines.rs")
            )),
            concat!(
                include_str!("review_commands.rs"),
                include_str!("review_advisor_launch.rs"),
                include_str!("review_prompt.rs")
            ),
            concat!(
                include_str!("regression_tests.rs"),
                "\n",
                include_str!("text_truncate.rs")
            )
        );
        for (name, source) in [
            (
                "doctor/",
                concat!(
                    include_str!("doctor_cmd.rs"),
                    include_str!("doctor/store_repair.rs"),
                    include_str!("doctor/worktrees.rs"),
                    include_str!("doctor/disk.rs"),
                    include_str!("doctor/remote.rs"),
                    include_str!("doctor/sandbox.rs"),
                    include_str!("doctor/vendors.rs"),
                    include_str!("doctor/report.rs"),
                ),
            ),
            ("lane_host.rs", include_str!("lane_host.rs")),
            ("lib.rs", lib_src.as_str()),
        ] {
            let mut rest = source;
            while let Some((_, after)) = rest.split_once("apply_permission_posture(") {
                let args = after.split(')').next().unwrap_or(after);
                assert!(
                    !args.contains("ConfigPermissionTier::Bypass"),
                    "{name} passes Bypass directly to apply_permission_posture"
                );
                rest = after;
            }
        }
    }

    /// trace:TASK-1531 | ai:codex
    #[test]
    fn task_1531_posture_writer_refuses_bypass_directly() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        let error = apply_permission_posture(
            dir.path(),
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::Local,
        )
        .unwrap_err();
        assert!(error.to_string().contains("terminal confirmation gate"));
        assert_untouched(dir.path());
    }

    /// A project that did not select Codex gets no Codex config from the
    /// contained posture; one that did gets both. trace:STORY-2838 | ai:claude
    #[test]
    fn contained_posture_writes_codex_config_only_when_codex_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let result = apply_permission_posture_for_selection(
            root,
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
            false,
        )
        .unwrap();
        assert!(!root.join(".codex").exists(), "no .codex/ when unselected");
        assert_eq!(result.edited_paths, vec![root.join(".aida/agents.toml")]);
        let agents: toml::Value =
            toml::from_str(&std::fs::read_to_string(root.join(".aida/agents.toml")).unwrap())
                .unwrap();
        assert_eq!(agents["agents"]["contained"].as_bool(), Some(true));
        assert!(agents["agents"].get("codex").is_none(), "{agents:?}");

        // Bypass stays behind the terminal gate whatever the selection.
        let error = apply_permission_posture_for_selection(
            root,
            ConfigPermissionTier::Bypass,
            PermissionPostureScope::Local,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("terminal confirmation gate"));

        apply_permission_posture_for_selection(
            root,
            ConfigPermissionTier::Contained,
            PermissionPostureScope::Local,
            true,
        )
        .unwrap();
        assert!(root.join(".codex/config.toml").is_file());
        let agents: toml::Value =
            toml::from_str(&std::fs::read_to_string(root.join(".aida/agents.toml")).unwrap())
                .unwrap();
        assert!(agents["agents"]["codex"]["default_flags"].is_array());
    }

    /// Bypass is refused whatever the Codex selection, and nothing is
    /// written. trace:STORY-2838 | ai:claude
    #[test]
    fn selection_writer_refuses_bypass_with_and_without_codex() {
        for codex in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            seed(dir.path());
            let error = apply_permission_posture_for_selection(
                dir.path(),
                ConfigPermissionTier::Bypass,
                PermissionPostureScope::Local,
                codex,
            )
            .unwrap_err();
            assert!(error.to_string().contains("terminal confirmation gate"));
            assert_untouched(dir.path());
        }
    }
}

// Enabling Codex or Antigravity from the config menu installs the portable
// `.agents/skills` pack, and never leaves a delivered-skills manifest in a
// pack that received no skill. trace:BUG-1639 | ai:claude
#[cfg(all(test, feature = "tui"))]
mod bug_1639_config_profile_tests {
    use super::*;
    use aida_core::scaffolding::refresh::{read_skill_manifest, DELIVERED_MANIFEST};

    fn aida_skill_dirs(pack: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(pack)
            .unwrap()
            .flatten()
            .filter(|e| e.path().join("SKILL.md").is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("aida-"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn enabling_codex_or_antigravity_writes_agents_skills() {
        for profile in ["codex", "antigravity"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            scaffold_enabled_agent_profile(root, profile).unwrap();
            let pack = root.join(".agents/skills");
            let skill_md = pack.join("aida-handoff/SKILL.md");
            let meta = std::fs::symlink_metadata(&skill_md).unwrap();
            assert!(meta.file_type().is_file(), "{profile}");
            let expected = aida_core::scaffolding::inventory::portable_skill_inventory(
                &ScaffoldConfig::default(),
            );
            assert_eq!(aida_skill_dirs(&pack).len(), expected.len(), "{profile}");
            let m = read_skill_manifest(&pack).unwrap().unwrap();
            assert!(
                m.complete && m.delivered.contains("aida-handoff"),
                "{profile}"
            );
            assert!(!root.join(".codex/skills").exists(), "{profile}");
            assert!(!root.join(".antigravity/skills").exists(), "{profile}");
        }
    }

    /// An explicit enable adopts a `.agents/skills` that holds only other
    /// tools' skills (the explicit-install rule): AIDA's skills are delivered
    /// with their manifest, and the third-party skill is untouched.
    #[test]
    fn enabling_codex_adopts_third_party_only_agents_dir_without_touching_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pack = root.join(".agents/skills");
        std::fs::create_dir_all(pack.join("typesafe-ai")).unwrap();
        std::fs::write(pack.join("typesafe-ai/SKILL.md"), "third party\n").unwrap();

        scaffold_enabled_agent_profile(root, "codex").unwrap();
        assert!(pack.join("aida-handoff/SKILL.md").is_file());
        let m = read_skill_manifest(&pack).unwrap().unwrap();
        assert!(!m.delivered.is_empty());
        for name in &m.delivered {
            assert!(pack.join(name).join("SKILL.md").is_file(), "{name}");
        }
        assert_eq!(
            std::fs::read_to_string(pack.join("typesafe-ai/SKILL.md")).unwrap(),
            "third party\n"
        );
    }

    /// A pack this run could not write into (a symlinked `.agents/skills`)
    /// gets no manifest, and the directory it points at is left as it was.
    #[cfg(unix)]
    #[test]
    fn enabling_codex_never_leaves_a_manifest_without_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let shared = root.join("shared-skills");
        std::fs::create_dir_all(shared.join("typesafe-ai")).unwrap();
        std::fs::write(shared.join("typesafe-ai/SKILL.md"), "third party\n").unwrap();
        std::fs::create_dir_all(root.join(".agents")).unwrap();
        std::os::unix::fs::symlink(&shared, root.join(".agents/skills")).unwrap();

        scaffold_enabled_agent_profile(root, "codex").unwrap();
        assert!(!shared.join(DELIVERED_MANIFEST).exists());
        assert!(aida_skill_dirs(&shared).is_empty());

        // Re-enabling over a complete install writes nothing new and leaves
        // the recorded manifest as it was.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        scaffold_enabled_agent_profile(root, "codex").unwrap();
        let pack = root.join(".agents/skills");
        let before = std::fs::read(pack.join(DELIVERED_MANIFEST)).unwrap();
        scaffold_enabled_agent_profile(root, "codex").unwrap();
        assert_eq!(
            std::fs::read(pack.join(DELIVERED_MANIFEST)).unwrap(),
            before
        );
    }
}

/// ID configuration commands
#[derive(clap::Parser, Debug)]
#[clap(name = "config")]
#[clap(hide = true)]
pub(crate) struct ConfigArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::ConfigCommand,
}

fn run_config(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    let args = <ConfigArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    // The closed diagnostic needs no requirement-store/cache write access.
    // trace:TASK-2705 | ai:codex
    if let ConfigCommand::Permissions(
        command @ (ConfigPermissionsCommand::ConformanceLaunch { .. }
        | ConfigPermissionsCommand::Probe { .. }
        | ConfigPermissionsCommand::RuntimePolicy { .. }),
    ) = &args.inner
    {
        return crate::cmdkit::returned(handle_config_permissions_command(command));
    }
    // Clone-local configuration must not open or mutate the requirement store.
    // trace:STORY-1742 | ai:codex
    if let ConfigCommand::Transport(command) = &args.inner {
        return crate::cmdkit::returned(crate::transport_profile::configure(command));
    }
    // trace:BUG-2017 | ai:codex — no requirement store or authority inference.
    if let ConfigCommand::Allocation(command) = &args.inner {
        return crate::cmdkit::returned(configure_allocation(command));
    }
    // trace:BUG-2189 | ai:claude
    if matches!(args.inner, ConfigCommand::Format { .. }) {
        crate::cmdkit::refuse_global_format(ctx, "config format")?;
    }
    match &ctx.store {
        None => {
            // `aida config menu` is a navigable TUI view over the resolved config
            // surface (STORY-661). Like `aida tui` it holds no storage handle — the
            // policy registry it renders resolves from `.aida/config.toml` + the
            // global files + env directly — so it dispatches before storage init.
            // trace:STORY-661 | ai:claude
            if let ConfigArgs {
                inner: ConfigCommand::Menu,
            } = &args
            {
                return crate::cmdkit::returned(config_cmd::handle_config_menu_command());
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
                // STORY-44: `aida config user` is a global op against
                // ~/.aida/preferences.toml — no store needed. Route it through the
                // git-backend path so it works in modern projects too.
                ConfigArgs {
                    inner:
                        ConfigCommand::User {
                            node_id,
                            email,
                            toml: emit_toml,
                        },
                } => {
                    self::handle_config_user(node_id.as_deref(), email.as_deref(), *emit_toml)?;
                }
                // STORY-106: `aida config hints` reads/writes `.aida/config.toml`
                // — project-level, no store mutation needed. Route through the
                // git-backend path so it works in modern projects.
                // trace:STORY-106 | ai:claude
                ConfigArgs {
                    inner: ConfigCommand::Hints { enabled },
                } => {
                    let storage = Storage::new(store_path);
                    self::handle_config_hints(enabled.as_deref(), &storage)?;
                }
                // STORY-633: `aida config glyph ...` — CLI surface over the glyph
                // registry, themes, and per-symbol override table. Writes to
                // .aida/config.toml (or ~/.aida/config.toml with --user), preserving
                // the rest of the file. trace:STORY-633 | ai:claude
                ConfigArgs {
                    inner: ConfigCommand::Glyph(glyph_cmd),
                } => {
                    self::handle_config_glyph(glyph_cmd)?;
                }
                ConfigArgs { inner: config_cmd } => {
                    let storage = Storage::new(store_path);
                    self::handle_config_command(config_cmd, &storage)?;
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
                // STORY-633: glyph CLI surface — config.toml writer, no store needed.
                // trace:STORY-633 | ai:claude
                ConfigArgs {
                    inner: ConfigCommand::Glyph(glyph_cmd),
                } => {
                    self::handle_config_glyph(glyph_cmd)?;
                }
                ConfigArgs { inner: config_cmd } => {
                    self::handle_config_command(config_cmd, &storage)?;
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static CONFIG: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "config",
    help_after: "comment",
    command: <ConfigArgs as clap::CommandFactory>::command,
    policy: config_cli_policy,
    run: crate::cmdkit::Handler::Store(run_config),
};

// Per-verb policy, carried over from the legacy stakeholder and per-write
// auto-push tables. An unparseable invocation gets the fail-closed answer.
// trace:STORY-1728 | ai:claude
fn config_cli_policy(matches: &clap::ArgMatches) -> crate::cmdkit::CmdPolicy {
    use crate::cli::ConfigCommand;
    use crate::stakeholder_role::StakeholderAction as SA;
    let args = <ConfigArgs as clap::FromArgMatches>::from_arg_matches(matches).ok();
    let inner = args.as_ref().map(|args| &args.inner);
    crate::cmdkit::CmdPolicy {
        // trace:TASK-2705 TASK-3048 | ai:codex — closed diagnostics are read-only.
        stakeholder: if matches!(
            inner,
            Some(ConfigCommand::Permissions(
                ConfigPermissionsCommand::Probe { .. }
                    | ConfigPermissionsCommand::RuntimePolicy { .. }
            ))
        ) {
            SA::Read
        } else {
            SA::Configuration
        },
        per_write_auto_push: matches!(
            inner,
            Some(
                ConfigCommand::Format { .. }
                    | ConfigCommand::Numbering { .. }
                    | ConfigCommand::Digits { .. }
                    | ConfigCommand::Migrate { .. }
            )
        ),
        skip_role_restore_prompt: false,
        team_identity_write: false,
    }
}

// trace:BUG-2017 | ai:codex
fn configure_allocation(command: &AllocationCommand) -> Result<()> {
    let root = std::env::current_dir()?;
    let mode = aida_core::allocation_authority::resolve(&root)?;
    match command {
        AllocationCommand::Show => println!(
            "{}",
            if mode.authoritative {
                "HOME (authoritative)"
            } else {
                "WORK (node-local)"
            }
        ),
        AllocationCommand::EnrollHome => {
            crate::gate::seat_authority::require_direct_human()?;
            let common = aida_core::allocation_authority::common_dir(&root)?;
            let path = common.join(aida_core::allocation_authority::CONFIG_FILE);
            aida_core::BlockRegistry::with_dispense_lock(&path, || {
                // Revalidate existing settings under the local writer lock.
                aida_core::allocation_authority::resolve(&root)?;
                // The reader refuses a setting anyone else may write, so
                // the mode is not left to the umask.
                // trace:BUG-2555 | ai:claude
                aida_core::write_atomic_mode(
                    &path,
                    "version = 1\nauthoritative = true\n",
                    aida_core::OWNER_WRITABLE_MODE,
                )?;
                Ok(())
            })?;
            println!("This clone is now HOME allocation authority.");
        }
    }
    Ok(())
}

// Descriptor inspection is read-only and cannot admit a production launch.
// trace:TASK-3048 | ai:codex
#[cfg(test)]
#[test]
fn task_3048_runtime_descriptor_command_is_read_only() {
    let matches = <ConfigArgs as clap::CommandFactory>::command()
        .try_get_matches_from(["config", "permissions", "runtime-policy", "--vendor", "agy"])
        .unwrap();
    assert!(matches!(
        config_cli_policy(&matches).stakeholder,
        crate::stakeholder_role::StakeholderAction::Read
    ));
    assert!(
        handle_config_permissions_command(&ConfigPermissionsCommand::RuntimePolicy {
            vendor: "agy".into(),
        })
        .is_ok()
    );
    assert!(
        handle_config_permissions_command(&ConfigPermissionsCommand::RuntimePolicy {
            vendor: "unknown".into(),
        })
        .is_err()
    );
    assert!(crate::launch::agy::AGY.require_conformance().is_err());
}

// BUG-3039: `config show` reports the decision the copying places use: the
// main checkout's false holds in a linked worktree without the setting, and
// the variable can only switch copying off. trace:BUG-3039 | ai:claude
#[cfg(test)]
mod bug_3039_config_show_autosync_tests {
    use super::*;

    fn autosync(root: &std::path::Path) -> String {
        let sections = policy_registry(root);
        let section = sections.iter().find(|s| s.section == "mailbox").unwrap();
        let row = section.rows.iter().find(|r| r.key == "autosync").unwrap();
        format!("{} {:?}", row.value, row.source)
    }

    #[test]
    #[rustfmt::skip]
    fn bug_3039_config_show_says_what_the_copying_places_do() {
        let mut env = crate::test_env::EnvVarGuard::unset("AIDA_MAILBOX_AUTOSYNC");
        let tmp = tempfile::tempdir().unwrap();
        let (main, wt) = (tmp.path().join("main"), tmp.path().join("wt"));
        let git = |args: &[&str]| assert!(aida_testkit::test_git::git_command().arg("-C").arg(&main).args(args).status().unwrap().success());
        std::fs::create_dir_all(main.join(".aida")).unwrap();
        git(&["init", "-q"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "i"]);
        git(&["worktree", "add", "-q", wt.to_str().unwrap()]);
        std::fs::create_dir_all(wt.join(".aida")).unwrap();
        std::fs::write(wt.join(".aida/config.toml"), "[project]\n").unwrap();
        for root in [&main, &wt] {
            assert_eq!(autosync(root), "true Default", "nothing set");
        }
        std::fs::write(main.join(".aida/config.toml"), "[mailbox]\nautosync = false\n").unwrap();
        for root in [&main, &wt] {
            assert_eq!(autosync(root), "false ProjectConfig", "main says false");
            env.reset("1");
            assert_eq!(autosync(root), "false ProjectConfig", "a variable saying on decides nothing");
            env.reset("0");
            assert_eq!(autosync(root), "false Env(\"AIDA_MAILBOX_AUTOSYNC\")");
            env.reset_unset();
        }
    }
}
