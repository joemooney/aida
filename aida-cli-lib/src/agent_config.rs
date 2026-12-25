//! agents.toml posture readers and writers (STORY-1488 slice 1)
// trace:STORY-1488 | ai:claude

use crate::{
    aida_home_dir, authority_stdin_is_terminal, authority_stdout_is_terminal, bypass_confirm, cli,
    config_cmd, config_edit, config_lookup, config_path_for_project, read_project_config_value,
    session,
};
use anyhow::{Context, Result};
use colored::Colorize;
use std::io::IsTerminal;

pub(crate) fn load_agent_default_flags(
    project_root: &std::path::Path,
    agent_type: &str,
) -> Result<Vec<String>> {
    let mut flags = Vec::new();
    if let Some(home) = aida_home_dir() {
        merge_agent_flags_from_file(&mut flags, &home.join(".aida/agents.toml"), agent_type)?;
    }
    merge_agent_flags_from_file(
        &mut flags,
        &project_root.join(".aida/agents.toml"),
        agent_type,
    )?;
    Ok(flags)
}

/// Parse an `agents.toml` into a generic `toml::Value`. STORY-495 uses raw
/// `Value` extraction (rather than a typed struct) so the `[agents] bypass`
/// scalar and the `[agents.<tool>] default_flags` tables can coexist in one
/// `[agents]` table without serde-flatten fragility on the `toml` backend.
pub(crate) fn parse_agents_toml(path: &std::path::Path) -> Result<Option<toml::Value>> {
    let kept = AGENTS_SNAPSHOT.with_borrow(|kept| kept.as_ref()?.get(path).cloned());
    if let Some(value) = kept {
        return Ok(value);
    }
    let value = parse_agents_toml_now(path)?;
    AGENTS_SNAPSHOT.with_borrow_mut(|kept| {
        if let Some(kept) = kept {
            kept.insert(path.to_path_buf(), value.clone());
        }
    });
    Ok(value)
}

type AgentsFiles = std::collections::BTreeMap<std::path::PathBuf, Option<toml::Value>>;

thread_local! {
    static AGENTS_SNAPSHOT: std::cell::RefCell<Option<AgentsFiles>> =
        const { std::cell::RefCell::new(None) };
}

/// While it lives, this thread reads each `agents.toml` once and keeps the
/// answer, so that all steps of a launch go by the same settings.
// trace:BUG-2996 | ai:claude
pub(crate) struct AgentsSnapshot {
    outermost: bool,
    /// What the last child that started went by.
    used: std::cell::RefCell<Option<AgentsFiles>>,
}

impl AgentsSnapshot {
    /// Within another snapshot, that one stays in use.
    pub(crate) fn start() -> Self {
        let outermost = AGENTS_SNAPSHOT.with_borrow_mut(|kept| {
            let outermost = kept.is_none();
            kept.get_or_insert_default();
            outermost
        });
        Self {
            outermost,
            used: Default::default(),
        }
    }

    /// A child started with the kept files.
    pub(crate) fn mark_used(&self) {
        let kept = AGENTS_SNAPSHOT.with_borrow(|kept| kept.clone());
        self.used.replace(kept);
    }

    /// Read the kept files again, and `check` them. If one cannot be read or
    /// is not valid, all of them are again as the last child had them.
    pub(crate) fn refresh<T>(&self, check: impl FnOnce() -> Result<T>) -> Result<T> {
        let checked = self.read_again().and_then(|()| check());
        if checked.is_err() {
            if let Some(used) = self.used.borrow().clone() {
                AGENTS_SNAPSHOT.set(Some(used));
            }
        }
        checked
    }

    fn read_again(&self) -> Result<()> {
        let paths = AGENTS_SNAPSHOT.with_borrow(|kept| {
            let kept = kept.iter().flat_map(|files| files.keys().cloned());
            kept.collect::<Vec<_>>()
        });
        let read = |path: std::path::PathBuf| Ok((parse_agents_toml_now(&path)?, path));
        let files = paths.into_iter().map(read).collect::<Result<Vec<_>>>()?;
        let files = files.into_iter().map(|(value, path)| (path, value));
        AGENTS_SNAPSHOT.set(Some(files.collect()));
        Ok(())
    }
}

impl Drop for AgentsSnapshot {
    fn drop(&mut self) {
        if self.outermost {
            AGENTS_SNAPSHOT.set(None);
        }
    }
}

fn parse_agents_toml_now(path: &std::path::Path) -> Result<Option<toml::Value>> {
    let text = read_agents_toml(path).with_context(|| {
        format!(
            "reading agent defaults config {}. Make it a file that you can read, \
             in folders that you can open, or remove it",
            path.display()
        )
    })?;
    let Some(body) = text else {
        return Ok(None);
    };
    let value: toml::Value = toml::from_str(&body)
        .with_context(|| format!("parsing agent defaults config {}", path.display()))?;
    validate_env_passthrough(&value)?;
    #[cfg(test)]
    if let Some((_, then)) =
        AFTER_READING.with_borrow_mut(|after| after.take_if(|(file, _)| file == path))
    {
        then();
    }
    Ok(Some(value))
}

#[cfg(test)]
thread_local! {
    /// What to do right after the first reading of a file.
    pub(crate) static AFTER_READING: std::cell::RefCell<Option<(std::path::PathBuf, Box<dyn FnOnce()>)>> =
        const { std::cell::RefCell::new(None) };
}

/// The text of `path`, or none if there is no such file. A seat's supervisor
/// reads it between two generations, so it does not wait for a pipe but refuses it.
/// `/dev/null`, which a sandbox puts in place of a file, reads as empty.
// trace:BUG-2996 | ai:claude
fn read_agents_toml(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::io::{Error, ErrorKind, Read};
    let mut open = std::fs::File::options();
    open.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let mut file = match open.open(path) {
        Ok(file) => file,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    if std::os::unix::fs::FileTypeExt::is_fifo(&file.metadata()?.file_type()) {
        return Err(Error::new(ErrorKind::InvalidInput, "it is a pipe"));
    }
    let mut body = String::new();
    file.read_to_string(&mut body)?;
    Ok(Some(body))
}

pub(crate) fn merge_agent_flags_from_file(
    flags: &mut Vec<String>,
    path: &std::path::Path,
    agent_type: &str,
) -> Result<()> {
    let Some(value) = parse_agents_toml(path)? else {
        return Ok(());
    };
    if let Some(arr) = value
        .get("agents")
        .and_then(|agents| agents.get(agent_type))
        .and_then(|tool| tool.get("default_flags"))
        .and_then(|f| f.as_array())
    {
        // Project config is applied after user config, so replacing here
        // implements the documented "user base, project override" rule.
        *flags = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
    }
    Ok(())
}

/// STORY-495: resolve the uniform `[agents] bypass` knob — user base
/// (`~/.aida/agents.toml`) overridable by project (`.aida/agents.toml`).
/// Defaults to `false` (faithful native posture) when unset in both.
pub(crate) fn load_agents_bypass(project_root: &std::path::Path) -> Result<bool> {
    let mut bypass = false;
    if let Some(home) = aida_home_dir() {
        if let Some(v) = read_agents_bypass_from_file(&home.join(".aida/agents.toml"))? {
            bypass = v;
        }
    }
    if let Some(v) = read_agents_bypass_from_file(&project_root.join(".aida/agents.toml"))? {
        bypass = v;
    }
    Ok(bypass)
}

/// TASK-1558: resolve `[agents] mcp` with the same user-base-then-project precedence as
/// `bypass` / `contained`. Absent everywhere means the default surface (`off`).
// trace:TASK-1558 | ai:claude
pub(crate) fn load_agents_mcp(project_root: &std::path::Path) -> Result<session::AgentMcpSurface> {
    Ok(load_agents_mcp_explicit(project_root)?.unwrap_or_default())
}

/// BUG-2394: the surface a Codex seat gets. Unset means `aida`: Codex lanes
/// complete queue work through AIDA's MCP server, so only an explicit
/// `[agents] mcp = "off"` removes it.
// trace:BUG-2394 | ai:claude
pub(crate) fn load_codex_agents_mcp(
    project_root: &std::path::Path,
) -> Result<session::AgentMcpSurface> {
    Ok(load_agents_mcp_explicit(project_root)?.unwrap_or(session::AgentMcpSurface::Aida))
}

/// `[agents] mcp` as configured (project over user base), or `None` when
/// neither file sets it.
// trace:BUG-2394 | ai:claude
fn load_agents_mcp_explicit(
    project_root: &std::path::Path,
) -> Result<Option<session::AgentMcpSurface>> {
    let mut surface = None;
    if let Some(home) = aida_home_dir() {
        if let Some(raw) = read_agents_string_from_file(&home.join(".aida/agents.toml"), "mcp")? {
            surface = Some(session::AgentMcpSurface::parse(&raw)?);
        }
    }
    if let Some(raw) = read_agents_string_from_file(&project_root.join(".aida/agents.toml"), "mcp")?
    {
        surface = Some(session::AgentMcpSurface::parse(&raw)?);
    }
    Ok(surface)
}

/// Read `[agents] <key>` as a string.
///
/// A key that is PRESENT but not a string is an error, not a miss. `as_str()`
/// alone returns `None` for `mcp = true` exactly as it does for an absent key,
/// so the caller would silently fall back to its default -- which for
/// `[agents] mcp` means a seat launches on `off` while the operator believes
/// they configured `aida` or `native`. TASK-1558's documented contract is that
/// an unrecognised value FAILS the launch rather than falling back; that has to
/// cover a wrong TYPE too, or the guard fails open on the most likely typo.
// trace:TASK-1558 | ai:claude
pub(crate) fn read_agents_string_from_file(
    path: &std::path::Path,
    key: &str,
) -> Result<Option<String>> {
    let Some(value) = parse_agents_toml(path)? else {
        return Ok(None);
    };
    let Some(found) = value.get("agents").and_then(|agents| agents.get(key)) else {
        return Ok(None);
    };
    match found.as_str() {
        Some(s) => Ok(Some(s.to_string())),
        None => anyhow::bail!(
            "`[agents] {key}` in {} must be a quoted string, but is {} — \
             fix the value (or remove the key to take the default) and retry",
            path.display(),
            agents_toml_type_name(found)
        ),
    }
}

/// TOML type name for an `[agents]` value, for the wrong-type refusal above.
// trace:TASK-1558 | ai:claude
pub(crate) fn agents_toml_type_name(value: &toml::Value) -> &'static str {
    match value {
        toml::Value::String(_) => "a string",
        toml::Value::Integer(_) => "an integer",
        toml::Value::Float(_) => "a float",
        toml::Value::Boolean(_) => "a boolean",
        toml::Value::Datetime(_) => "a datetime",
        toml::Value::Array(_) => "an array",
        toml::Value::Table(_) => "a table",
    }
}

/// `[agents.<tool>] <key>` as a boolean: user base (`~/.aida/agents.toml`)
/// overridable by the project (`.aida/agents.toml`); `None` when unset in
/// both. A present non-boolean value is an error.
// trace:STORY-HOME-096 | ai:claude
pub(crate) fn load_agents_tool_bool(
    project_root: &std::path::Path,
    tool: &str,
    key: &str,
) -> Result<Option<bool>> {
    let mut found = None;
    let home = aida_home_dir().map(|home| home.join(".aida/agents.toml"));
    for path in home
        .into_iter()
        .chain([project_root.join(".aida/agents.toml")])
    {
        let Some(value) = parse_agents_toml(&path)? else {
            continue;
        };
        let Some(raw) = value
            .get("agents")
            .and_then(|agents| agents.get(tool))
            .and_then(|table| table.get(key))
        else {
            continue;
        };
        match raw.as_bool() {
            Some(b) => found = Some(b),
            None => anyhow::bail!(
                "`[agents.{tool}] {key}` in {} must be a boolean (true or false), but is {} — \
                 fix the value (or remove the key to take the default) and retry",
                path.display(),
                agents_toml_type_name(raw)
            ),
        }
    }
    Ok(found)
}

// trace:STORY-567 | ai:codex
pub(crate) fn load_agents_contained(project_root: &std::path::Path) -> Result<bool> {
    Ok(contained_and_alias(project_root)?.0)
}

// trace:STORY-4484 | ai:claude — also whether `[contained] enable` set it last.
fn contained_and_alias(project_root: &std::path::Path) -> Result<(bool, bool)> {
    let (mut contained, mut alias) = (false, false);
    if let Some(home) = aida_home_dir() {
        if let Some(v) = read_agents_bool_from_file(&home.join(".aida/agents.toml"), "contained")? {
            contained = v;
        }
    }
    if let Some(v) =
        read_agents_bool_from_file(&project_root.join(".aida/agents.toml"), "contained")?
    {
        contained = v;
    }
    // TASK-798: accept `[contained] enable` in the project `.aida/config.toml`
    // as an alias of `[agents] contained`, so the whole contained posture
    // (enable + `[contained] allowed_hosts`) can live in one `[contained]`
    // block instead of being split across agents.toml and config.toml. Operator
    // decision (2026-06-14): unify under `[contained]`. Last-wins: the unified
    // location overrides the legacy `[agents] contained` when explicitly set, so
    // a migrated config takes effect. trace:TASK-798 | ai:claude
    let cfg = read_project_config_value(project_root);
    // BUG-2146: a present-but-non-boolean `enable` is an error, not a miss.
    // trace:BUG-2146 | ai:claude
    if let Some(found) = config_lookup(cfg.as_ref(), "contained", "enable") {
        match found.as_bool() {
            Some(v) => (contained, alias) = (v, true),
            None => anyhow::bail!(
                "`[contained] enable` in {} must be a boolean (true or false), but is {} — \
                 fix the value (or remove the key) and retry",
                config_path_for_project(project_root).display(),
                agents_toml_type_name(found)
            ),
        }
    }
    Ok((contained, alias))
}

// trace:TASK-1482 | ai:claude
/// TASK-1482: known operator-local *presentation* env vars — how output
/// renders (format pin, agent-mode force, glyph profile, notice quieting) —
/// that must NOT leak from the launching shell into a spawned agent by
/// default. The child session decides its own output mode (its own TTY, its
/// own piping) rather than inheriting the parent's. Keep in sync with the
/// rows these vars have in `docs/environment-variables.md` and with the
/// `[agents] inherit_env` doc in `docs/cli/06-roles-sessions.md`.
pub(crate) const PRESENTATION_ENV_VARS: &[&str] = &[
    "AIDA_OUTPUT_FORMAT",
    "AIDA_AGENT_OUTPUT",
    "AIDA_GLYPHS",
    "AIDA_QUIET",
    "AIDA_PUSH_QUIET",
];

/// TASK-1482: which of `PRESENTATION_ENV_VARS` a launch will strip vs. keep,
/// computed against a snapshot of the parent environment. Both lists only
/// ever name a var that was actually PRESENT in the parent — an unset var is
/// neither stripped nor kept, since there is nothing to propagate either way.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PresentationEnvPolicy {
    pub(crate) stripped: Vec<&'static str>,
    pub(crate) kept: Vec<&'static str>,
}

/// TASK-1482: pure classification of the presentation env vars against an
/// INJECTABLE snapshot of the parent environment (never `std::env::vars()`
/// called from inside this function) and the resolved `[agents] inherit_env`
/// keep-list. Callers pass `std::env::vars().collect()` for a real launch;
/// tests pass a synthetic map, so this is exercised without mutating the
/// process environment or needing the shared env lock.
// trace:TASK-1482 | ai:claude
pub(crate) fn classify_presentation_env(
    parent_env: &std::collections::HashMap<String, String>,
    keep: &[String],
) -> PresentationEnvPolicy {
    let mut policy = PresentationEnvPolicy::default();
    for var in PRESENTATION_ENV_VARS {
        if !parent_env.contains_key(*var) {
            continue;
        }
        if keep.iter().any(|k| k == var) {
            policy.kept.push(var);
        } else {
            policy.stripped.push(var);
        }
    }
    policy
}

/// TASK-1482: apply a computed policy to a `Command` about to spawn the
/// child. `Command` inherits the FULL parent environment by default, so a
/// kept var needs no action here — it's already inherited; a stripped var is
/// explicitly removed with `env_remove`, which overrides that default
/// inheritance for exactly that one key.
// trace:TASK-1482 | ai:claude
pub(crate) fn apply_presentation_env_policy(
    command: &mut std::process::Command,
    policy: &PresentationEnvPolicy,
) {
    for var in &policy.stripped {
        command.env_remove(var);
    }
}

/// TASK-1482: one-line human summary of a [`PresentationEnvPolicy`] for the
/// `--no-exec` preview and the `--show-context` launch-context body, so any
/// intentional output-mode inheritance is visible rather than silent.
// trace:TASK-1482 | ai:claude
pub(crate) fn describe_presentation_env(policy: &PresentationEnvPolicy) -> String {
    if policy.stripped.is_empty() && policy.kept.is_empty() {
        return "none set in the launching shell".to_string();
    }
    let mut parts = Vec::new();
    if !policy.stripped.is_empty() {
        parts.push(format!(
            "{} stripped (child decides its own output mode)",
            policy.stripped.join(", ")
        ));
    }
    if !policy.kept.is_empty() {
        parts.push(format!(
            "{} kept ([agents] inherit_env opt-in)",
            policy.kept.join(", ")
        ));
    }
    parts.join("; ")
}

/// TASK-1482: resolve the launch's `PresentationEnvPolicy` against the REAL
/// process environment — the one production call site `classify_presentation_env`
/// feeds from; every other caller (tests, the pure classifier) supplies its
/// own injectable map instead.
// trace:TASK-1482 | ai:claude
pub(crate) fn resolve_presentation_env_policy(
    project_root: &std::path::Path,
) -> Result<PresentationEnvPolicy> {
    let keep = load_agents_inherit_env(project_root)?;
    let parent_env: std::collections::HashMap<String, String> = std::env::vars().collect();
    Ok(classify_presentation_env(&parent_env, &keep))
}

/// TASK-1482: resolve `[agents] inherit_env` — the explicit, documented
/// opt-in that preserves selected presentation env vars (see
/// `PRESENTATION_ENV_VARS`) from the launching shell into the spawned agent
/// despite the default strip. Same user-base/project precedence as
/// `[agents] bypass`/`contained`: when the project `.aida/agents.toml` sets
/// the key at all, it REPLACES (not merges with) the global
/// `~/.aida/agents.toml` list — mirroring the existing bool "last one wins"
/// rule extended to an array. Naming a var here that isn't one of
/// `PRESENTATION_ENV_VARS` is a harmless no-op: this knob only ever restores
/// inheritance for vars this task strips, it doesn't grant a new one.
// trace:TASK-1482 | ai:claude
pub(crate) fn load_agents_inherit_env(project_root: &std::path::Path) -> Result<Vec<String>> {
    let mut keep = Vec::new();
    if let Some(home) = aida_home_dir() {
        if let Some(v) =
            read_agents_string_array_from_file(&home.join(".aida/agents.toml"), "inherit_env")?
        {
            keep = v;
        }
    }
    if let Some(v) =
        read_agents_string_array_from_file(&project_root.join(".aida/agents.toml"), "inherit_env")?
    {
        keep = v;
    }
    Ok(keep)
}

// trace:TASK-1482 | ai:claude
pub(crate) fn read_agents_string_array_from_file(
    path: &std::path::Path,
    key: &str,
) -> Result<Option<Vec<String>>> {
    let Some(value) = parse_agents_toml(path)? else {
        return Ok(None);
    };
    Ok(value
        .get("agents")
        .and_then(|agents| agents.get(key))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        }))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentPermissionPosture {
    Native,
    Contained,
    Bypass,
}

impl AgentPermissionPosture {
    pub(crate) fn agents_bypass(self) -> bool {
        matches!(self, Self::Bypass)
    }
}

/// Initialize the human's fail-closed choice for supervised bypass launches.
// trace:TASK-1500 | ai:codex
pub(crate) fn maybe_prompt_confirm_bypass() -> Result<()> {
    let Some(home) = aida_home_dir() else {
        return Ok(());
    };
    let path = home.join(".aida/config.toml");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if bypass_confirm::has_user_setting(&existing) {
        return Ok(());
    }
    if !authority_stdin_is_terminal() || !authority_stdout_is_terminal() {
        return Ok(());
    }
    eprint!("\nAsk before launching agents with permission prompts turned off (bypass)? [Y/n] ");
    use std::io::Write as _;
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut answer).is_err() {
        return Ok(());
    }
    let value = match answer.trim().to_ascii_lowercase().as_str() {
        "" | "y" | "yes" => true,
        "n" | "no" => false,
        _ => return Ok(()),
    };
    config_edit::set_kv(
        &path,
        "agents",
        "confirm_bypass",
        toml_edit::Value::from(value),
    )?;
    if !value {
        eprintln!(
            "  Warning: bypass confirmation is off in {}; bypass launches will not ask.",
            path.display()
        );
    }
    Ok(())
}

/// TASK-698: first-machine-setup prompt for the agent permission posture.
/// Surfaces the STORY-495 / STORY-567 posture knobs at `aida init` so the
/// operator discovers them during onboarding rather than after an agent
/// unexpectedly prompts. Writes the chosen posture to GLOBAL config:
/// `~/.aida/agents.toml`, plus `~/.codex/config.toml` for contained
/// Codex-native sandbox settings.
///
/// Guards (all must hold to prompt):
///   - `~/.aida/agents.toml` is absent — idempotent; an existing file is
///     never prompted-over or overwritten (respect the user's config).
///   - stdin AND stdout are TTYs — non-interactive init never prompts and
///     leaves the native (faithful) default in place.
///
/// Default selection is **native** (bypass = false) — safe-by-default,
/// consistent with STORY-495's faithful-launcher philosophy. Bypass requires
/// an explicit pick. "Decide later" writes nothing, so a future `aida init`
/// re-surfaces the prompt.
// trace:TASK-1233 | ai:codex
pub(crate) fn maybe_prompt_agent_posture() -> Result<()> {
    let Some(home) = aida_home_dir() else {
        return Ok(());
    };
    let path = home.join(".aida/agents.toml");
    // Idempotent: never prompt or overwrite an existing config.
    if path.exists() {
        return Ok(());
    }
    // TTY-gated: non-interactive init writes nothing (native default).
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(());
    }

    eprintln!();
    eprintln!("{}", "Machine setup — agent permission posture".bold());
    eprintln!(
        "  How should agents launched by `{}` handle permissions?",
        "aida agent new".cyan()
    );
    eprintln!(
        "    {}  Native  — each tool's own default (Claude prompts)  [default]",
        "1)".bold()
    );
    eprintln!(
        "    {}  Contained — no prompts, Codex workspace-write sandbox",
        "2)".bold()
    );
    eprintln!(
        "    {}  Bypass  — skip all prompts (trusted / autonomous workflows)",
        "3)".bold()
    );
    eprintln!(
        "    {}  Decide later — ask again on the next init",
        "4)".bold()
    );
    eprint!("  Choose [1]: ");
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();

    let mut answer = String::new();
    if std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut answer).is_err() {
        // Treat read failure as "decide later" — write nothing.
        eprintln!(
            "  {} no choice read; leaving native default in place.",
            "Note:".dimmed()
        );
        return Ok(());
    }

    let posture = match answer.trim() {
        // Empty (bare Enter) and "1" both select the safe native default.
        "" | "1" => AgentPermissionPosture::Native,
        "2" => AgentPermissionPosture::Contained,
        "3" => AgentPermissionPosture::Bypass,
        "4" => {
            eprintln!(
                "  {} no agent posture written; rerun `aida init` to set it.",
                "Note:".dimmed()
            );
            return Ok(());
        }
        other => {
            eprintln!(
                "  {} unrecognized choice {:?}; leaving native default in place.",
                "Note:".dimmed(),
                other
            );
            return Ok(());
        }
    };

    write_global_agents_permission_posture(&path, posture)?;
    match posture {
        AgentPermissionPosture::Native => eprintln!(
            "  {} agents will keep their native posture ({} in ~/.aida/agents.toml).",
            "+".green(),
            "[agents] bypass = false".cyan()
        ),
        AgentPermissionPosture::Contained => eprintln!(
            "  {} agents will run contained ({} in ~/.aida/agents.toml; Codex sandbox in ~/.codex/config.toml).",
            "+".green(),
            "[agents] contained = true".cyan()
        ),
        AgentPermissionPosture::Bypass => eprintln!(
            "  {} agents will run with permissions bypassed ({} in ~/.aida/agents.toml).",
            "+".green(),
            "[agents] bypass = true".cyan()
        ),
    }
    Ok(())
}

// trace:TASK-1233 | ai:codex
pub(crate) fn write_global_agents_permission_posture(
    path: &std::path::Path,
    posture: AgentPermissionPosture,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    if matches!(posture, AgentPermissionPosture::Contained) {
        config_cmd::apply_permission_posture(
            std::path::Path::new("."),
            cli::ConfigPermissionTier::Contained,
            config_cmd::PermissionPostureScope::User,
        )?;
        return Ok(());
    }
    let body = format!(
        "# Per-agent launch defaults for `aida agent new` (machine-global).\n\
         #\n\
         # Uniform permission-bypass knob (STORY-495). When `bypass = true`,\n\
         # every supervised launch (`aida agent new`, `aida session new`,\n\
         # `aida session start --launch`, `aida queue work`) runs with\n\
         # permissions bypassed (Claude: `--permission-mode=bypassPermissions`).\n\
         # When `false`, launchers are faithful: they inject no permission flag,\n\
         # so each agent keeps its native posture (Claude prompts).\n\
         #\n\
         # Set during `aida init` first-machine setup (TASK-698). Edit freely.\n\
         [agents]\n\
         bypass = {}\n",
        posture.agents_bypass()
    );
    // trace:STORY-4487 | ai:claude — after the answer; never over a file made meanwhile.
    let _lock = config_cmd::lock_user_agents(path)?;
    let (created, shown) = (std::fs::symlink_metadata(path).is_ok(), path.display());
    anyhow::ensure!(
        !created,
        "{shown} was created meanwhile; nothing was written"
    );
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(path, body)
        .with_context(|| format!("writing agent permission posture {}", path.display()))?;
    Ok(())
}

pub(crate) fn read_agents_bypass_from_file(path: &std::path::Path) -> Result<Option<bool>> {
    read_agents_bool_from_file(path, "bypass")
}

/// `[agents.roles.<role>] contained = false` in the user's `~/.aida/agents.toml`
/// marks a seat role as uncontained: `aida agent new --role <role>` then
/// launches it as an explicit bypass would, for every vendor. A project
/// `.aida/agents.toml` may set the key to `true` to keep a role contained; a
/// project `false` is ignored, so an untrusted checkout cannot drop the sandbox.
// trace:STORY-HOME-1113 | ai:claude
pub(crate) fn load_role_uncontained(project_root: &std::path::Path, role: &str) -> Result<bool> {
    let (user, project) = role_contained(project_root, role)?;
    if project == Some(false) {
        let project_path = project_root.join(".aida/agents.toml");
        eprintln!(
            "note: ignoring `[agents.roles.{role}] contained = false` in {}: only ~/.aida/agents.toml can turn containment off",
            project_path.display()
        );
    }
    Ok(role_uncontained_from(user, project))
}

/// What the user's and the project's file say about `role`.
// trace:STORY-HOME-1113 | ai:claude
fn role_contained(
    project_root: &std::path::Path,
    role: &str,
) -> Result<(Option<bool>, Option<bool>)> {
    let user = match aida_home_dir() {
        Some(home) => role_contained_in(&home.join(".aida/agents.toml"), role)?,
        None => None,
    };
    let project = role_contained_in(&project_root.join(".aida/agents.toml"), role)?;
    Ok((user, project))
}

/// The user turns a role uncontained; the project can only keep it contained.
// trace:STORY-HOME-1113 | ai:claude
pub(crate) fn role_uncontained_from(user: Option<bool>, project: Option<bool>) -> bool {
    user == Some(false) && project != Some(true)
}

/// One role named under `[agents.roles]` in either agents.toml.
// trace:STORY-4487 | ai:claude
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct RoleContainment {
    pub role: String,
    pub user: Option<bool>,
    pub project: Option<bool>,
    pub uncontained: bool,
}

/// Every role the user's or the project's agents.toml names, sorted, with what
/// each file says and whether the role launches uncontained. Prints nothing.
// trace:STORY-4487 | ai:claude
pub(crate) fn role_containment_rows(
    project_root: &std::path::Path,
) -> Result<Vec<RoleContainment>> {
    // trace:STORY-4487 | ai:claude — each file is parsed once, here: [user, project].
    let read = |path: Option<std::path::PathBuf>| {
        path.map(|p| parse_agents_toml(&p).map(|value| (p, value)))
            .transpose()
    };
    let files = [
        read(aida_home_dir().map(|home| home.join(".aida/agents.toml")))?,
        read(Some(project_root.join(".aida/agents.toml")))?,
    ];
    let roles: std::collections::BTreeSet<_> = (files.iter().flatten())
        .filter_map(|(_, value)| value.as_ref()?.get("agents")?.get("roles")?.as_table())
        .flat_map(|table| table.keys().cloned())
        .collect();
    roles
        .into_iter()
        .map(|role| {
            let [user, project] = files.each_ref().map(|file| match file {
                Some((path, value)) => role_contained_value(value.as_ref(), path, &role),
                None => Ok(None),
            });
            let (user, project) = (user?, project?);
            let uncontained = role_uncontained_from(user, project);
            Ok(RoleContainment {
                role,
                user,
                project,
                uncontained,
            })
        })
        .collect()
}

/// What agents.toml says about containment, for a supervisor that relaunches
/// a seat with the settings it read at its own start.
// trace:BUG-2996 | ai:claude
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ContainmentSettings {
    pub(crate) contained: bool,
    pub(crate) role_uncontained: bool,
    pub(crate) bypass: bool,
}

// trace:BUG-2996 | ai:claude
impl ContainmentSettings {
    /// `role` is the seat's role, if its table applies to this launch.
    pub(crate) fn read(project_root: &std::path::Path, role: Option<&str>) -> Result<Self> {
        Ok(Self::read_with_alias(project_root, role)?.0)
    }

    /// Also whether `[contained] enable` decided `contained`; never compared.
    pub(crate) fn read_with_alias(
        project_root: &std::path::Path,
        role: Option<&str>,
    ) -> Result<(Self, bool)> {
        let (contained, alias) = contained_and_alias(project_root)?;
        let settings = Self {
            contained,
            role_uncontained: match role {
                Some(role) => {
                    let (user, project) = role_contained(project_root, role)?;
                    role_uncontained_from(user, project)
                }
                None => false,
            },
            bypass: load_agents_bypass(project_root)?,
        };
        Ok((settings, alias))
    }

    /// A launch's state for `role` and the setting that decides it, role table first.
    // trace:STORY-4484 | ai:claude
    pub(crate) fn launch_state(&self, role: &str, alias: bool) -> (&'static str, Option<String>) {
        let off = format!("[agents.roles.{role}] contained = false");
        let on = "[contained] enable = true in .aida/config.toml"; // trace:STORY-4484 | ai:claude
        let (state, source) = match (self.role_uncontained, self.bypass, self.contained) {
            (true, ..) => ("uncontained", off),
            (_, true, true) if alias => {
                ("conflict", "[agents] bypass and [contained] enable".into())
            }
            (_, true, true) => ("conflict", "[agents]".into()),
            (_, false, true) if alias => ("contained", on.into()),
            (_, false, true) => ("contained", "[agents] contained = true".into()),
            (_, true, false) => ("bypass", "[agents] bypass = true".into()),
            _ => return ("native", None),
        };
        (state, Some(source))
    }
}

/// What a launch says when `[agents] bypass` and `contained` are both true.
pub(crate) const POSTURE_CONFLICT: &str =
    "[agents] bypass and [agents] contained are mutually exclusive launch postures";

/// The line for a seat that started with `started` and is relaunched while the
/// settings are `now`; none when nothing changed. The relaunch keeps the old
/// ones either way. The line leaves out the launch command, whose prompt may
/// be private.
// trace:BUG-2996 | ai:claude
pub(crate) fn containment_notice(
    started: &Result<ContainmentSettings>,
    now: &Result<ContainmentSettings>,
    role: Option<&str>,
) -> Option<String> {
    let (old, new) = match (started, now) {
        (Ok(old), Ok(new)) if old == new => return None,
        (Ok(old), Ok(new)) => (old, new),
        (_, Err(error)) | (Err(error), _) => {
            return Some(format!(
                "containment: cannot tell whether the settings changed, so this seat keeps the \
                 ones it has: {error:#}"
            ))
        }
    };
    let role_key = format!("contained for role {}", role.unwrap_or_default());
    let changes: Vec<_> = [
        ("contained", old.contained, new.contained),
        (&role_key, !old.role_uncontained, !new.role_uncontained),
        ("bypass", old.bypass, new.bypass),
    ]
    .into_iter()
    .filter(|(_, old, new)| old != new)
    .map(|(key, old, new)| format!("{key}: {old} -> {new}"))
    .collect();
    Some(format!(
        "containment: the settings changed since this seat started ({}). The seat keeps the \
         old ones. To use the new ones, exit it and start it again the way you started it.",
        changes.join(", ")
    ))
}

// trace:STORY-HOME-1113 | ai:claude
pub(crate) fn role_contained_in(path: &std::path::Path, role: &str) -> Result<Option<bool>> {
    role_contained_value(parse_agents_toml(path)?.as_ref(), path, role)
}

/// `[agents.roles.<role>] contained` in the already parsed `value` of `path`.
// trace:STORY-4487 | ai:claude
fn role_contained_value(
    value: Option<&toml::Value>,
    path: &std::path::Path,
    role: &str,
) -> Result<Option<bool>> {
    let Some(found) = value
        .and_then(|value| value.get("agents"))
        .and_then(|agents| agents.get("roles"))
        .and_then(|roles| roles.get(role))
        .and_then(|entry| entry.get("contained"))
    else {
        return Ok(None);
    };
    match found.as_bool() {
        Some(b) => Ok(Some(b)),
        None => anyhow::bail!(
            "`[agents.roles.{role}] contained` in {} must be a boolean (true or false), but is {}",
            path.display(),
            agents_toml_type_name(found)
        ),
    }
}

pub(crate) fn read_agents_bool_from_file(
    path: &std::path::Path,
    key: &str,
) -> Result<Option<bool>> {
    let Some(value) = parse_agents_toml(path)? else {
        return Ok(None);
    };
    // BUG-2146 (#2665 review): a key that is PRESENT but not a boolean is an
    // error, not a miss. `as_bool()` alone read `contained = "true"` or
    // `contained = 1` as absent, so the posture silently fell back to
    // uncontained — the same fail-open TASK-1558 closed for the string reader.
    // trace:BUG-2146 | ai:claude
    let Some(found) = value.get("agents").and_then(|agents| agents.get(key)) else {
        return Ok(None);
    };
    match found.as_bool() {
        Some(b) => Ok(Some(b)),
        None => anyhow::bail!(
            "`[agents] {key}` in {} must be a boolean (true or false), but is {} — \
             fix the value (or remove the key to take the default) and retry",
            path.display(),
            agents_toml_type_name(found)
        ),
    }
}

/// Trusted per-vendor boundary; absence preserves legacy refusal.
// trace:TASK-2631 | ai:codex
pub(crate) fn load_contained_vendor(
    root: &std::path::Path,
    vendor: &str,
) -> Result<Option<String>> {
    // A branch must never grant itself permission to bypass AIDA containment.
    // Only the reviewed default-branch config can opt a vendor into native mode.
    contained_vendor_in_trusted_body(
        crate::trusted_config::read_trusted_config_toml(root).as_deref(),
        vendor,
    )
}

/// [`load_contained_vendor`]'s parser over an already-read trusted body, so a
/// caller that must tell "the trusted sha is unresolvable" apart from "no
/// config at the trusted sha" (`None` body) resolves the sha itself.
// trace:TASK-2708 | ai:claude
pub(crate) fn contained_vendor_in_trusted_body(
    body: Option<&str>,
    vendor: &str,
) -> Result<Option<String>> {
    let Some(body) = body else {
        return Ok(None);
    };
    let cfg: toml::Value =
        toml::from_str(body).context("parsing trusted containment vendor config")?;
    let Some(vendors) = cfg.get("contained").and_then(|v| v.get("vendors")) else {
        return Ok(None);
    };
    let table = vendors
        .as_table()
        .ok_or_else(|| anyhow::anyhow!("[contained.vendors] in trusted config must be a table"))?;
    // Antigravity answers to either key, and setting both is ambiguous, so it
    // refuses. Only Antigravity may record "none". trace:STORY-HOME-1053 | ai:claude
    use crate::vendors::agy_policy;
    let agy = agy_policy::KEYS.contains(&vendor);
    let keys: &[&str] = if agy {
        &agy_policy::KEYS
    } else {
        std::slice::from_ref(&vendor)
    };
    let mut found = keys.iter().filter_map(|key| Some((*key, table.get(*key)?)));
    let Some((key, value)) = found.next() else {
        return Ok(None);
    };
    anyhow::ensure!(
        found.next().is_none(),
        "[contained.vendors] in trusted config sets both {}; keep one",
        agy_policy::KEYS.join(" and ")
    );
    match value.as_str() {
        Some(value @ ("aida" | "native")) => Ok(Some(value.to_string())),
        Some(value) if agy && value == agy_policy::UNCONTAINED => Ok(Some(value.to_string())),
        _ if agy => anyhow::bail!(
            "[contained.vendors] {key} in trusted config must be \"aida\", \"native\" or \"none\""
        ),
        _ => anyhow::bail!(
            "[contained.vendors] {key} in trusted config must be \"aida\" or \"native\""
        ),
    }
}

/// The operator's standing choice to start Antigravity without containment,
/// read only from the pushed default-branch config. No origin ref, no config
/// there, or any other value yields `None`; an unreadable or ambiguous config
/// is an error, so the caller refuses.
// trace:STORY-HOME-1053 | ai:claude
pub(crate) fn trusted_agy_uncontained_consent(
    root: &std::path::Path,
) -> Result<Option<crate::events::ConfigConsent>> {
    agy_uncontained_consent(root, true)
}

/// The same reading from local refs only, for diagnostics.
// trace:STORY-4076 | ai:claude
pub(crate) fn local_agy_uncontained_consent(
    root: &std::path::Path,
) -> Result<Option<crate::events::ConfigConsent>> {
    agy_uncontained_consent(root, false)
}

#[cfg(test)]
thread_local! {
    pub(crate) static STORY_4076_AFTER_LOOKUP: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

fn agy_uncontained_consent(
    root: &std::path::Path,
    ask_origin: bool,
) -> Result<Option<crate::events::ConfigConsent>> {
    use crate::trusted_config::{consent_config_at_sha, consent_default_branch_sha};
    let Some(commit) = consent_default_branch_sha(root, ask_origin) else {
        return Ok(None);
    };
    // A test seam after the lookup. trace:STORY-4076 | ai:claude
    #[cfg(test)]
    if let Some(hook) = STORY_4076_AFTER_LOOKUP.take() {
        hook();
    }
    let body = consent_config_at_sha(root, &commit).map_err(anyhow::Error::msg)?;
    let vendor = crate::vendors::agy_policy::KEYS[0];
    let setting = contained_vendor_in_trusted_body(body.as_deref(), vendor)?;
    if setting.as_deref() != Some(crate::vendors::agy_policy::UNCONTAINED) {
        return Ok(None);
    }
    let path = crate::trusted_config::CONFIG_RELPATH.into();
    Ok(Some(crate::events::ConfigConsent { path, commit }))
}

// trace:BUG-2510 | ai:codex
fn validate_env_passthrough(value: &toml::Value) -> Result<()> {
    let Some(vendors) = value.get("vendors") else {
        return Ok(());
    };
    let vendors = vendors.as_table().context("[vendors] must be a table")?;
    for (vendor, config) in vendors {
        let Some(raw) = config.get("env_passthrough") else {
            continue;
        };
        let names = raw.as_array().with_context(|| {
            format!(
                "[vendors.{vendor}] env_passthrough must be an array of exact environment names"
            )
        })?;
        for name in names {
            let name = name
                .as_str()
                .context("env_passthrough entries must be strings")?;
            let mut bytes = name.bytes();
            let valid = bytes
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
                && !name.starts_with("AIDA_");
            anyhow::ensure!(valid, "[vendors.{vendor}] env_passthrough requires exact environment names and forbids AIDA_* names");
        }
    }
    Ok(())
}

/// User defaults followed by a project replacement, including an explicit empty list.
// trace:BUG-2510 | ai:codex
pub(crate) fn load_vendor_env_passthrough(
    root: &std::path::Path,
    vendor: &str,
) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for path in aida_home_dir()
        .map(|home| home.join(".aida/agents.toml"))
        .into_iter()
        .chain([root.join(".aida/agents.toml")])
    {
        let Some(value) = parse_agents_toml(&path)? else {
            continue;
        };
        if let Some(raw) = value
            .get("vendors")
            .and_then(|v| v.get(vendor))
            .and_then(|v| v.get("env_passthrough"))
        {
            names = raw
                .as_array()
                .expect("validated array")
                .iter()
                .map(|v| v.as_str().expect("validated name").to_owned())
                .collect();
        }
    }
    Ok(names)
}

#[cfg(test)]
mod env_passthrough_tests {
    // trace:BUG-2510 | ai:codex
    #[test]
    fn env_passthrough_config_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        for raw in [
            r#"["XAIAA_*"]"#,
            r#"["AIDA_ROLE"]"#,
            r#"["AIDA_*"]"#,
            r#"[""]"#,
            r#"["BAD-NAME"]"#,
            "[42]",
            "true",
        ] {
            std::fs::write(&path, format!("[vendors.codex]\nenv_passthrough = {raw}\n")).unwrap();
            assert!(super::parse_agents_toml(&path).is_err(), "{raw}");
        }
        std::fs::write(
            &path,
            "[vendors.codex]\nenv_passthrough = ['XAIAA_API_KEY']\n",
        )
        .unwrap();
        assert!(super::parse_agents_toml(&path).unwrap().is_some());
    }
}

#[cfg(all(test, unix))]
mod read_agents_toml_tests {
    // trace:BUG-2996 | ai:claude
    use super::{parse_agents_toml, AgentsSnapshot};
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn bug_2996_a_snapshot_keeps_the_last_valid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (path, other) = (dir.path().join("a"), dir.path().join("b"));
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        let read = || parse_agents_toml(&path).map(|value| value.map(|v| v["a"].as_integer()));
        write("a = 1");
        let snapshot = AgentsSnapshot::start();
        assert_eq!(read().unwrap(), Some(Some(1)));
        assert!(parse_agents_toml(&other).unwrap().is_none());
        write("a = 2");
        drop(AgentsSnapshot::start());
        assert_eq!(read().unwrap(), Some(Some(1)), "an inner one ends nothing");
        snapshot.refresh(|| Ok(())).unwrap();
        assert_eq!(read().unwrap(), Some(Some(2)));
        snapshot.mark_used();

        // No child started with this one, so nothing falls back on it.
        write("a = 3");
        snapshot.refresh(|| Ok(())).unwrap();
        assert_eq!(read().unwrap(), Some(Some(3)));
        let refused = snapshot.refresh(|| Err::<(), _>(anyhow::anyhow!("wrong type")));
        assert!(refused.is_err());
        assert_eq!(read().unwrap(), Some(Some(2)));

        // Nor on a file that only the refused ones needed.
        let extra = dir.path().join("extra");
        std::fs::write(&extra, "a = 1").unwrap();
        let refused = snapshot.refresh(|| {
            parse_agents_toml(&extra)?;
            Err::<(), _>(anyhow::anyhow!("wrong type"))
        });
        assert!(refused.is_err());
        std::fs::remove_file(&extra).unwrap();
        assert!(parse_agents_toml(&extra).unwrap().is_none());

        // One invalid file keeps all of them.
        std::fs::write(&other, "[").unwrap();
        assert!(snapshot.refresh(|| Ok(())).is_err());
        assert_eq!(read().unwrap(), Some(Some(2)));
        assert!(parse_agents_toml(&other).unwrap().is_none());
        drop(snapshot);
        assert_eq!(read().unwrap(), Some(Some(3)));
        // A new launch has nothing to fall back on.
        let _launch = AgentsSnapshot::start();
        assert!(parse_agents_toml(&other).is_err());
        assert!(parse_agents_toml(&other).is_err());
    }

    #[test]
    fn bug_2996_the_notice_names_the_error_that_is_there_now() {
        let [old, now] = ["old", "now"].map(|error| Err(anyhow::anyhow!("{error} error")));
        let notice = super::containment_notice(&old, &now, None).unwrap();
        assert!(notice.ends_with(": now error"), "{notice}");
    }

    #[test]
    fn bug_2996_only_a_missing_file_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let error = |name: &str| format!("{:#}", parse_agents_toml(&at(name)).unwrap_err());

        assert!(parse_agents_toml(&at("missing")).unwrap().is_none());
        std::fs::write(at("file"), "[agents]\nbypass = true\n").unwrap();
        assert!(parse_agents_toml(&at("file/below")).unwrap().is_none());
        symlink(at("file"), at("link")).unwrap();
        for name in ["file", "link"] {
            let value = parse_agents_toml(&at(name)).unwrap().unwrap();
            assert_eq!(value["agents"]["bypass"].as_bool(), Some(true), "{name}");
        }
        symlink("/dev/null", at("hidden")).unwrap();
        assert!(parse_agents_toml(&at("hidden")).unwrap().is_some());

        std::fs::create_dir(at("locked")).unwrap();
        let allow = |mode| std::fs::set_permissions(at("locked"), PermissionsExt::from_mode(mode));
        allow(0o000).unwrap();
        // Root can search any folder.
        if at("locked/file").symlink_metadata().unwrap_err().kind()
            == std::io::ErrorKind::PermissionDenied
        {
            let error = error("locked/file");
            assert!(error.contains(&at("locked/file").display().to_string()));
            assert!(error.contains("folders that you can open"), "{error}");
            assert!(error.contains("denied"), "{error}");
        }
        allow(0o700).unwrap();
    }

    /// In a thread of its own, so that a reader that waits fails the test.
    #[test]
    fn bug_2996_a_pipe_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("agents.toml");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (send, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(parse_agents_toml(&pipe).unwrap_err()));
        let error = answer.recv_timeout(std::time::Duration::from_secs(30));
        assert!(format!("{:#}", error.unwrap()).contains("it is a pipe"));
    }
}

#[cfg(test)]
mod role_containment_tests {
    // trace:STORY-HOME-1113 | ai:claude
    use super::{role_contained_in, role_uncontained_from};

    #[test]
    fn only_the_user_turns_a_role_uncontained() {
        assert!(role_uncontained_from(Some(false), None));
        assert!(role_uncontained_from(Some(false), Some(false)));
        assert!(!role_uncontained_from(Some(false), Some(true)));
        assert!(!role_uncontained_from(None, Some(false)));
        assert!(!role_uncontained_from(Some(true), None));
        assert!(!role_uncontained_from(None, None));
    }

    #[test]
    fn reads_the_role_table_and_refuses_a_non_boolean() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        std::fs::write(
            &path,
            "[agents]\ncontained = true\n[agents.roles.advisor]\ncontained = false\n[agents.roles.implementer]\ncontained = true\n",
        )
        .unwrap();
        assert_eq!(role_contained_in(&path, "advisor").unwrap(), Some(false));
        assert_eq!(role_contained_in(&path, "implementer").unwrap(), Some(true));
        assert_eq!(role_contained_in(&path, "product").unwrap(), None);
        std::fs::write(&path, "[agents.roles.advisor]\ncontained = \"no\"\n").unwrap();
        assert!(role_contained_in(&path, "advisor").is_err());
    }
}
