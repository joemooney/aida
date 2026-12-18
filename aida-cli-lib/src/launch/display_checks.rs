//! The checks that decide whether an attended contained Claude seat may get
//! DISPLAY, WAYLAND_DISPLAY and XAUTHORITY. They read the launch argv and
//! files only: no process is started and no connection is opened here. Any
//! fact that is missing, unreadable or of an unexpected type fails.
// trace:STORY-3597 | ai:claude

use std::io::{sink, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::LaunchContext;
use crate::contained_boundary::{
    path_deny_rules, write_allow_rules, HOOK_SETTINGS_MAX_READ, WRITE_TOOLS,
};

/// The answer of the display socket probe, given by a closure so tests can
/// give each. Production answers `Unknown` until the probe exists.
#[allow(dead_code)] // Blocked and Open come with the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    Blocked,
    Open,
    Unknown,
}

/// The first check that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotAttended,
    SettingOff,
    Settings,
    ProjectFiles,
    EditDeny,
    Display,
    Probe,
}

impl Refusal {
    /// The line a launch prints when the setting is on and a check failed;
    /// none for a launch that is no candidate or whose user turned paste off.
    // trace:STORY-3597 | ai:claude
    pub(crate) fn line(self) -> Option<String> {
        match self {
            Self::NotAttended | Self::SettingOff => None,
            _ => Some(format!("image paste off in this seat: {}", self.text())),
        }
    }

    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::NotAttended => "not a contained seat in the foreground of a terminal",
            Self::SettingOff => "image paste is turned off",
            Self::Settings => "the sandbox settings of this launch are not the expected ones",
            Self::ProjectFiles => "a project Claude settings file sets or hides sandbox settings",
            Self::EditDeny => "edits of the .claude folder are not denied for every write root",
            Self::Display => "DISPLAY does not name a local display",
            Self::Probe => "the sandbox was not shown to block the display",
        }
    }
}

/// Posture "aida" for this vendor is its own sandbox, set by `--settings`.
pub(crate) fn own_sandbox(ctx: &LaunchContext) -> bool {
    use aida_core::vendors::{profile, SandboxSupport};
    profile(ctx.vendor()).sandbox == SandboxSupport::LegacyAndShared
}

/// How the launch was started.
pub(crate) struct Attended<'a> {
    pub(crate) binary: &'a Path,
    pub(crate) terminal: bool,
    pub(crate) background: bool,
    pub(crate) role: Option<&'a str>,
    pub(crate) posture: &'a str,
}

/// `ctx` with the display variables when every check holds, else unchanged.
/// The only place that gives them to a contained seat. A refusal line goes
/// to `notice` best-effort: a failed write never stops the launch.
pub(crate) fn apply(
    mut ctx: LaunchContext,
    how: &Attended<'_>,
    probe: impl FnOnce(&LaunchContext) -> Probe,
    paste_images: impl FnOnce(&Path) -> bool,
    notice: &mut dyn std::io::Write,
) -> LaunchContext {
    let worktree = ctx.cwd().to_path_buf();
    match check(&ctx, how, &worktree, probe, paste_images) {
        Ok(()) => ctx.attended_display = true,
        // trace:STORY-3597 | ai:claude
        Err(refusal) => {
            if let Some(line) = refusal.line() {
                let _ = writeln!(notice, "{line}");
            }
        }
    }
    ctx
}

/// Only a terminal stderr: a gone or stalled pipe reader must not kill or block the launch.
// trace:STORY-3597 | ai:claude
pub(crate) fn terminal_notice(on: bool, w: &mut dyn Write) -> Box<dyn Write + '_> {
    on.then_some(w).map_or(Box::new(sink()), |w| Box::new(w))
}

/// The cheap facts run first, in order; the probe runs only when all hold.
pub(crate) fn check(
    ctx: &LaunchContext,
    how: &Attended<'_>,
    worktree: &Path,
    probe: impl FnOnce(&LaunchContext) -> Probe,
    paste_images: impl FnOnce(&Path) -> bool,
) -> Result<(), Refusal> {
    let terminal = how.terminal && ctx.program() == how.binary.as_os_str();
    let attended = Some(how.posture);
    if !ctx.attended_contained_claude(Some(terminal), how.background, how.role, attended) {
        return Err(Refusal::NotAttended);
    }
    // The project setting is read from the host's main checkout; none: off.
    // trace:STORY-3597 | ai:claude
    match ctx.host_main() {
        Some(host_main) if paste_images(host_main) => {}
        _ => return Err(Refusal::SettingOff),
    }
    let doc = settings(ctx.argv()).ok_or(Refusal::Settings)?;
    let roots = write_roots(&doc);
    let mut project = vec![worktree.to_path_buf()];
    project.extend(roots.iter().flatten().cloned());
    if !project.iter().all(|root| project_files_ok(root)) {
        return Err(Refusal::ProjectFiles);
    }
    match roots {
        Some(roots) if !roots.is_empty() && edit_deny_ok(&doc, &roots) => {}
        _ => return Err(Refusal::EditDeny),
    }
    if !display_ok(ctx.exec_context().environment().get("DISPLAY")) {
        return Err(Refusal::Display);
    }
    // trace:STORY-3597 | ai:claude
    match probe(ctx) {
        Probe::Blocked => Ok(()),
        Probe::Open | Probe::Unknown => Err(Refusal::Probe),
    }
}

/// Every value of `name` (`name X` or `name=X`) before any `--`.
fn flag_values<'a>(argv: &[&'a str], name: &str) -> Vec<Option<&'a str>> {
    let eq = format!("{name}=");
    let at = |i: usize| argv.get(i).copied();
    (0..argv.len())
        .filter_map(|i| match argv[i] {
            arg if arg == name => Some(at(i + 1)),
            arg => arg.strip_prefix(eq.as_str()).map(Some),
        })
        .collect()
}

/// The single `--settings` document when the argv and the document hold.
fn settings(argv: &[String]) -> Option<Value> {
    let argv: Vec<&str> = argv
        .iter()
        .map(String::as_str)
        .take_while(|a| *a != "--")
        .collect();
    let [Some(json)] = flag_values(&argv, "--settings")[..] else {
        return None;
    };
    let [Some("project")] = flag_values(&argv, "--setting-sources")[..] else {
        return None;
    };
    if argv.contains(&"--dangerously-skip-permissions")
        || flag_values(&argv, "--permission-mode").contains(&Some("bypassPermissions"))
    {
        return None;
    }
    let doc: Value = serde_json::from_str(json).ok()?;
    let sandbox = doc.as_object()?.get("sandbox")?;
    let is = |key: &str, want: bool| sandbox.get(key) == Some(&Value::Bool(want));
    (is("enabled", true)
        && is("failIfUnavailable", true)
        && is("allowUnsandboxedCommands", false)
        && !has_open_key(sandbox))
    .then_some(doc)
}

fn has_open_key(value: &Value) -> bool {
    const OPEN: [&str; 3] = [
        "allowUnixSockets",
        "allowAllUnixSockets",
        "excludedCommands",
    ];
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(key, value)| OPEN.contains(&key.as_str()) || has_open_key(value)),
        Value::Array(items) => items.iter().any(has_open_key),
        _ => false,
    }
}

/// The write roots of the document's write-tool allow rules; `None` when a
/// rule is not a string or cannot be turned back into exactly one root.
fn write_roots(doc: &Value) -> Option<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for rule in doc.get("permissions")?.get("allow")?.as_array()? {
        let rule = rule.as_str()?;
        let tool = rule.split('(').next().unwrap_or(rule).trim();
        if !WRITE_TOOLS.iter().any(|t| t.eq_ignore_ascii_case(tool)) {
            continue;
        }
        let inner = rule.strip_prefix(&format!("{tool}(/"))?;
        let root = PathBuf::from(inner.strip_suffix("/**)")?);
        if !write_allow_rules(std::slice::from_ref(&root))
            .iter()
            .any(|r| r == rule)
        {
            return None;
        }
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Some(roots)
}

/// `.claude/settings.json` and `.claude/settings.local.json` under `root` are
/// absent, empty, or a JSON object without a `sandbox` key.
fn project_files_ok(root: &Path) -> bool {
    ["settings.json", "settings.local.json"].iter().all(|name| {
        let path = root.join(".claude").join(name);
        let read = aida_core::seat_clone_detect::read_regular_file_result_with_limit;
        match read(&path, HOOK_SETTINGS_MAX_READ) {
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            Ok(body) if body.is_empty() => true,
            Ok(body) => serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|doc| doc.as_object().map(|map| !map.contains_key("sandbox")))
                .unwrap_or(false),
        }
    })
}

/// Every rule that denies edits of `<root>/.claude` and `<root>/.mcp.json`.
fn edit_deny_ok(doc: &Value, roots: &[PathBuf]) -> bool {
    let Some(deny) = doc["permissions"]["deny"].as_array() else {
        return false;
    };
    roots.iter().all(|root| {
        [".claude", ".mcp.json"].iter().all(|name| {
            let rules = path_deny_rules(&root.join(name));
            !rules.is_empty()
                && rules
                    .iter()
                    .all(|rule| deny.iter().any(|d| d.as_str() == Some(rule)))
        })
    })
}

/// Unset or empty, or `:N` / `:N.S` with digits only.
fn display_ok(display: Option<&std::ffi::OsStr>) -> bool {
    let Some(display) = display.filter(|d| !d.is_empty()) else {
        return true;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some(rest) = display.to_str().and_then(|d| d.strip_prefix(':')) else {
        return false;
    };
    match rest.split_once('.') {
        None => digits(rest),
        Some((number, screen)) => digits(number) && digits(screen),
    }
}

/// `[agents] paste_images`: `~/.aida/agents.toml`, default on; the project's
/// trusted default-branch config can only turn it off. Unreadable or
/// malformed means off. `host_main` is the host's main checkout.
pub(crate) fn paste_images(host_main: &Path) -> bool {
    let home = crate::aida_home_dir().map(|home| home.join(".aida/agents.toml"));
    paste_images_at(home.as_deref(), host_main)
}

/// As [`paste_images`] with the home file at `home`. The home file is read
/// once, without blocking, and only when it is a regular file under the limit.
pub(crate) fn paste_images_at(home: Option<&Path>, host_main: &Path) -> bool {
    paste_images_within(home, host_main, std::time::Duration::from_secs(5))
}

/// As [`paste_images_at`], with the project setting read within `limit`.
pub(crate) fn paste_images_within(
    home: Option<&Path>,
    host_main: &Path,
    limit: std::time::Duration,
) -> bool {
    let read = aida_core::seat_clone_detect::read_regular_file_result_with_limit;
    let home = match home.map(|path| read(path, HOOK_SETTINGS_MAX_READ)) {
        None => Err(()),
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Some(read) => read.map(Some).map_err(drop),
    };
    // The project setting, and the branch it is read from, come from local
    // objects only, within the time limit.
    // trace:STORY-3597 | ai:claude
    let project = crate::forge_lookup::with_forge_lookup_deadline(limit, || {
        crate::trusted_config::local_only_trusted_default_branch_sha(host_main)
            .ok_or(())
            .and_then(|sha| {
                crate::trusted_config::read_local_config_at_sha(host_main, &sha).map_err(drop)
            })
    });
    resolve_paste_images(home, project)
}

pub(crate) fn resolve_paste_images(
    home: Result<Option<String>, ()>,
    project: Result<Option<String>, ()>,
) -> bool {
    let value = |body: Option<String>| -> Result<Option<bool>, ()> {
        let Some(body) = body else { return Ok(None) };
        let doc: toml::Value = body.parse().map_err(drop)?;
        let Some(agents) = doc.get("agents") else {
            return Ok(None);
        };
        match agents.as_table().ok_or(())?.get("paste_images") {
            None => Ok(None),
            Some(v) => v.as_bool().map(Some).ok_or(()),
        }
    };
    let (Ok(home), Ok(project)) = (home.and_then(value), project.and_then(value)) else {
        return false;
    };
    home != Some(false) && project != Some(false)
}

#[cfg(test)]
#[path = "../tests/story_3597_display_checks_tests.rs"]
mod story_3597_display_checks_tests;
