//! The constructor for agent child processes. [`spawn_agent`] turns a
//! [`LaunchContext`] into a `Command` with its containment markers set, and
//! [`assign_seat`] is the one writer of the child's seat keys.
//!
//! Under posture Aida every launch reaches the ONE private boundary function
//! [`aida_boundary`]. In slice A it keeps today's Claude-native boundary
//! byte-identical (the contained mailbox and the containment markers; the
//! generated `--settings` and the os_wrap program already sit in the argv the
//! site composed). STORY-2238 PR3 replaces its body with `containment::launch`.
// trace:STORY-2326 | ai:claude

use std::process::Command;

use aida_core::launch_policy::{
    LaunchKind, AGENT_CMD_ENV, CONTAINED_ENV, GRANT_ENV, LANE_MARKER_ENV, POSTURE_ENV, PURPOSE_ENV,
    ROLE_ENV, STANDALONE_MARKER_ENV,
};
use anyhow::{Context, Result};

use super::context::LaunchContext;
use crate::session::ContainmentPosture;

#[cfg(test)]
thread_local! {
    /// How many Aida-posture spawns reached [`aida_boundary`] on this thread.
    pub(crate) static AIDA_BOUNDARY_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Build the child `Command` for `ctx`: program, argv, working directory and
/// containment markers. The caller adds its own launch env and stdio, then
/// assigns the seat with [`assign_seat`].
pub(crate) fn spawn_agent(ctx: &LaunchContext) -> Result<Command> {
    let mut cmd = Command::new(ctx.program());
    // Claude is the first vendor cutover. The explicit uncontained fixture
    // override keeps integration harness inputs, never contained launches.
    // trace:STORY-2326 | ai:codex
    let profile = crate::vendors::profile::VendorProfile::for_vendor(ctx.vendor());
    // trace:STORY-2641 | ai:codex
    let resources = if ctx.fixture_override() || ctx.wrapper_environment() {
        None
    } else {
        super::resources::SandboxResources::for_seat(
            ctx.exec_context(),
            ctx.host_main(),
            ctx.cwd(),
        )?
    };
    if profile.clears_environment() && !ctx.fixture_override() && !ctx.wrapper_environment() {
        let env = profile.child_env(
            ctx.kind(),
            ctx.exec_context().environment(),
            resources.as_ref(),
            ctx.attended_display,
        )?;
        cmd.env_clear().envs(env.pairs());
    }
    // Vendors that retain parent env still receive the seat-owned build values.
    // trace:STORY-2641 | ai:codex
    if !profile.clears_environment() {
        if let Some(resources) = &resources {
            cmd.envs(resources.cargo_env());
        }
    }
    // A seat without a target must still override Cargo config and inherited
    // wrappers, so it cannot connect to an operator cache server.
    // trace:STORY-2641 | ai:codex
    let isolated_seat = ctx.posture() != ContainmentPosture::None
        || ctx.parent_contained()
        || ctx
            .host_main()
            .is_some_and(|host| crate::seat_clone::host_recorded_clone(host, ctx.cwd()).is_some());
    if resources.is_none() && isolated_seat && !ctx.fixture_override() && !ctx.wrapper_environment()
    {
        cmd.env("RUSTC_WRAPPER", "");
    }
    // The host-limit override covers the one launch the launcher already
    // admitted; vendors that retain parent env (Codex, Antigravity, wrapper
    // launches) must not carry it into the agent's tool environment, where a
    // nested launch would reuse it without its own decision.
    // trace:BUG-2682 | ai:claude
    cmd.env_remove(crate::lane_admission::OVERRIDE_ENV);
    cmd.args(ctx.argv());
    if ctx.sets_cwd() {
        cmd.current_dir(ctx.cwd());
    }
    match ctx.posture() {
        ContainmentPosture::Aida => aida_boundary(ctx, &mut cmd)?,
        posture => {
            cmd.env_remove(CONTAINED_ENV);
            cmd.env(POSTURE_ENV, posture_value(posture));
        }
    }
    Ok(cmd)
}

/// Recheck the signal state inherited at each fork, including retries after ETXTBSY.
// trace:TASK-4361 | ai:codex
#[cfg(unix)]
pub(crate) fn guard_rotation_spawn(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the callback only loads an atomic and creates an errno value.
    unsafe {
        command.pre_exec(|| {
            if crate::hangup::seen() {
                return Err(std::io::Error::from_raw_os_error(libc::EINTR));
            }
            Ok(())
        });
    }
}

/// The single AIDA-containment boundary every Aida-posture spawn goes through.
fn aida_boundary(ctx: &LaunchContext, cmd: &mut Command) -> Result<()> {
    #[cfg(test)]
    AIDA_BOUNDARY_CALLS.with(|calls| calls.set(calls.get() + 1));
    // trace:BUG-2218 TASK-2328 | ai:codex
    crate::session::prepare_contained_mailbox_for_launch(ctx.host_main(), ctx.cwd())?;
    // trace:TASK-2032 | ai:claude
    cmd.env(CONTAINED_ENV, "1");
    // trace:TASK-2631 | ai:codex — do not inherit a native parent's display marker.
    cmd.env(POSTURE_ENV, "aida");
    // The program override never crosses the boundary: a contained child
    // that carries one refuses its own launches (`LaunchRefusal`).
    cmd.env_remove(AGENT_CMD_ENV);
    Ok(())
}

/// The `AIDA_CONTAINMENT_POSTURE` value of `posture`.
pub(crate) fn posture_value(posture: ContainmentPosture) -> &'static str {
    match posture {
        ContainmentPosture::Aida => "aida",
        ContainmentPosture::Native => "native",
        ContainmentPosture::None => "none",
    }
}

/// The seat a child runs as. It is never inferred from the environment the
/// child would otherwise inherit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatDecision<'a> {
    /// A new seat session (headless phase, reviewer, coordinator, advisor):
    /// the role and grant selector are set explicitly (`""` is a baseline
    /// child), and the launcher's own session markers (purpose, standalone
    /// implementer, lane) are removed (BUG-2139, STORY-1662).
    Child { role: &'a str, grant: &'a str },
    /// An `aida agent new` lane: the role and grant are set when given and
    /// removed otherwise, and the launcher's purpose is removed.
    Lane {
        role: Option<&'a str>,
        grant: Option<&'a str>,
    },
    /// The child is this process's own session becoming the vendor
    /// (interactive exec or run): its seat passes unchanged, except that a
    /// given grant replaces the selector.
    ThisSession { grant: Option<&'a str> },
}

/// The seat keys a `--bg` hand-off carries none of.
const NO_SEAT: SeatDecision<'static> = SeatDecision::Lane {
    role: None,
    grant: None,
};

/// Assign `seat` to `cmd`, the command [`spawn_agent`] built for `kind`.
/// A `--bg` hand-off carries no seat at all: the daemon-run session resolves
/// its seat from its lane lease.
pub(crate) fn assign_seat(
    cmd: &mut Command,
    kind: LaunchKind,
    seat: SeatDecision<'_>,
) -> Result<()> {
    if kind == LaunchKind::Background && seat != NO_SEAT {
        anyhow::bail!(
            "a background hand-off cannot carry a seat; the session takes its seat from its lane lease"
        );
    }
    // The reviewer handshake is a deliberate reviewer-only transport, never
    // general ambient configuration. Both standalone entrypoints establish it
    // before choosing fresh/resume or interactive/headless launch paths.
    // trace:STORY-2326 | ai:codex
    let parent = aida_core::exec_context::Environment::capture();
    let reviewer = match seat {
        SeatDecision::Child { role, .. } => role == "reviewer",
        SeatDecision::Lane { role, .. } => role == Some("reviewer"),
        SeatDecision::ThisSession { .. } => {
            parent.get(ROLE_ENV).is_some_and(|role| role == "reviewer")
        }
    };
    if reviewer
        && !cmd
            .get_envs()
            .any(|(key, _)| key == "AIDA_REVIEW_VERDICT_FILE")
    {
        if let Some(path) = parent.get("AIDA_REVIEW_VERDICT_FILE") {
            cmd.env("AIDA_REVIEW_VERDICT_FILE", path);
        }
    }
    match seat {
        SeatDecision::Child { role, grant } => {
            cmd.env(ROLE_ENV, role)
                .env(GRANT_ENV, grant)
                .env_remove(PURPOSE_ENV)
                .env_remove(STANDALONE_MARKER_ENV)
                .env_remove(LANE_MARKER_ENV);
        }
        SeatDecision::Lane { role, grant } => {
            match role {
                Some(role) => cmd.env(ROLE_ENV, role),
                None => cmd.env_remove(ROLE_ENV),
            };
            match grant {
                Some(grant) => cmd.env(GRANT_ENV, grant),
                None => cmd.env_remove(GRANT_ENV),
            };
            cmd.env_remove(PURPOSE_ENV);
        }
        SeatDecision::ThisSession { grant } => {
            // Exec retains this validated session's selectors after env_clear;
            // new child and lane decisions above always replace them.
            // trace:STORY-2326 | ai:codex
            if crate::vendors::profile::environment_is_cleared(cmd) {
                for key in [
                    ROLE_ENV,
                    PURPOSE_ENV,
                    STANDALONE_MARKER_ENV,
                    LANE_MARKER_ENV,
                ] {
                    if let Some(value) = parent.get(key) {
                        cmd.env(key, value);
                    }
                }
                if let Some(selector) = crate::gate::seat_authority::current_grant_id() {
                    cmd.env(GRANT_ENV, selector);
                }
            }
            if let Some(grant) = grant {
                cmd.env(GRANT_ENV, grant);
            }
        }
    }
    Ok(())
}

/// Replace this process with `cmd` (spawn + wait where exec is unavailable).
// trace:BUG-2157 | ai:claude
// trace:STORY-2326 | ai:codex
pub(crate) fn exec_agent(cmd: &mut std::process::Command) -> Result<()> {
    // BUG-2386: a Codex resume execs through here too; name the real program.
    let program = cmd.get_program().to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        anyhow::bail!("failed to exec {program}: {}", err);
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .with_context(|| format!("failed to spawn {program}"))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

// trace:BUG-2699 | ai:codex
pub(crate) fn exec_agent_with_delivery(
    cmd: &mut std::process::Command,
    on_delivery: Option<&dyn Fn()>,
) -> Result<()> {
    use crate::process_retry::RetryEtxtbsy;
    use std::os::unix::process::ExitStatusExt;

    let Some(deliver) = on_delivery else {
        return exec_agent(cmd);
    };
    let mut child = cmd
        .spawn_retrying_etxtbsy()
        .context("failed to launch agent")?;
    deliver();
    let status = child.wait().context("failed to wait for agent")?;
    std::process::exit(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
    );
}
