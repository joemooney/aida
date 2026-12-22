//! Generic host-side lifecycle hooks for foreground AIDA agent sessions.
//! Fixed path `<home>/.config/aida/hooks/<event>.d/`; every component from
//! `<home>` down is owner- and mode-checked, with `O_NOFOLLOW` below home. Null stdio,
//! scrubbed credentials, ETXTBSY retry, process-group kills, 4s event clock.
//! Home must be its own real path: a link in a folder a contained agent can write could point the hooks elsewhere.
// trace:STORY-4419 | ai:antigravity

use crate::RetryEtxtbsy;
use aida_core::exec_context::Environment;
use aida_core::launch_policy::{DROPPED_AIDA_KEYS, OWNED_KEYS};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const MAX_EVENT_HOOK_BUDGET: Duration = Duration::from_secs(4);
// trace:STORY-4419 | ai:codex
const HOOK_CREDENTIALS: &str = "ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN \
    OPENAI_API_KEY CODEX_API_KEY OPENCODE_API_KEY GEMINI_API_KEY GOOGLE_API_KEY \
    GOOGLE_APPLICATION_CREDENTIALS GH_TOKEN GITHUB_TOKEN GITLAB_TOKEN GLAB_TOKEN CI_JOB_TOKEN SSH_AUTH_SOCK";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostHookEvent {
    AgentLaunch,
    AgentExit,
}
impl HostHookEvent {
    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::AgentLaunch => ("agent-launch", "agent-launch.d"),
            Self::AgentExit => ("agent-exit", "agent-exit.d"),
        }
    }
}
#[derive(Debug, Clone, Default)]
pub(crate) struct AgentHookContext {
    project_root: PathBuf,
    project_name: String,
    agent_type: String,
    agent_name: String,
    role: Option<String>,
    seat: Option<String>,
    spec: Option<String>,
    pid: u32,
    exit_code: Option<i32>,
}
pub(crate) struct AgentHookGuard {
    ctx: AgentHookContext,
    armed: bool,
}
impl AgentHookGuard {
    pub(crate) fn enter(
        root: &Path,
        ty: &str,
        name: &str,
        role: Option<&str>,
        seat: Option<&str>,
        spec: Option<&str>,
        pid: u32,
    ) -> Self {
        let opt = |v: Option<&str>| v.map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let pn = root
            .file_name()
            .and_then(|s| s.to_str())
            .map_or("", str::trim);
        let ctx = AgentHookContext {
            project_root: root.to_path_buf(),
            project_name: pn.into(),
            agent_type: ty.into(),
            agent_name: name.into(),
            role: opt(role),
            seat: opt(seat),
            spec: opt(spec),
            pid,
            exit_code: None,
        };
        fire(HostHookEvent::AgentLaunch, &ctx);
        Self { ctx, armed: true }
    }
    pub(crate) fn record_exit_code(&mut self, exit_code: Option<i32>) {
        self.ctx.exit_code = exit_code;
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
            fire(HostHookEvent::AgentExit, &self.ctx);
        }
    }
}

fn hooks_disabled_in(env: &Environment) -> bool {
    let val = env
        .var("AIDA_NO_HOOKS")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase());
    matches!(val.as_deref(), Some("1" | "true" | "yes" | "on"))
}

pub(crate) fn should_scrub_hook_env_key(key: &OsStr) -> bool {
    let Some(name) = key.to_str() else {
        return false;
    };
    OWNED_KEYS.iter().any(|(k, _)| *k == name)
        || DROPPED_AIDA_KEYS.contains(&name)
        || HOOK_CREDENTIALS.split_whitespace().any(|k| k == name)
}

#[cfg(unix)]
fn discover_hooks_strict(home: &Path, event: HostHookEvent) -> Vec<(PathBuf, std::fs::File)> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    if !home.is_absolute() {
        return Vec::new();
    }
    let uid = unsafe { libc::geteuid() };
    let ok = |fd: i32, dir: bool| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return false;
        }
        let m = st.st_mode;
        let kind = if dir {
            (m & libc::S_IFMT) == libc::S_IFDIR
        } else {
            (m & libc::S_IFMT) == libc::S_IFREG && (m & 0o111) != 0
        };
        kind && st.st_uid == uid && (m & 0o022) == 0
    };
    let open_at = |dfd: i32, name: &[u8], flags: i32| -> Option<OwnedFd> {
        let c = CString::new(name).ok()?;
        let r = unsafe { libc::openat(dfd, c.as_ptr(), flags) };
        (r >= 0).then(|| unsafe { OwnedFd::from_raw_fd(r) })
    };
    let df = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY;
    let Some(mut cur) = open_at(libc::AT_FDCWD, home.as_os_str().as_bytes(), df) else {
        return Vec::new();
    };
    // Each checked directory is user-owned and writable only by that user. A same-user process outside
    // containment could swap or install a hook. BUG-2985 refuses contained writable roots overlapping hooks.
    if !ok(cur.as_raw_fd(), true) {
        return Vec::new();
    }
    let mut dir_path = home.to_path_buf();
    for seg in [".config", "aida", "hooks", event.names().1] {
        let Some(fd) = open_at(cur.as_raw_fd(), seg.as_bytes(), df | libc::O_NOFOLLOW) else {
            return Vec::new();
        };
        if !ok(fd.as_raw_fd(), true) {
            return Vec::new();
        }
        cur = fd;
        dir_path.push(seg);
    }
    let Ok(rd) = std::fs::read_dir(&dir_path) else {
        return Vec::new();
    };
    let mut names: Vec<OsString> = rd
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| !n.to_string_lossy().starts_with('.'))
        .collect();
    names.sort();
    let ff = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let keep = |n: OsString| {
        let f = open_at(cur.as_raw_fd(), n.as_bytes(), ff).filter(|f| ok(f.as_raw_fd(), false))?;
        Some((dir_path.join(n), std::fs::File::from(f)))
    };
    names.into_iter().filter_map(keep).collect()
}

#[cfg(not(unix))]
fn discover_hooks_strict(_home: &Path, _event: HostHookEvent) -> Vec<(PathBuf, std::fs::File)> {
    Vec::new()
}

/// Runs a discovered hook through its verified descriptor; its pathname is never looked up again.
/// Without a real procfs the descriptor cannot be named, so the hook is refused.
// trace:STORY-4419 | ai:claude
#[cfg(target_os = "linux")]
fn hook_command(hook: &Path, file: &std::fs::File) -> Option<Command> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
    let procfs = unsafe { libc::statfs(c"/proc".as_ptr(), &mut sf) } == 0
        && sf.f_type as i64 == libc::PROC_SUPER_MAGIC as i64;
    if !procfs {
        return None;
    }
    let fd = file.as_raw_fd();
    let mut cmd = Command::new(format!("/proc/self/fd/{fd}"));
    cmd.arg0(hook).process_group(0);
    // The child keeps the descriptor across exec, so a script's interpreter can open it.
    unsafe {
        cmd.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        })
    };
    Some(cmd)
}

#[cfg(not(target_os = "linux"))]
fn hook_command(_hook: &Path, _file: &std::fs::File) -> Option<Command> {
    None
}

pub(crate) fn fire(event: HostHookEvent, ctx: &AgentHookContext) {
    let env = Environment::capture();
    if hooks_disabled_in(&env) {
        return;
    }
    // trace:STORY-4419 | ai:claude
    let real = |h: &PathBuf| std::fs::canonicalize(h).is_ok_and(|c| c == *h);
    if let Some(home) = crate::home_dir().filter(real) {
        run_in(
            &home,
            event,
            ctx,
            &env,
            (DEFAULT_HOOK_TIMEOUT, MAX_EVENT_HOOK_BUDGET),
        );
    }
}

fn run_in(
    home: &Path,
    ev: HostHookEvent,
    ctx: &AgentHookContext,
    env: &Environment,
    (per, total): (Duration, Duration),
) {
    let deadline = Instant::now() + total;
    for (hook, file) in discover_hooks_strict(home, ev) {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let Some(mut cmd) = hook_command(&hook, &file) else {
            continue;
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_clear();
        for (k, v) in env.to_pairs() {
            if !should_scrub_hook_env_key(&k) {
                cmd.env(k, v);
            }
        }
        let pid_s = ctx.pid.to_string();
        let exit_s = (ev == HostHookEvent::AgentExit)
            .then(|| ctx.exit_code.map(|c| c.to_string()))
            .flatten();
        cmd.env("AIDA_PROJECT_ROOT", &ctx.project_root);
        for (k, v) in [
            ("AIDA_HOOK_EVENT", Some(ev.names().0)),
            ("AIDA_PROJECT_NAME", Some(ctx.project_name.as_str())),
            ("AIDA_AGENT_TYPE", Some(ctx.agent_type.as_str())),
            ("AIDA_AGENT_NAME", Some(ctx.agent_name.as_str())),
            ("AIDA_AGENT_PID", Some(pid_s.as_str())),
            ("AIDA_AGENT_ROLE", ctx.role.as_deref()),
            ("AIDA_AGENT_SEAT", ctx.seat.as_deref()),
            ("AIDA_AGENT_SPEC", ctx.spec.as_deref()),
            ("AIDA_AGENT_EXIT_CODE", exit_s.as_deref()),
        ] {
            if let Some(val) = v {
                cmd.env(k, val);
            }
        }
        let Ok(mut child) = cmd.spawn_retrying_etxtbsy() else {
            continue;
        };
        let end = (Instant::now() + per).min(deadline);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        #[cfg(unix)]
                        crate::bounded_process::kill_process_group(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(left.min(Duration::from_millis(10)));
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "host_hooks_tests.rs"]
mod tests;
