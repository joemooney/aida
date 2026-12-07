//! Per-vendor mail wake for `aida agent new` sessions.
//!
//! `agent new codex` stamps its launch row `pending`. The Codex thread id
//! first reaches AIDA through the session's own SessionStart hook, so that
//! hook arms the row once it records the exact thread (never `--last` or a
//! guess) and makes sure the project's one multiplexed watcher unit exists.
//! Ending the agent, or the dead-agent GC, retires the row; its ledger stays
//! on disk. Antigravity has no live-injection primitive: its rows read
//! `unsupported`, and its launch warns once that mail arrives on its next
//! turn.
//!
//! A Codex session started any other way (`aida session start` then
//! `codex`) gets the same wake: its SessionStart hook finds a row nothing
//! has decided, records the `[agents.codex] mail_wake` default, and arms it.
// trace:STORY-HOME-096 | ai:claude
// trace:STORY-2256 | ai:claude
use crate::agent_registry::live_process_row;
use crate::agent_registry::{AgentRegistryEntry, MailWake};
use aida_core::proc_identity::{observe, ProcIdentity, Verdict};
use anyhow::Result;
use std::path::Path;
use std::sync::mpsc::Sender;

/// The first Codex release with the native `codex queue` the watcher drives.
pub(crate) const MIN_CODEX_QUEUE: (u64, u64, u64) = (0, 164, 0);

/// What a vendor offers for live mail wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeAdapter {
    /// `codex queue` on the session's exact thread.
    Codex,
    /// No live-injection primitive: mail arrives on the next turn.
    Unsupported,
    /// Mail reaches the session through its own per-turn hooks.
    NotApplicable,
}

impl WakeAdapter {
    pub(crate) fn for_vendor(agent_type: &str) -> Self {
        // Historical/unknown mailbox identities retain their per-turn fallback;
        // descriptor lookup never admits them as launch vendors.
        // trace:STORY-2539 | ai:codex
        use aida_core::vendors::{profile, LaunchVendor, MailWake};
        let normalized = aida_core::mailbox_identity::normalize_agent_type(agent_type);
        match LaunchVendor::parse(&normalized)
            .ok()
            .map(|v| profile(v).mail_wake)
        {
            Some(MailWake::ExactThreadQueue) => Self::Codex,
            Some(MailWake::Unsupported) => Self::Unsupported,
            Some(MailWake::PerTurnHooks) | None => Self::NotApplicable,
        }
    }
}

/// What the launcher records on a new session's row, and the one warning
/// it prints before the child takes the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchWake {
    pub(crate) state: Option<MailWake>,
    pub(crate) warning: Option<String>,
}

/// Decide a launch's mail wake: the `--no-mail-wake` flag, then the
/// `[agents.codex] mail_wake` default, then the Codex version.
pub(crate) fn launch_wake(
    agent_type: &str,
    opted_out: bool,
    config_default: Option<bool>,
    codex_version: Option<&str>,
) -> LaunchWake {
    let next_turn = "mail arrives on its next turn";
    match WakeAdapter::for_vendor(agent_type) {
        WakeAdapter::NotApplicable => LaunchWake {
            state: None,
            warning: None,
        },
        WakeAdapter::Unsupported => LaunchWake {
            state: Some(MailWake::Unsupported),
            warning: Some(format!("{agent_type} has no live mail wake; {next_turn}")),
        },
        WakeAdapter::Codex if opted_out || config_default == Some(false) => LaunchWake {
            state: Some(MailWake::Off),
            warning: None,
        },
        WakeAdapter::Codex => match codex_version.and_then(parse_version) {
            Some(found) if found < MIN_CODEX_QUEUE => {
                let (major, minor, patch) = MIN_CODEX_QUEUE;
                LaunchWake {
                    state: Some(MailWake::Unsupported),
                    warning: Some(format!(
                        "codex {}.{}.{} predates `codex queue` ({major}.{minor}.{patch}), so \
                         AIDA cannot wake it; {next_turn}",
                        found.0, found.1, found.2
                    )),
                }
            }
            _ => LaunchWake {
                state: Some(MailWake::Pending),
                warning: None,
            },
        },
    }
}

/// The first `x.y.z` in a `--version` line (`codex-cli 0.164.0`).
pub(crate) fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    text.split_whitespace().find_map(|word| {
        let core = word.trim_start_matches('v');
        let core = core.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let version = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    })
}

/// How long `agent new` waits for `<codex> --version` before treating the
/// version as unknown.
const CODEX_VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// `<codex> --version`, when it answers in time; a wedged binary or wrapper
/// reads as an unknown version instead of hanging the launch.
pub(crate) fn codex_version(binary: &Path) -> Option<String> {
    version_within(binary, CODEX_VERSION_TIMEOUT)
}

fn version_within(binary: &Path, timeout: std::time::Duration) -> Option<String> {
    use std::io::Read;
    let mut child = std::process::Command::new(binary)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Read on a thread: a wrapper's grandchild can hold stdout open after
    // the child exits.
    let mut pipe = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = tx.send(pipe.read_to_string(&mut out).map(|_| out));
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let remaining = deadline
        .saturating_duration_since(std::time::Instant::now())
        .max(std::time::Duration::from_millis(500));
    let stdout = rx.recv_timeout(remaining).ok()?.ok()?;
    status.success().then(|| stdout.trim().to_string())
}

/// The exact commands that arm `handle` by hand.
pub(crate) fn manual_arm_commands(project_root: &Path, handle: &str) -> String {
    use crate::cast_recording::shell_quote;
    format!(
        "(cd {} && aida mailbox wake-service install && aida agent wake arm {})",
        shell_quote(&project_root.to_string_lossy()),
        shell_quote(handle)
    )
}

/// The outcome of arming one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Armed {
    pub(crate) state: MailWake,
    pub(crate) warning: Option<String>,
}

/// Arm a `pending` Codex row that now records its thread: make sure the
/// project's watcher unit exists, then flip the row to `armed` (or `failed`
/// with the manual commands). `None` when the row is not waiting to arm.
pub(crate) fn arm_pending(
    project_root: &Path,
    entry: &AgentRegistryEntry,
    ensure_service: impl FnOnce(&Path) -> Result<()>,
) -> Option<Armed> {
    if entry.mail_wake != Some(MailWake::Pending)
        || WakeAdapter::for_vendor(&entry.agent_type) != WakeAdapter::Codex
    {
        return None;
    }
    crate::mailbox_wake_run::row_thread(entry)?;
    let outcome = match entry.name.as_deref() {
        None => Armed {
            state: MailWake::Failed,
            warning: Some("mail wake not armed: the session has no handle to read mail as".into()),
        },
        Some(handle) => match ensure_service(project_root) {
            Ok(()) => Armed {
                state: MailWake::Armed,
                warning: None,
            },
            Err(why) => Armed {
                state: MailWake::Failed,
                warning: Some(format!(
                    "mail wake not armed for {handle}: {why:#}. To arm it by hand, run: {}",
                    manual_arm_commands(project_root, handle)
                )),
            },
        },
    };
    // Both the launcher and the hook may arm one launch: the first outcome
    // moves the row off pending, and a later success also replaces the other
    // side's failure, since the unit is installed after all. A failure never
    // overwrites an armed row. trace:STORY-HOME-096 | ai:claude
    let from: &[MailWake] = match outcome.state {
        MailWake::Armed => &[MailWake::Pending, MailWake::Failed],
        _ => &[MailWake::Pending],
    };
    match crate::agent_registry::transition_mail_wake_on_row(
        project_root,
        entry,
        from,
        outcome.state,
    ) {
        Ok(row) if row.mail_wake == Some(outcome.state) => Some(outcome),
        Ok(_) => None,
        Err(why) => Some(Armed {
            state: MailWake::Failed,
            warning: Some(format!("mail wake not recorded: {why:#}")),
        }),
    }
}

// trace:TASK-HOME-2141 | ai:codex
pub(crate) fn watch_pending(root: &Path, kind: &str, pid: u32, name: &str) -> Option<Sender<()>> {
    use crate::mailbox_wake_run::ensure_service as ensure;
    use std::sync::mpsc::{channel, RecvTimeoutError::Timeout};
    use std::time::{Duration, Instant};
    let process = ProcIdentity::capture(pid).ok()?;
    let (stop, stopped) = channel();
    let (root, kind, name) = (root.to_owned(), kind.to_owned(), name.to_owned());
    std::thread::Builder::new()
        .spawn(move || {
            let started = Instant::now();
            let mut warned = false;
            while live_process_row(&root, &kind, &process).is_some_and(|row| {
                let secs = started.elapsed().as_secs();
                poll_pending(&root, &row, &process, &name, secs, &mut warned, ensure)
            }) && stopped.recv_timeout(Duration::from_secs(3)) == Err(Timeout)
            {}
        })
        .ok()?;
    Some(stop)
}

fn poll_pending(
    root: &Path,
    row: &AgentRegistryEntry,
    process: &ProcIdentity,
    name: &str,
    seconds: u64,
    warned: &mut bool,
    ensure_service: impl FnOnce(&Path) -> Result<()>,
) -> bool {
    if row.mail_wake != Some(MailWake::Pending) {
        return false;
    }
    if crate::mailbox_wake_run::row_thread(row).is_some() {
        let outcome = bind_row(root, &row.agent_type, process, name)
            .and_then(|row| arm_pending(root, &row, ensure_service));
        if let Some(warning) = outcome.and_then(|armed| armed.warning) {
            deliver_warning(root, row, warning);
        }
    } else if seconds >= 120 && !std::mem::replace(warned, true) {
        deliver_warning(root, row, format!("Mail wake for {name} still has no thread after two minutes. Once the thread is recorded, run: {}", manual_arm_commands(root, name)));
    }
    true
}

// Compare and bind under the same namespace lock used by the hook.
fn bind_row(root: &Path, kind: &str, id: &ProcIdentity, name: &str) -> Option<AgentRegistryEntry> {
    use crate::agent_handle as handles;
    let lock = handles::lock_namespace(root).ok()?;
    let row = live_process_row(root, kind, id)?;
    if row.mail_wake != Some(MailWake::Pending) || row.name.as_deref() != Some(name) {
        return None;
    }
    let sid = row
        .native_session_id
        .iter()
        .chain(&row.claude_session_id)
        .find(|sid| uuid::Uuid::parse_str(sid.trim()).is_ok())?;
    let r = handles::read_reservation(root, name, false).ok()??;
    if r.registry_id.as_deref().is_some_and(|id| id != row.id)
        || r.native_session_id.as_ref().is_some_and(|id| id != sid)
    {
        return None;
    }
    if r.registry_id.is_none() && r.native_session_id.is_none() {
        let token = handles::launch_token_for(root, name).filter(|token| !token.is_empty())?;
        let request = handles::HandleRequest {
            agent_type: kind,
            explicit: Some(name),
            native_session_id: Some(sid),
            registry_id: Some(&row.id),
            launch_token: Some(&token),
            ..Default::default()
        };
        if observe(id, true) != Verdict::Alive {
            return None;
        }
        handles::reserve_handle_locked(root, &request, &lock).ok()?;
    }
    Some(row)
}

fn deliver_warning(root: &Path, row: &AgentRegistryEntry, body: String) {
    use aida_core::mailbox::{Intent, Message, Recipient, SenderSource};
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".aida/mail-wake-launch.log"))
    {
        if log.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1) {
            let _ = log.write_all(format!("{} {:?}\n", chrono::Utc::now(), body).as_bytes());
        }
    }
    let Some(role) = row.role.as_deref() else {
        return;
    };
    let id = uuid::Uuid::now_v7().to_string();
    let message = Message {
        id: id.clone(),
        thread_id: id,
        from: "agent-launcher".into(),
        to: Recipient::Agent(aida_core::team::canonical_role(role)),
        timestamp: chrono::Utc::now().timestamp_millis(),
        body,
        subject: Some("Mail wake".into()),
        in_reply_to: None,
        urgent: false,
        intent: Intent::Fyi,
        retracted: false,
        deleted: false,
        archived: false,
        from_source: SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        relayed_from: None,
    };
    let _ = crate::mailbox_store::write_message(root, &message);
}

/// The variable `agent new` sets on its child naming the mail wake the
/// launch decided (`pending`, `off`, `unsupported`), so the child's own
/// SessionStart hook honours `--no-mail-wake` even when it writes the row
/// before the launcher stamps it.
// trace:STORY-2256 | ai:claude
pub(crate) const LAUNCH_WAKE_ENV: &str = "AIDA_MAIL_WAKE";

/// The wake a SessionStart hook records on a row nothing has decided yet:
/// the launcher's decision when it named one, else the default a hand-started
/// Codex session gets (`[agents.codex] mail_wake`, on unless set to false).
/// `None` for vendors the hook leaves alone.
// trace:STORY-2256 | ai:claude
pub(crate) fn session_wake(
    agent_type: &str,
    launcher: Option<&str>,
    config_default: impl FnOnce() -> Option<bool>,
) -> Option<MailWake> {
    if WakeAdapter::for_vendor(agent_type) != WakeAdapter::Codex {
        return None;
    }
    let decided = match launcher.map(str::trim) {
        Some("pending") => Some(MailWake::Pending),
        Some("off") => Some(MailWake::Off),
        Some("unsupported") => Some(MailWake::Unsupported),
        _ => None,
    };
    decided.or_else(|| launch_wake(agent_type, false, config_default(), None).state)
}

/// Arm the mail wake of the session whose SessionStart hook recorded
/// `entry`, whatever launched it: a Codex row nothing has decided yet takes
/// [`session_wake`]'s state first, then a `pending` row arms on its exact
/// recorded thread through [`arm_pending`].
// trace:STORY-2256 | ai:claude
pub(crate) fn arm_session(
    project_root: &Path,
    entry: &AgentRegistryEntry,
    launcher: Option<&str>,
    config_default: impl FnOnce() -> Option<bool>,
    ensure_service: impl FnOnce(&Path) -> Result<()>,
) -> Option<Armed> {
    let adopted;
    let entry = match entry.mail_wake {
        Some(_) => entry,
        None => {
            let state = session_wake(&entry.agent_type, launcher, config_default)?;
            adopted =
                match crate::agent_registry::adopt_mail_wake_on_row(project_root, entry, state) {
                    Ok(row) => row,
                    Err(why) => {
                        return Some(Armed {
                            state: MailWake::Failed,
                            warning: Some(format!("mail wake not recorded: {why:#}")),
                        })
                    }
                };
            &adopted
        }
    };
    arm_pending(project_root, entry, ensure_service)
}

/// The `Mail wake:` line `aida session start` prints for a Codex project:
/// whether the seat's SessionStart hook will arm its wake, and the one
/// command that installs the service when it is not there yet.
// trace:STORY-2256 | ai:claude
pub(crate) fn session_start_wake_line(
    vendor: &str,
    config_default: Option<bool>,
    service_installed: bool,
    project_root: &Path,
) -> Option<String> {
    if WakeAdapter::for_vendor(vendor) != WakeAdapter::Codex {
        return None;
    }
    Some(match (config_default, service_installed) {
        (Some(false), _) => {
            "Mail wake: off ([agents.codex] mail_wake = false); mail arrives on the next turn"
                .to_string()
        }
        (_, true) => {
            "Mail wake: arms when codex starts (the wake service is installed)".to_string()
        }
        (_, false) => format!(
            "Mail wake: arms when codex starts; it installs the wake service first. \
             If that is refused, run: (cd {} && aida mailbox wake-service install)",
            project_root.display()
        ),
    })
}

/// Retire a row's wake when its session ends. True when it changed.
pub(crate) fn retire(entry: &mut AgentRegistryEntry) -> bool {
    match entry.mail_wake {
        Some(MailWake::Pending | MailWake::Armed | MailWake::Failed) => {
            entry.mail_wake = Some(MailWake::Retired);
            true
        }
        _ => false,
    }
}

/// The `agent ls` WAKE cell.
pub(crate) fn wake_cell(agent_type: &str, state: Option<MailWake>) -> &'static str {
    match state {
        Some(MailWake::Pending) => "pending-thread",
        Some(state) => state.as_str(),
        None if WakeAdapter::for_vendor(agent_type) == WakeAdapter::Unsupported => "unsupported",
        None => "-",
    }
}

#[cfg(test)]
#[path = "mail_wake_tests.rs"]
mod tests;
