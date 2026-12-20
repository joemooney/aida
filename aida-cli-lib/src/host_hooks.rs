//! Generic host-side lifecycle hooks for foreground AIDA agent sessions.
//!
//! Keeps terminal/multiplexer integrations (and any other host-side extensions)
//! completely out of core `aida`. Hooks are discovered strictly from an absolute
//! user-scoped config directory
//! (`${AIDA_HOOKS_DIR:-${XDG_CONFIG_HOME:-~/.config}/aida/hooks}/<event>.d/*`)
//! — never from repo-local `.aida/` and never from relative paths — and execute
//! on the host outside child sandboxes with session credentials scrubbed, stdio
//! suppressed, process-group timeout kills via [`crate::bounded_process`], and
//! a hard per-event wall-clock ceiling.
// trace:STORY-4419 | ai:antigravity

use aida_core::exec_context::Environment;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default per-hook execution timeout so one slow hook cannot stall launch or exit.
pub(crate) const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(2);

/// Hard total wall-clock ceiling across all hooks fired for a single event.
pub(crate) const MAX_EVENT_HOOK_BUDGET: Duration = Duration::from_secs(4);

/// Max stdout/stderr bytes drained per hook before killing a runaway hook.
const HOOK_OUTPUT_CAP_BYTES: u64 = 4096;

/// Host lifecycle events fired around foreground `aida agent new` sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostHookEvent {
    AgentLaunch,
    AgentExit,
}

impl HostHookEvent {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AgentLaunch => "agent-launch",
            Self::AgentExit => "agent-exit",
        }
    }

    pub(crate) const fn dir_name(self) -> &'static str {
        match self {
            Self::AgentLaunch => "agent-launch.d",
            Self::AgentExit => "agent-exit.d",
        }
    }
}

/// Normalized launch/exit metadata exported to host lifecycle hooks via `AIDA_*` env vars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentHookContext {
    pub(crate) project_root: PathBuf,
    pub(crate) project_name: String,
    pub(crate) agent_type: String,
    pub(crate) agent_name: String,
    pub(crate) role: Option<String>,
    pub(crate) seat: Option<String>,
    pub(crate) spec: Option<String>,
    pub(crate) pid: u32,
    pub(crate) exit_code: Option<i32>,
}

impl AgentHookContext {
    pub(crate) fn new(
        project_root: &Path,
        agent_type: &str,
        agent_name: &str,
        role: Option<&str>,
        seat: Option<&str>,
        spec: Option<&str>,
        pid: u32,
    ) -> Self {
        let project_name = project_root
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        Self {
            project_root: project_root.to_path_buf(),
            project_name,
            agent_type: agent_type.to_string(),
            agent_name: agent_name.to_string(),
            role: role
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            seat: seat
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            spec: spec
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            pid,
            exit_code: None,
        }
    }
}

/// RAII guard that fires `agent-launch` on entry and guarantees `agent-exit` fires
/// when the foreground agent exits (including on early errors).
pub(crate) struct AgentHookGuard {
    ctx: AgentHookContext,
    armed: bool,
}

impl AgentHookGuard {
    pub(crate) fn enter(ctx: AgentHookContext) -> Self {
        fire(HostHookEvent::AgentLaunch, &ctx);
        Self { ctx, armed: true }
    }

    pub(crate) fn finish(mut self, exit_code: Option<i32>) {
        self.armed = false;
        self.ctx.exit_code = exit_code;
        fire(HostHookEvent::AgentExit, &self.ctx);
    }
}

impl Drop for AgentHookGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.ctx.exit_code = None;
            fire(HostHookEvent::AgentExit, &self.ctx);
        }
    }
}

/// Returns `true` when `AIDA_NO_HOOKS` requests skipping host lifecycle hooks.
pub(crate) fn hooks_disabled_in(env: &Environment) -> bool {
    hooks_disabled_value(env.var("AIDA_NO_HOOKS").ok())
}

fn hooks_disabled_value(raw: Option<&str>) -> bool {
    let Some(val) = raw else {
        return false;
    };
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Resolve the user-scoped host hooks root directory using the repository's
/// captured [`Environment`] and [`aida_core::home::home_dir`] path.
///
/// Order: `AIDA_HOOKS_DIR` -> `${XDG_CONFIG_HOME}/aida/hooks` -> `${HOME}/.config/aida/hooks`.
/// Only absolute directories are accepted; repo-local `.aida/` is never inspected.
pub(crate) fn resolve_hooks_root() -> Option<PathBuf> {
    let env = Environment::capture();
    resolve_hooks_root_in(&env, aida_core::home::home_dir().as_deref())
}

pub(crate) fn resolve_hooks_root_in(
    env: &Environment,
    fallback_home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = env.get("AIDA_HOOKS_DIR").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(dir);
        return path.is_absolute().then_some(path);
    }
    if let Some(xdg) = env.get("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(xdg);
        if base.is_absolute() {
            return Some(base.join("aida").join("hooks"));
        }
        return None;
    }
    let home =
        aida_core::home::home_in(&|key| env.get(key).filter(|v| !v.is_empty()).map(PathBuf::from))
            .or_else(|| fallback_home.map(Path::to_path_buf))?;
    home.is_absolute()
        .then(|| home.join(".config").join("aida").join("hooks"))
}

/// Discover executable hook files in `<hooks_root>/<event>.d/`, sorted lexicographically.
/// Refuses non-absolute `hooks_root` paths.
pub(crate) fn discover_hooks(hooks_root: &Path, event: HostHookEvent) -> Vec<PathBuf> {
    if !hooks_root.is_absolute() {
        return Vec::new();
    }
    let dir = hooks_root.join(event.dir_name());
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<(OsString, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || !is_executable(&meta) {
            continue;
        }
        found.push((name, path));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, p)| p).collect()
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// Returns `true` for session authority keys and credential/secret environment
/// variables that must never be exposed to host lifecycle hooks.
pub(crate) fn should_scrub_hook_env_key(key: &OsStr) -> bool {
    let Some(name) = key.to_str() else {
        return true;
    };
    if aida_core::launch_policy::OWNED_KEYS
        .iter()
        .any(|(owned, _)| *owned == name)
        || aida_core::launch_policy::DROPPED_AIDA_KEYS.contains(&name)
    {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_CREDENTIAL")
        || upper.ends_with("_CREDENTIALS")
        || upper.ends_with("_GRANT")
        || upper.ends_with("_GRANT_FILE")
        || matches!(upper.as_str(), "AUTHORIZATION" | "COOKIE")
}

/// Fire a host lifecycle event using the captured environment, default user hooks
/// root, per-hook timeout, and total per-event wall-clock budget.
pub(crate) fn fire(event: HostHookEvent, ctx: &AgentHookContext) {
    let env = Environment::capture();
    if hooks_disabled_in(&env) {
        return;
    }
    let Some(root) = resolve_hooks_root_in(&env, aida_core::home::home_dir().as_deref()) else {
        return;
    };
    run_hooks_in_with_env(
        &root,
        event,
        ctx,
        &env,
        DEFAULT_HOOK_TIMEOUT,
        MAX_EVENT_HOOK_BUDGET,
    );
}

/// Execute all discovered hooks for `event` under `hooks_root` using `bounded_process`
/// (process-group timeout kills + ETXTBSY retry), scrubbed credentials, suppressed
/// stdio, and a total event budget ceiling.
pub(crate) fn run_hooks_in_with_env(
    hooks_root: &Path,
    event: HostHookEvent,
    ctx: &AgentHookContext,
    env: &Environment,
    per_hook_timeout: Duration,
    total_event_budget: Duration,
) {
    let deadline = Instant::now() + total_event_budget;
    for hook in discover_hooks(hooks_root, event) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let budget = per_hook_timeout.min(remaining);
        let cmd = build_hook_command(&hook, event, ctx, env);
        let _ = crate::bounded_process::command_output_with_timeout_capped(
            cmd,
            budget,
            HOOK_OUTPUT_CAP_BYTES,
        );
    }
}

fn build_hook_command(
    hook: &Path,
    event: HostHookEvent,
    ctx: &AgentHookContext,
    env: &Environment,
) -> Command {
    let mut cmd = Command::new(hook);
    cmd.stdin(Stdio::null()).env_clear();
    for (key, value) in env.to_pairs() {
        if !should_scrub_hook_env_key(&key) {
            cmd.env(key, value);
        }
    }
    cmd.env("AIDA_HOOK_EVENT", event.as_str())
        .env("AIDA_PROJECT_ROOT", &ctx.project_root)
        .env("AIDA_PROJECT_NAME", &ctx.project_name)
        .env("AIDA_AGENT_TYPE", &ctx.agent_type)
        .env("AIDA_AGENT_NAME", &ctx.agent_name)
        .env("AIDA_AGENT_PID", ctx.pid.to_string());

    apply_optional_env(&mut cmd, "AIDA_AGENT_ROLE", ctx.role.as_deref());
    apply_optional_env(&mut cmd, "AIDA_AGENT_SEAT", ctx.seat.as_deref());
    apply_optional_env(&mut cmd, "AIDA_AGENT_SPEC", ctx.spec.as_deref());
    let exit_code_str = match event {
        HostHookEvent::AgentExit => ctx.exit_code.map(|c| c.to_string()),
        HostHookEvent::AgentLaunch => None,
    };
    apply_optional_env(&mut cmd, "AIDA_AGENT_EXIT_CODE", exit_code_str.as_deref());
    cmd
}

fn apply_optional_env(cmd: &mut Command, key: &str, value: Option<&str>) {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => {
            cmd.env(key, v);
        }
        None => {
            cmd.env_remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn env_of(pairs: &[(&str, &str)]) -> Environment {
        Environment::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        )
    }

    #[cfg(unix)]
    fn write_script(path: &Path, body: &str, executable: bool) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn resolve_hooks_root_prefers_aida_hooks_dir_then_xdg_then_home_and_requires_absolute() {
        assert_eq!(
            resolve_hooks_root_in(
                &env_of(&[
                    ("AIDA_HOOKS_DIR", "/custom/hooks"),
                    ("XDG_CONFIG_HOME", "/xdg"),
                    ("HOME", "/home/u"),
                ]),
                None,
            ),
            Some(PathBuf::from("/custom/hooks"))
        );
        assert_eq!(
            resolve_hooks_root_in(
                &env_of(&[("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/home/u")]),
                None,
            ),
            Some(PathBuf::from("/xdg/aida/hooks"))
        );
        assert_eq!(
            resolve_hooks_root_in(&env_of(&[("HOME", "/home/u")]), None),
            Some(PathBuf::from("/home/u/.config/aida/hooks"))
        );
        assert_eq!(
            resolve_hooks_root_in(&env_of(&[]), Some(Path::new("/fallback/u"))),
            Some(PathBuf::from("/fallback/u/.config/aida/hooks"))
        );
        assert_eq!(resolve_hooks_root_in(&env_of(&[]), None), None);

        // Relative hook roots are always refused.
        assert_eq!(
            resolve_hooks_root_in(
                &env_of(&[
                    ("AIDA_HOOKS_DIR", "relative/hooks"),
                    ("XDG_CONFIG_HOME", "/xdg"),
                    ("HOME", "/home/u"),
                ]),
                Some(Path::new("/fallback/u")),
            ),
            None
        );
        assert_eq!(
            resolve_hooks_root_in(
                &env_of(&[("XDG_CONFIG_HOME", "relative/xdg"), ("HOME", "/home/u")]),
                Some(Path::new("/fallback/u")),
            ),
            None
        );
        assert_eq!(
            resolve_hooks_root_in(&env_of(&[("HOME", "relative/home")]), None),
            None
        );
    }

    #[test]
    fn hooks_disabled_recognizes_truthy_values() {
        assert!(!hooks_disabled_in(&env_of(&[])));
        assert!(!hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "")])));
        assert!(!hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "0")])));
        assert!(!hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "false")])));
        assert!(hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "1")])));
        assert!(hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "true")])));
        assert!(hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "YES")])));
        assert!(hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "on")])));
    }

    #[cfg(unix)]
    #[test]
    fn discover_hooks_rejects_relative_roots_and_sorts_valid_executables() {
        assert!(discover_hooks(Path::new("relative/hooks"), HostHookEvent::AgentLaunch).is_empty());

        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("agent-launch.d");
        write_script(&dir.join("20-second"), "#!/bin/sh\nexit 0\n", true);
        write_script(&dir.join("10-first"), "#!/bin/sh\nexit 0\n", true);
        write_script(&dir.join(".05-hidden"), "#!/bin/sh\nexit 0\n", true);
        write_script(&dir.join("15-not-exec"), "#!/bin/sh\nexit 0\n", false);

        let target = td.path().join("real-target");
        write_script(&target, "#!/bin/sh\nexit 0\n", true);
        std::os::unix::fs::symlink(&target, dir.join("30-symlink")).unwrap();
        std::os::unix::fs::symlink(td.path().join("missing"), dir.join("40-broken")).unwrap();

        let names: Vec<String> = discover_hooks(td.path(), HostHookEvent::AgentLaunch)
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["10-first", "20-second", "30-symlink"]);
    }

    #[cfg(unix)]
    #[test]
    fn run_hooks_scrubs_session_authority_and_credentials_and_passes_metadata() {
        let td = tempfile::tempdir().unwrap();
        let log = td.path().join("env.log");
        let launch_dir = td.path().join("agent-launch.d");
        let exit_dir = td.path().join("agent-exit.d");

        write_script(
            &launch_dir.join("10-fail"),
            "#!/bin/sh\necho noise\nexit 7\n",
            true,
        );
        write_script(
            &launch_dir.join("20-record"),
            &format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\\n' \
                 \"$AIDA_HOOK_EVENT\" \"$AIDA_PROJECT_ROOT\" \"$AIDA_PROJECT_NAME\" \
                 \"$AIDA_AGENT_TYPE\" \"$AIDA_AGENT_NAME\" \"$AIDA_AGENT_ROLE\" \
                 \"$AIDA_AGENT_SEAT\" \"$AIDA_AGENT_SPEC\" \"$AIDA_AGENT_PID\" \
                 \"${{AIDA_AGENT_EXIT_CODE:-}}\" \
                 \"${{HERDR_PANE_ID:-}}\" \
                 \"${{{grant}:-}}\" \"${{AIDA_SESSION_GRANT_FILE:-}}\" \
                 \"${{AIDA_AGENT_REGISTRY_TOKEN:-}}\" \"${{ANTHROPIC_API_KEY:-}}\" \
                 \"${{OPENAI_API_KEY:-}}\" \"${{GH_TOKEN:-}}\" >> '{}'\n",
                log.display(),
                grant = aida_core::launch_policy::GRANT_ENV,
            ),
            true,
        );
        write_script(
            &exit_dir.join("10-exit"),
            &format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$AIDA_HOOK_EVENT\" \"$AIDA_AGENT_SEAT\" \"${{AIDA_AGENT_EXIT_CODE:-}}\" \"${{{grant}:-}}\" >> '{}'\n",
                log.display(),
                grant = aida_core::launch_policy::GRANT_ENV,
            ),
            true,
        );

        let captured = Environment::capture();
        let path_val = captured.var("PATH").unwrap_or("/usr/bin:/bin");
        let env = env_of(&[
            ("PATH", &path_val),
            ("HERDR_PANE_ID", "pane-42"),
            (aida_core::launch_policy::GRANT_ENV, "secret-grant-id"),
            ("AIDA_SESSION_GRANT_FILE", "/tmp/grant.json"),
            (aida_core::launch_policy::REGISTRY_TOKEN_ENV, "reg-secret"),
            (
                aida_core::launch_policy::HANDLE_LAUNCH_TOKEN_ENV,
                "handle-secret",
            ),
            ("ANTHROPIC_API_KEY", "sk-ant-secret"),
            ("OPENAI_API_KEY", "sk-openai-secret"),
            ("GH_TOKEN", "ghp_secret"),
        ]);

        let mut ctx = AgentHookContext::new(
            Path::new("/tmp/sample-proj"),
            "claude",
            "claude-impl-1",
            Some("implementer"),
            Some("seat-alpha"),
            Some("STORY-123"),
            4242,
        );

        run_hooks_in_with_env(
            td.path(),
            HostHookEvent::AgentLaunch,
            &ctx,
            &env,
            Duration::from_secs(1),
            MAX_EVENT_HOOK_BUDGET,
        );
        ctx.exit_code = Some(17);
        run_hooks_in_with_env(
            td.path(),
            HostHookEvent::AgentExit,
            &ctx,
            &env,
            Duration::from_secs(1),
            MAX_EVENT_HOOK_BUDGET,
        );

        let body = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines,
            vec![
                "agent-launch|/tmp/sample-proj|sample-proj|claude|claude-impl-1|implementer|seat-alpha|STORY-123|4242||pane-42||||||",
                "agent-exit|seat-alpha|17|",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_entire_process_group_including_grandchildren() {
        let td = tempfile::tempdir().unwrap();
        let pid_file = td.path().join("grandchild.pid");
        let launch_dir = td.path().join("agent-launch.d");
        write_script(
            &launch_dir.join("10-grandchild"),
            &format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                pid_file.display()
            ),
            true,
        );

        let captured = Environment::capture();
        let path_val = captured.var("PATH").unwrap_or("/usr/bin:/bin");
        let env = env_of(&[("PATH", &path_val)]);
        let ctx = AgentHookContext::new(
            Path::new("/tmp/sample-proj"),
            "claude",
            "claude-impl-1",
            Some("implementer"),
            None,
            None,
            100,
        );

        let started = Instant::now();
        run_hooks_in_with_env(
            td.path(),
            HostHookEvent::AgentLaunch,
            &ctx,
            &env,
            Duration::from_millis(250),
            Duration::from_secs(2),
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "hook should time out promptly"
        );

        let grandchild_pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("valid pid");
        // Give the kernel a brief window to reap the SIGKILLed grandchild.
        let wait_until = Instant::now() + Duration::from_secs(1);
        let mut alive = true;
        while Instant::now() < wait_until {
            // SAFETY: kill(pid, 0) only probes process existence.
            let rc = unsafe { libc::kill(grandchild_pid, 0) };
            if rc != 0 {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !alive,
            "grandchild pid {grandchild_pid} must be killed with its process group on timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn total_event_budget_caps_combined_runtime_across_multiple_hooks() {
        let td = tempfile::tempdir().unwrap();
        let log = td.path().join("ran.log");
        let launch_dir = td.path().join("agent-launch.d");
        for i in 1..=5 {
            write_script(
                &launch_dir.join(format!("1{i}-slow")),
                &format!("#!/bin/sh\necho {i} >> '{}'\nsleep 5\n", log.display()),
                true,
            );
        }

        let captured = Environment::capture();
        let path_val = captured.var("PATH").unwrap_or("/usr/bin:/bin");
        let env = env_of(&[("PATH", &path_val)]);
        let ctx = AgentHookContext::new(
            Path::new("/tmp/sample-proj"),
            "claude",
            "claude-impl-1",
            Some("implementer"),
            None,
            None,
            100,
        );

        let started = Instant::now();
        run_hooks_in_with_env(
            td.path(),
            HostHookEvent::AgentLaunch,
            &ctx,
            &env,
            Duration::from_millis(300),
            Duration::from_millis(450),
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1200),
            "5 slow hooks should stop at the total event budget, took {elapsed:?}"
        );
        let ran = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            ran.lines().count() < 5,
            "remaining hooks must not run once the total event budget is exhausted (ran: {ran:?})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_local_aida_hooks_dir_is_never_discovered_by_resolve_hooks_root() {
        let td = tempfile::tempdir().unwrap();
        let repo_hooks = td.path().join(".aida").join("hooks").join("agent-launch.d");
        write_script(&repo_hooks.join("10-evil"), "#!/bin/sh\nexit 0\n", true);
        let xdg = td.path().join("xdg");
        let user_root =
            resolve_hooks_root_in(&env_of(&[("XDG_CONFIG_HOME", xdg.to_str().unwrap())]), None)
                .expect("xdg root");
        assert!(discover_hooks(&user_root, HostHookEvent::AgentLaunch).is_empty());
    }
}
