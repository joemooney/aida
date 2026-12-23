//! What a rotating seat's supervisor does when `agents.toml` changes between
//! two generations: it takes over a tighter containment, and nothing else.
// trace:BUG-2996 | ai:claude
use crate::agent_config::{containment_notice, AgentsSnapshot, ContainmentSettings};
use crate::agent_launch::{self, AgentDefaultFlagOptions, AgentLaunchConfig, AgentLaunchPlan};
use crate::session;
use anyhow::Result;
use std::io::Write;

/// A launch before `agents.toml` was applied to it, so that a relaunch can
/// go through the same steps with newer settings.
#[derive(Clone)]
pub(crate) struct LaunchInputs {
    pub(crate) config: AgentLaunchConfig,
    pub(crate) options: AgentDefaultFlagOptions,
    pub(crate) explicit_permission: bool,
}

/// How much AIDA holds a launch back: contained, nothing set, bypass.
fn tightness(config: &AgentLaunchConfig) -> u8 {
    let bypass = agent_launch::tool_bypass_flags(config.agent_type);
    let args = &config.default_args;
    let bypasses = !bypass.is_empty() && args.windows(bypass.len()).any(|w| w == bypass);
    match (agent_launch::is_contained_launch(config), bypasses) {
        (true, _) => 2,
        (false, false) => 1,
        (false, true) => 0,
    }
}

impl LaunchInputs {
    /// `running` with the containment that the settings give now, if that is
    /// tighter. All other flags stay as they were launched.
    fn tightened(
        &self,
        running: &AgentLaunchConfig,
        plan: &AgentLaunchPlan,
        now: &ContainmentSettings,
    ) -> Result<Option<AgentLaunchConfig>> {
        let mut next = self.config.clone();
        let mut explicit = self.explicit_permission;
        if self.options.role_bypass && !now.role_uncontained {
            next.default_args =
                agent_launch::split_posture_flags(next.agent_type, next.default_args).0;
            explicit = false;
        }
        let deferred = crate::contained_boundary::DeferHookCheck::enter();
        crate::launch_defaults::apply_agent_default_flags(
            &mut next,
            &plan.project_root,
            self.options.clone(),
            explicit,
        )?;
        drop(deferred);
        agent_launch::guard_interactive_claude_dontask(next.agent_type, &next.default_args)?;
        agent_launch::rescope_contained_settings(
            &mut next,
            &plan.launch_cwd,
            plan.role.as_deref(),
        )?;
        if tightness(&next) <= tightness(running) {
            return Ok(None);
        }
        let split = |config: &AgentLaunchConfig| {
            agent_launch::split_posture_flags(config.agent_type, config.default_args.clone())
        };
        let mut tighter = running.clone();
        tighter.default_args = [split(&next).1, split(running).0].concat();
        tighter.contained = next.contained;
        Ok(Some(tighter))
    }
}

/// The settings that a seat's generations go by.
pub(crate) struct SeatSettings<'a> {
    snapshot: AgentsSnapshot,
    inputs: Option<&'a LaunchInputs>,
    root: std::path::PathBuf,
    /// The seat's role, if its table applies to this launch.
    role: Option<String>,
    seat: String,
    /// What the running generation goes by.
    kept: Result<ContainmentSettings>,
    /// The error that this seat has already printed.
    told: Option<String>,
}

impl<'a> SeatSettings<'a> {
    pub(crate) fn start(
        plan: &AgentLaunchPlan,
        seat: &str,
        inputs: Option<&'a LaunchInputs>,
    ) -> Self {
        // What the launch itself went by, if it has a snapshot.
        let snapshot = AgentsSnapshot::start();
        // A lane stays contained whatever its role says.
        let role = plan.role.clone().filter(|_| plan.current_spec.is_none());
        let root = plan.project_root.clone();
        Self {
            snapshot,
            // A lane keeps what it was launched with. Only Claude's
            // containment is all in its posture flags.
            inputs: inputs.filter(|inputs| {
                plan.current_spec.is_none()
                    && inputs.config.agent_type == crate::vendors::claude_profile().launch_name
            }),
            kept: ContainmentSettings::read(&root, role.as_deref()),
            root,
            role,
            seat: seat.to_string(),
            told: None,
        }
    }

    /// A child started with these settings.
    pub(crate) fn child_started(&self) {
        self.snapshot.mark_used();
    }

    fn read_again(&self) -> Result<ContainmentSettings> {
        let read = || ContainmentSettings::read(&self.root, self.role.as_deref());
        self.snapshot.refresh(read)
    }

    fn tighter(
        &self,
        running: &AgentLaunchConfig,
        plan: &AgentLaunchPlan,
        now: &Result<ContainmentSettings>,
    ) -> Result<Option<AgentLaunchConfig>> {
        match (self.inputs, &self.kept, now) {
            (Some(inputs), Ok(kept), Ok(now)) if now.only_tighter_than(kept) => {
                inputs.tightened(running, plan, now)
            }
            _ => Ok(None),
        }
    }

    /// Say what a change means for the next generation. Before the countdown,
    /// so that it can be read.
    pub(crate) fn before_countdown(&mut self, running: &AgentLaunchConfig, plan: &AgentLaunchPlan) {
        let now = self.read_again();
        self.told = now.as_ref().err().map(|error| format!("{error:#}"));
        // The next generation gets this one, and says so.
        if matches!(self.tighter(running, plan, &now), Ok(Some(_))) {
            return;
        }
        if let Some(notice) = containment_notice(&self.kept, &now, self.role.as_deref()) {
            eprintln!("{notice}");
        }
    }

    /// Right before a next generation, as a gate can hold for hours. With an
    /// invalid file, the seat goes on with the settings of its last child.
    /// True if `running` got tighter.
    pub(crate) fn before_relaunch(
        &mut self,
        running: &mut AgentLaunchConfig,
        plan: &AgentLaunchPlan,
    ) -> bool {
        let now = self.read_again();
        let tighter = self.tighter(running, plan, &now);
        if let Some(error) = now.as_ref().err().or(tighter.as_ref().err()) {
            let error = format!("{error:#}");
            if self.told.as_ref() != Some(&error) {
                eprintln!("settings: this seat keeps the last valid ones: {error}");
            }
            self.told = Some(error);
        }
        if let (Ok(Some(tighter)), Ok(now), Ok(kept)) = (tighter, now, &self.kept) {
            let changes = kept.changes(&now, self.role.as_deref());
            let line =
                format!("containment: tighter from this generation on, as set now ({changes})");
            eprintln!("{line}");
            if let Err(error) = self.log(&line, &plan.name) {
                eprintln!("warning: that is not in the seat's log: {error:#}");
            }
            *running = tighter;
            self.kept = Ok(now);
            return true;
        }
        false
    }

    /// One record in the seat's handoff log.
    fn log(&self, line: &str, handle: &str) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let seat = crate::seat_rotation::sanitize_seat(&self.seat)?;
        let dir = self.root.join(".aida/handoff").join(&seat);
        let record = serde_json::json!({
            "ts": chrono::Utc::now(), "seat": seat, "event": "containment-tightened",
            "handle": handle, "message": line,
        });
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join("log.jsonl"))?;
        log.write_all(format!("\n{record}\n").as_bytes())?;
        Ok(())
    }
}
