//! Default-branch throughput audit.
// trace:STORY-HOME-900 | ai:codex
use crate::{admission_owner, landing_drought, pr_train::check, stalled_reviews};
use aida_core::exec_context::ExecContext;
use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use serde_json::{json, Value};
use std::{collections::BTreeMap, time::Duration};

const LANE_COVERAGE: &str =
    "Per-host lane counts omitted: shared claims cannot verify remote process liveness";

pub(crate) fn run(exec: &ExecContext, json: bool, fail: bool) -> Result<()> {
    let root = exec.project_root();
    let base = crate::trusted_config::local_default_branch_name(root)
        .unwrap_or_else(|| crate::forge::default_branch_of(root));
    let tip =
        landing_drought::last_landing(root, &base)?.context("default branch has no tip date")?;
    let age = chrono::DateTime::<Utc>::from(exec.clock().wall_now()).signed_duration_since(tip);
    let policy = landing_drought::Policy::read(crate::read_project_config_value(root).as_ref())?;
    let threshold = TimeDelta::try_minutes(policy.drought_minutes)
        .context("landing watchdog threshold exceeds supported duration")?;
    let _discovery = crate::gate::ledger::checked::DiscoveryScope::enter();
    let prs = stalled_reviews::open_prs(root)?;
    let stalls = stalled_reviews::scan(exec, |_| Ok(prs.clone()))?;
    let mut approved = BTreeMap::new();
    let forge = crate::forge::GitHubForge::for_review(root)?;
    for pr in &prs {
        if pr["baseRefName"].as_str() != Some(&base) || pr["isDraft"] != false {
            continue;
        }
        let id = pr["number"].as_u64().context("missing PR number")?;
        let head = pr["headRefOid"].as_str().context("missing PR head")?;
        if landing_drought::approved_at_head(root, id, head)?
            && crate::land::required_rollup_green(
                &pr["statusCheckRollup"],
                &forge.landing_required_checks(id)?,
            )
        {
            anyhow::ensure!(approved.insert(id, head).is_none(), "duplicate PR-{id}");
        }
    }
    let mut findings = Vec::new();
    let mut add = |category, id: String, summary: String, action: String, owner| {
        findings.push(json!({"category": category, "id": id, "summary": summary, "action": action, "owner": owner}));
    };
    let mut landable = false;
    let numbers = approved.keys().copied().collect::<Vec<_>>();
    for (pr, row) in check::next_actors_with_timeout(root, &numbers, Duration::from_secs(120))? {
        let changed = row
            .head
            .as_deref()
            .is_some_and(|head| !head.eq_ignore_ascii_case(approved[&pr]));
        let eligible = row.gate == "train-eligible" && row.head.is_some() && !changed;
        landable |= eligible;
        let owner = if row.actor == "operator" {
            "operator"
        } else {
            "advisor"
        };
        let (summary, action) = if changed {
            (
                "PR head changed during the audit".into(),
                "Rerun the throughput audit".into(),
            )
        } else if eligible {
            (row.reason, format!("Request a train for PR-{pr}"))
        } else {
            (row.reason, format!("Review `aida pr train --check {pr}`"))
        };
        add("approved-green", format!("PR-{pr}"), summary, action, owner);
    }
    for holder in admission_owner::holder_snapshot(root, true)? {
        let summary = format!(
            "{} {} ({})",
            holder.purpose,
            holder.state,
            holder.liveness()
        );
        add(
            "train-admission",
            holder.pid.to_string(),
            summary,
            "Inspect `aida pr train --status`".into(),
            "operator",
        );
    }
    for f in stalls {
        add("stalled-reviews", f.id, f.summary, f.action, "product");
    }
    findings.sort_by_cached_key(Value::to_string);
    let drought = age > threshold && landable;
    let tip_age_seconds = age.num_seconds().max(0);
    if json || crate::output_format_override() == Some(crate::OutputFormat::Json) {
        let report = json!({"base": base, "tip_age_seconds": tip_age_seconds,
            "lane_coverage": LANE_COVERAGE, "findings": findings, "drought": drought});
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{base} tip age: {tip_age_seconds}s\n{LANE_COVERAGE}");
        for f in findings {
            let field = |k| f[k].as_str().unwrap_or_default();
            let [category, id, summary, owner, action] =
                ["category", "id", "summary", "owner", "action"].map(field);
            println!("{category} {id}: {summary} [{owner}] {action}");
        }
        if drought {
            println!("Landing threshold exceeded with an eligible PR waiting");
        }
    }
    exit_on_drought(fail, drought)
}

fn exit_on_drought(fail: bool, drought: bool) -> Result<()> {
    anyhow::ensure!(!(fail && drought), crate::TypedPayloadEmitted);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throughput_required_ci_and_drought_exit() {
        let rollup = json!([{"name":"build","conclusion":"SUCCESS"}, {"name":"optional","conclusion":"FAILURE"}]);
        assert!(crate::land::required_rollup_green(
            &rollup,
            &["build".into()]
        ));
        assert!(!crate::land::required_rollup_green(
            &rollup,
            &["missing".into()]
        ));
        assert!(exit_on_drought(true, true)
            .unwrap_err()
            .is::<crate::TypedPayloadEmitted>());
        assert!(exit_on_drought(false, true).is_ok());
        assert!(exit_on_drought(true, false).is_ok());
    }
}
