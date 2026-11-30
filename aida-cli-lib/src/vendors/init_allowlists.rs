//! Per-vendor settings `aida init --report-allowlists` tailors, kept behind
//! the vendor boundary so the init report names no vendor itself.
// trace:STORY-2838 | ai:claude
use crate::config_commit::CONFIG_REL_PATH;

pub(crate) const NATIVE_POLICY_KEY: &str = "contained.vendors.codex";

/// One `(file, key, entries, scalar)` setting init would write; a scalar
/// setting holds one value rather than a list.
pub(crate) type AllowlistSetting = (&'static str, &'static str, Vec<String>, bool);

/// The settings init would tailor for `agent` (an init agent-selection name)
/// given the detected forge `hosts`. An unknown agent gets none.
pub(crate) fn allowlist_settings(agent: &str, hosts: &[String]) -> Vec<AllowlistSetting> {
    let contained = || {
        (
            CONFIG_REL_PATH,
            "contained.allowed_hosts",
            hosts.to_vec(),
            false,
        )
    };
    match agent {
        "claude" => vec![
            (
                ".claude/settings.json",
                "sandbox.network.allowedDomains",
                hosts.to_vec(),
                false,
            ),
            contained(),
        ],
        "codex" => vec![
            contained(),
            (
                CONFIG_REL_PATH,
                NATIVE_POLICY_KEY,
                vec!["native".to_string()],
                true,
            ),
        ],
        "antigravity" => vec![contained()],
        _ => Vec::new(),
    }
}

/// Whether the project's configured default vendor is Codex.
pub(crate) fn project_defaults_to_codex(project_root: &std::path::Path) -> bool {
    aida_core::agents_config::resolve_default_vendor(project_root).as_deref() == Some("codex")
}

/// Whether `agent` (an init agent-selection name) is Codex.
pub(crate) fn is_codex(agent: &str) -> bool {
    agent == "codex"
}

/// The contained-posture repair prompt; it names the Codex sandbox only when
/// Codex is selected (that is the only time its config is written).
pub(crate) fn posture_fix_prompt(codex: bool) -> &'static str {
    if codex {
        "  Set contained posture now (project-local agents + Codex sandbox)? [Y/n]: "
    } else {
        "  Set contained posture now (project-local agents)? [Y/n]: "
    }
}

// trace:STORY-2838 | ai:codex
pub(crate) fn skipped_surfaces(with_mcp: bool, no_skills: bool, no_hooks: bool) -> String {
    use std::fmt::Write;
    let mut lines = String::new();
    for (surface, missing, enabled) in [
        ("CLAUDE.md", "Claude Code", true),
        ("CLAUDE.local.md", "Claude Code", true),
        (".claude/AIDA.md", "Claude Code", true),
        (".claude/skills/", "Claude Code", !no_skills),
        (".claude/commands/", "Claude Code", !no_skills),
        (".claude/settings.json", "Claude Code", !no_hooks),
        (".claude/hooks/", "Claude Code", !no_hooks),
        (".mcp.json", "Claude Code", with_mcp),
        (
            ".claude/settings.local.json",
            "Claude Code",
            with_mcp && !no_hooks,
        ),
        (".codex/config.toml", "Codex", with_mcp),
        (".codex/hooks.json", "Codex", true),
        (".codex/hooks/", "Codex", true),
        (".agents/skills/", "Codex or Antigravity", !no_skills),
        (".agents/hooks.json", "Antigravity", !no_hooks),
        (".agents/hooks/", "Antigravity", !no_hooks),
    ] {
        if enabled {
            writeln!(lines, "Skipped {surface} (no {missing} on PATH)").unwrap();
        }
    }
    lines.push_str(
        "To add support later, enable the agent in `aida config menu`. On a fresh project, use e.g. `aida init --agent claude`.\n",
    );
    lines
}
