//! What a rotating seat's supervisor does when `agents.toml` changes between
//! two generations: it takes over a tighter containment, and nothing else.
// trace:BUG-2996 | ai:claude
use crate::agent_config::{containment_notice, AgentsSnapshot, ContainmentSettings};
use crate::agent_launch::{self, AgentDefaultFlagOptions, AgentLaunchConfig, AgentLaunchPlan};
use crate::session;
use anyhow::Result;

/// Operator inputs captured before applying `agents.toml`.
#[derive(Clone)]
pub(crate) struct LaunchInputs {
    pub(crate) config: AgentLaunchConfig,
    pub(crate) options: AgentDefaultFlagOptions,
    pub(crate) explicit_permission: bool,
}

/// How much AIDA holds a launch back: contained, nothing set, bypass.
// trace:BUG-2996 | ai:codex
fn tightness(contained: bool, args: &[String]) -> u8 {
    match (contained, crate::bypass_confirm::args_have_bypass(args)) {
        (_, true) => 0,
        (false, false) => 1,
        (true, false) => 2,
    }
}

struct Candidate {
    config: AgentLaunchConfig,
    wrapper_owner: Option<session::ClaudeWrapperComposition>,
}

impl LaunchInputs {
    fn tightened(
        &self,
        running: &AgentLaunchConfig,
        plan: &AgentLaunchPlan,
        now: &ContainmentSettings,
    ) -> Result<Option<Candidate>> {
        let explicit = self.explicit_permission && !self.options.role_bypass;
        if explicit
            || !self.options.use_config_defaults
            || now.role_uncontained
            || running.contained
        {
            return Ok(None);
        }
        let extra = &self.options.extra_flags;
        let tool = running.agent_type;
        if !agent_launch::split_posture_flags(tool, extra.clone())
            .1
            .is_empty()
            || tightness(false, extra) == 0
        {
            return Ok(None);
        }
        let defaults = crate::agent_config::load_agent_default_flags(&plan.project_root, tool)?;
        if tightness(false, &defaults) == 0 {
            return Ok(None);
        }
        let mut candidate = running.clone();
        crate::bypass_confirm::strip_bypass_flags(&mut candidate.default_args);
        candidate.contained =
            crate::launch_defaults::configured_containment(&plan.project_root, tool, false)??
                == session::ContainmentPosture::Aida;
        let bypass = crate::agent_config::load_agents_bypass(&plan.project_root)?;
        anyhow::ensure!(
            !(candidate.contained && bypass),
            "[agents] bypass and [agents] contained are mutually exclusive launch postures"
        );
        if bypass && defaults.is_empty() {
            return Ok(None);
        }
        let mut wrapper_owner = None;
        if candidate.contained {
            // Do not combine the generated boundary with an existing posture override.
            if !agent_launch::split_posture_flags(tool, candidate.default_args.clone())
                .1
                .is_empty()
            {
                return Ok(None);
            }
            let wrapper = agent_launch::claude_generation_wrapper(true, &plan.launch_cwd)?;
            wrapper_owner = wrapper.then(session::ClaudeWrapperComposition::enter);
            aida_core::git_ops::ensure_git_supports_contained()?;
            candidate.default_args.splice(
                0..0,
                ["--setting-sources", "project", "--settings", ""].map(str::to_string),
            );
            agent_launch::rescope_contained_settings(
                &mut candidate,
                &plan.launch_cwd,
                plan.role.as_deref(),
            )?;
        }
        agent_launch::guard_interactive_claude_dontask(tool, &candidate.default_args)?;
        Ok((tightness(candidate.contained, &candidate.default_args)
            > tightness(running.contained, &running.default_args))
        .then_some(Candidate {
            config: candidate,
            wrapper_owner,
        }))
    }
}

/// The settings that a seat's generations go by.
pub(crate) struct SeatSettings<'a> {
    snapshot: AgentsSnapshot,
    inputs: Option<&'a LaunchInputs>,
    root: std::path::PathBuf,
    role: Option<String>,
    /// Settings and launch flags owned by the last child that started.
    kept: Result<ContainmentSettings>,
    started: Option<AgentLaunchConfig>,
    pending: Option<ContainmentSettings>,
    wrapper_owner: Option<session::ClaudeWrapperComposition>,
    told: Option<String>,
}

impl<'a> SeatSettings<'a> {
    pub(crate) fn start(plan: &AgentLaunchPlan, inputs: Option<&'a LaunchInputs>) -> Self {
        let snapshot = AgentsSnapshot::start();
        let role = plan.role.clone().filter(|_| plan.current_spec.is_none());
        let root = plan.project_root.clone();
        Self {
            snapshot,
            inputs: inputs.filter(|inputs| {
                plan.current_spec.is_none()
                    && inputs.config.agent_type == crate::vendors::claude_profile().launch_name
            }),
            kept: ContainmentSettings::read(&root, role.as_deref()),
            root,
            role,
            started: None,
            pending: None,
            wrapper_owner: None,
            told: None,
        }
    }

    pub(crate) fn child_started(&mut self, config: &AgentLaunchConfig) {
        self.snapshot.mark_used();
        self.started = Some(config.clone());
        if let Some(now) = self.pending.take() {
            self.kept = Ok(now);
        }
        self.told = None;
    }

    fn read_candidate(
        &self,
        running: &AgentLaunchConfig,
        plan: &AgentLaunchPlan,
    ) -> (Result<ContainmentSettings>, Option<Candidate>) {
        match self.snapshot.refresh(|| {
            let now = ContainmentSettings::read(&self.root, self.role.as_deref())?;
            let candidate = match (self.inputs, &self.kept) {
                (Some(inputs), Ok(kept)) if now.only_tighter_than(kept) => {
                    inputs.tightened(running, plan, &now)?
                }
                _ => None,
            };
            Ok((now, candidate))
        }) {
            Ok((now, candidate)) => (Ok(now), candidate),
            Err(error) => (Err(error), None),
        }
    }

    fn notice(&mut self, now: &Result<ContainmentSettings>) {
        let notice = containment_notice(&self.kept, now, self.role.as_deref());
        if self.told != notice {
            if let Some(line) = &notice {
                eprintln!("{line}");
            }
            self.told = notice;
        }
    }

    pub(crate) fn before_countdown(&mut self, running: &AgentLaunchConfig, plan: &AgentLaunchPlan) {
        let (now, candidate) = self.read_candidate(running, plan);
        if candidate.is_none() {
            self.notice(&now);
        }
    }

    pub(crate) fn before_relaunch(
        &mut self,
        config: &mut AgentLaunchConfig,
        plan: &AgentLaunchPlan,
    ) -> bool {
        if let Some(started) = &self.started {
            config.clone_from(started);
        }
        agent_launch::reseed_session_args(
            config.agent_type,
            &mut config.default_args,
            plan.native_session_id.as_deref(),
        );
        // Keep wrapper routing once a child has started with it.
        if self.pending.take().is_some() {
            self.wrapper_owner = None;
        }
        let (now, candidate) = self.read_candidate(config, plan);
        if let (Some(candidate), Ok(now), Ok(kept)) = (candidate, &now, &self.kept) {
            let changes = kept.changes(now, self.role.as_deref());
            eprintln!("containment: the next generation starts with tighter settings ({changes})");
            *config = candidate.config;
            self.wrapper_owner = candidate.wrapper_owner;
            self.pending = Some(*now);
            true
        } else {
            self.notice(&now);
            false
        }
    }
}
