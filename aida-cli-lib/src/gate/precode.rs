//! Approval prerequisites for implementation admission and advisor clearance.
// mandate-gate
// trace:STORY-2862 | ai:codex
use aida_core::{
    models::{PrecodeApproval, PrecodeClearance, PrecodeCondition, PrecodeGate},
    DatabaseBackend, Requirement, RequirementStatus,
};
use anyhow::{bail, ensure, Result};

pub(crate) fn check(req: &Requirement) -> Result<()> {
    let approval = match &req.precode {
        None => return Ok(()),
        Some(PrecodeGate::Approval(approval)) => approval,
        Some(PrecodeGate::Invalid(_)) => {
            bail!("{} has an invalid pre-code gate", req.friendly_id())
        }
    };
    let condition = match approval.condition {
        PrecodeCondition::None => return Ok(()),
        PrecodeCondition::SketchSignoff => "sketch-signoff",
        PrecodeCondition::Triage => "triage",
    };
    if has_clearance(approval) {
        return Ok(());
    }
    let id = req.friendly_id();
    // Edit resolves literal IDs before aliases, so target the stored ID.
    let target = req.spec_id.clone().unwrap_or_else(|| req.id.to_string());
    bail!("{id} requires pre-code {condition}. An advisor can record sign-off with `aida edit {target} --precode cleared`.");
}

fn has_clearance(approval: &PrecodeApproval) -> bool {
    approval
        .clearance
        .as_ref()
        .is_some_and(|c| !c.by.trim().is_empty())
}

pub(crate) fn check_scoped(root: &std::path::Path, spec: &str) -> Result<()> {
    if let Some(path) = crate::detect_distributed_store_from(root) {
        let backend = aida_core::GitBackend::open_existing(&path)?;
        if let Some(req) = backend.get_requirement_by_spec_id(spec)? {
            check(&req)?;
        }
    }
    Ok(())
}

pub(crate) fn apply_edit(req: &mut Requirement, value: &str) -> Result<bool> {
    let grant = crate::gate::seat_authority::current_grant(&crate::find_project_root()?)
        .filter(|grant| {
            grant.seat == "advisor" && !crate::role::current_role_instance_is_companion()
        })
        .ok_or_else(|| anyhow::anyhow!("--precode requires an advisor seat grant"))?;
    if value != "cleared" {
        ensure!(
            req.status == RequirementStatus::Approved,
            "--precode requires Approved status (use --status approved when approving)"
        );
        let condition = match value {
            "sketch-signoff" => PrecodeCondition::SketchSignoff,
            "triage" => PrecodeCondition::Triage,
            "none" => PrecodeCondition::None,
            _ => bail!("--precode expects sketch-signoff, triage, or none"),
        };
        req.precode = Some(PrecodeGate::Approval(PrecodeApproval {
            condition,
            clearance: None,
        }));
    } else {
        let Some(PrecodeGate::Approval(approval)) = &mut req.precode else {
            bail!("--precode cleared requires a valid pre-code condition");
        };
        ensure!(
            approval.condition != PrecodeCondition::None,
            "--precode cleared requires sketch-signoff or triage"
        );
        if has_clearance(approval) {
            return Ok(false);
        }
        approval.clearance = Some(PrecodeClearance {
            by: grant.principal,
            at: chrono::Utc::now(),
        });
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn story_2862_precode_malformed_evidence_does_not_disappear() {
        let req = Requirement::new("test".into(), String::new());
        let base = serde_yaml::to_string(&req).unwrap();
        for value in [
            "null",
            "{condition: sketch_signoff}",
            "{condition: sketch-signoff, clearance: {by: advisor}}",
            "{condition: triage, clearance: {by: ' ', at: '2026-11-29T12:07:00Z'}}",
        ] {
            let req: Requirement =
                serde_yaml::from_str(&format!("{base}precode: {value}\n")).unwrap();
            assert!(check(&req).is_err(), "{value}");
        }
    }

    #[test]
    fn story_2862_precode_signoff_command_targets_the_stored_id() {
        let node = "1234567890abcdef1234567890abcdef";
        let mut aliases = aida_core::node_alias::NodeAliasMap::default();
        aliases.set("PICKUP", node).unwrap();
        let _aliases = aida_core::node_alias::install_for_thread(aliases);

        let mut req = Requirement::new("test".into(), String::new());
        let id = format!("TASK-{node}-095");
        req.spec_id = Some(id.clone());
        req.precode = serde_yaml::from_str("{condition: sketch-signoff}").unwrap();

        let refusal = check(&req).unwrap_err().to_string();
        assert!(refusal.contains(&format!("aida edit {id} --precode cleared")));
    }
}
