// trace:BUG-2996 | ai:codex
use crate::agent_config::{
    containment_notice, load_agent_default_flags, AgentsSnapshot, ContainmentSettings,
};
use crate::agent_launch::{guard_interactive_claude_dontask, AgentLaunchConfig};
use crate::bypass_confirm::{args_have_bypass, strip_bypass_flags};
use anyhow::Result;
use std::collections::HashSet;
use std::path::Path;

pub(crate) struct SeatSettings<'a> {
    snapshot: AgentsSnapshot,
    root: &'a Path,
    role: Option<&'a str>,
    started_with: Result<ContainmentSettings>,
    can_drop_bypass: bool,
    told: HashSet<String>,
}

impl<'a> SeatSettings<'a> {
    pub(crate) fn new(root: &'a Path, role: Option<&'a str>, can_drop_bypass: bool) -> Self {
        let snapshot = AgentsSnapshot::start();
        Self {
            snapshot,
            root,
            role,
            started_with: ContainmentSettings::read(root, role),
            can_drop_bypass,
            told: HashSet::new(),
        }
    }

    pub(crate) fn child_started(&mut self, changed: Option<ContainmentSettings>) {
        self.snapshot.mark_used();
        if let Some(changed) = changed {
            self.started_with = Ok(changed);
        }
        self.told.clear();
    }

    pub(crate) fn refresh(
        &mut self,
        running: &AgentLaunchConfig,
        attempting: bool,
    ) -> Option<(ContainmentSettings, Vec<String>)> {
        let mut candidate = None;
        let mut refusal = None;
        let now = self.snapshot.refresh(|| {
            let now = ContainmentSettings::read(self.root, self.role)?;
            // trace:BUG-2996 | ai:codex
            let tool = running.agent_type;
            let paths = crate::aida_home_dir()
                .map(|home| home.join(".aida/agents.toml"))
                .into_iter()
                .chain([self.root.join(".aida/agents.toml")]);
            for path in paths {
                let value = crate::agent_config::parse_agents_toml(&path)?;
                let flags = value
                    .as_ref()
                    .and_then(|v| v.get("agents")?.get(tool)?.get("default_flags"));
                anyhow::ensure!(
                    flags.is_none_or(|f| f
                        .as_array()
                        .is_some_and(|a| a.iter().all(toml::Value::is_str))),
                    "[agents.{tool}] default_flags must be a list of strings in {}",
                    path.display()
                );
            }
            if let Ok(old) = &self.started_with {
                if self.can_drop_bypass
                    && !running.contained
                    && args_have_bypass(&running.default_args)
                    && !old.contained
                    && !now.contained
                    && !now.role_uncontained
                    && (!now.bypass || old.bypass)
                {
                    let defaults = load_agent_default_flags(self.root, running.agent_type)?;
                    if !(args_have_bypass(&defaults) || now.bypass && defaults.is_empty()) {
                        let mut args = running.default_args.clone();
                        // trace:BUG-2996 | ai:codex
                        let removal = (|| {
                            anyhow::ensure!(
                                !args
                                    .iter()
                                    .position(|arg| arg == "--")
                                    .is_some_and(|at| args_have_bypass(&args[at + 1..])),
                                "a bypass spelling after -- is a positional argument"
                            );
                            strip_bypass_flags(&mut args);
                            anyhow::ensure!(
                                !args_have_bypass(&args),
                                "without the bypass flags another bypass would remain"
                            );
                            guard_interactive_claude_dontask(running.agent_type, &args)
                        })();
                        match removal {
                            Ok(()) => candidate = Some((now, args)),
                            Err(reason) => {
                                refusal = Some(format!(
                                    "containment: the seat keeps its arguments: {reason}"
                                ));
                            }
                        }
                    }
                }
            }
            Ok(now)
        });
        let notice = if candidate.is_some() {
            attempting.then(|| {
                "containment: removing bypass flags for the next generation (agents.toml no longer requests a bypass)".into()
            })
        } else {
            containment_notice(&self.started_with, &now, self.role)
        };
        for line in notice.into_iter().chain(refusal) {
            if self.told.insert(line.clone()) {
                eprintln!("{line}");
            }
        }
        candidate
    }
}
