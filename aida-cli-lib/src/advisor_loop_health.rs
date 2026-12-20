// trace:STORY-2859 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HealthOutcome {
    Healthy,
    Stopped,
    Disabled,
    NoProgress,
    Unknown,
}

#[derive(Serialize)]
pub(crate) struct HealthReceipt {
    service: &'static str,
    at: DateTime<Utc>,
    controller: HealthOutcome,
    supervisor: HealthOutcome,
    diagnostics: Vec<String>,
}

pub(crate) fn health_receipt(
    root: &Path,
    now: DateTime<Utc>,
    policy: &Result<crate::doctor_cmd::HealthPolicy>,
) -> HealthReceipt {
    probe_health(root, now, policy, crate::deputy_shell::base_dir())
}

fn probe_health(
    root: &Path,
    now: DateTime<Utc>,
    policy: &Result<crate::doctor_cmd::HealthPolicy>,
    deputy_base: Result<PathBuf>,
) -> HealthReceipt {
    let mut receipt = HealthReceipt {
        service: NAME,
        at: now,
        controller: HealthOutcome::Disabled,
        supervisor: HealthOutcome::Disabled,
        diagnostics: Vec::new(),
    };
    let observed = (|| -> Result<()> {
        let Some(dir) = directory(root, false)? else {
            return Ok(());
        };
        let Some(state) = read(&dir).context("cannot read service receipt")? else {
            return Ok(());
        };
        if crate::admission_drain::active_read_only(root, now)?
            || crate::deputy_shell::queue_in(&deputy_base?, &state.deputy)?
                .paused_path()
                .try_exists()
                .context("cannot observe deputy queue pause")?
        {
            return Ok(());
        }
        let policy = || {
            policy.as_ref().map_err(|error| {
                anyhow::anyhow!("cannot read trusted controller health policy: {error:#}")
            })
        };
        receipt.controller = receipt.assess(
            "controller",
            state.worker.as_ref(),
            state.child_grant.is_none(),
            || {
                let failures =
                    failure_state(root).context("cannot read dispatch failure receipt")?;
                Ok(failures.count >= policy()?.dispatch_failure_threshold)
            },
        );
        receipt.supervisor = receipt.assess("supervisor", state.host.as_ref(), false, || {
            let at = state.checked_at.context("missing checked_at heartbeat")?;
            anyhow::ensure!(at <= now, "checked_at heartbeat is in the future");
            Ok(now - at >= chrono::Duration::seconds(policy()?.stopped_after_secs.into()))
        });
        use HealthOutcome::{Healthy, NoProgress, Stopped};
        if matches!(receipt.supervisor, Healthy | NoProgress)
            && !state.host_active
            && !state.image_handoff
        {
            receipt.supervisor = Stopped;
            receipt
                .diagnostics
                .push("supervisor: heartbeat withdrawn".into());
        }
        Ok(())
    })();
    if let Err(error) = observed {
        receipt.controller = HealthOutcome::Unknown;
        receipt.supervisor = HealthOutcome::Unknown;
        receipt.diagnostics.push(format!("{error:#}"));
    }
    receipt
}

impl std::fmt::Display for HealthReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}  controller: {:?}  supervisor: {:?}",
            self.service, self.controller, self.supervisor
        )?;
        for diagnostic in &self.diagnostics {
            write!(f, "\n  {diagnostic}")?;
        }
        Ok(())
    }
}

impl HealthReceipt {
    fn assess(
        &mut self,
        label: &str,
        identity: Option<&Identity>,
        absent: bool,
        stalled: impl FnOnce() -> Result<bool>,
    ) -> HealthOutcome {
        use aida_core::proc_identity::{DeadReason, Verdict};
        use HealthOutcome::*;
        let reason = match identity.map(Identity::verdict) {
            None if absent => return Stopped,
            None => "missing process identity".into(),
            Some(Verdict::Dead(DeadReason::Reused)) => "PID start time mismatch".into(),
            Some(Verdict::Dead(DeadReason::Reboot)) => {
                "process identity from a different boot".into()
            }
            Some(Verdict::Dead(_)) => return Stopped,
            Some(Verdict::ForeignUnknown(reason)) => {
                format!("unverifiable process identity ({reason:?})")
            }
            Some(Verdict::Alive) => match stalled() {
                Ok(true) => return NoProgress,
                Ok(false) => return Healthy,
                Err(error) => format!("{error:#}"),
            },
        };
        self.diagnostics.push(format!("{label}: {reason}"));
        Unknown
    }

    /// Whether `doctor check --fail-on-findings` fails for this service. The
    /// service sends its own notice of consecutive dispatch failures, so a
    /// scheduled check does not fail for those alone.
    pub(crate) fn fails_check(&self, scheduled: bool) -> bool {
        use HealthOutcome::*;
        let own_notice =
            self.controller == NoProgress && matches!(self.supervisor, Healthy | Disabled);
        self.finding().is_some() && !(scheduled && own_notice)
    }

    pub(crate) fn finding(&self) -> Option<crate::DoctorFinding> {
        use HealthOutcome::*;
        [self.controller, self.supervisor]
            .into_iter()
            .any(|outcome| !matches!(outcome, Healthy | Disabled))
            .then(|| crate::DoctorFinding {
                category: "controller-health".into(),
                id: self.service.into(),
                summary: self.to_string(),
                action: if TRAIN {
                    "Inspect aida advisor loops train-status"
                } else {
                    "Inspect aida advisor loops status"
                }
                .into(),
                safe_heal: false,
            })
    }
}

#[cfg(test)]
include!("tests/story_2859_p1a_tests.rs");
