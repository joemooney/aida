//! The timer tick's reconcile pass, report only: specs left in progress that
//! no lease, shared claim or open PR holds, and shared claims of this host
//! that the existing release check would free. It reads and returns lines;
//! it changes nothing.
// trace:STORY-4063 | ai:claude

use crate::coordination::{self, Claim};
use crate::report_cmd::backlog_report::{self, Signals};
use aida_core::models::{Requirement, RequirementStatus, RequirementType};
use chrono::{DateTime, Duration, Utc};
use std::path::Path;

/// An unheld spec is reported only after this long without activity.
const STUCK_AGE_HOURS: i64 = 2;

/// The report lines for `project_root` at `now`; empty when it has no store.
pub(crate) fn lines(project_root: &Path, now: DateTime<Utc>) -> Vec<String> {
    let Some(store) = aida_core::store_locate::detect_distributed_store_from(project_root) else {
        return Vec::new();
    };
    let reqs = match aida_core::Storage::new(store.clone()).load_for_read() {
        Ok(loaded) => loaded.requirements,
        Err(e) => {
            return vec![format!(
                "reconcile (report only): nothing listed; store: {e}"
            )]
        }
    };
    let open: Vec<&Requirement> = reqs.iter().filter(|r| is_open_work(r)).collect();
    let signals = backlog_report::read_holders(project_root, now);
    report(&open, &signals, read_claims(&store), now)
}

// trace:STORY-4063 | ai:codex
fn is_open_work(req: &Requirement) -> bool {
    !req.archived
        && req.status == RequirementStatus::InProgress
        && !crate::status_display::is_deferred(req)
        && req.req_type != RequirementType::Epic
}

/// Every shared claim on the store; one unreadable or unparseable file makes
/// the whole set unknown.
fn read_claims(store: &Path) -> Result<Vec<Claim>, String> {
    let dir = coordination::claim_path(store, "-");
    let Some(dir) = dir.parent() else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(|e| e.to_string())?,
    };
    let mut claims = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "toml") {
            let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let claim = toml::from_str(&raw).map_err(|_| format!("{} unparseable", path.display()));
            claims.push(claim?);
        }
    }
    Ok(claims)
}

/// A claim from any host holds its spec until its heartbeat passes the
/// cross-host release floor; an unreadable heartbeat holds it.
fn claim_holds(claim: &Claim, now: DateTime<Utc>) -> bool {
    claim
        .heartbeat_age_secs(now)
        .is_none_or(|age| age <= coordination::unbound_release_floor_secs(claim))
}

fn report(
    open: &[&Requirement],
    signals: &Signals,
    claims: Result<Vec<Claim>, String>,
    now: DateTime<Utc>,
) -> Vec<String> {
    // Unknown holders are never read as unheld: list nothing, say why.
    let (held, claims) = match (&signals.held, claims) {
        (None, _) => {
            let why = signals.unavailable.join("; ");
            return vec![format!(
                "reconcile (report only): nothing listed; unreadable: {why}"
            )];
        }
        (_, Err(e)) => {
            return vec![format!(
                "reconcile (report only): nothing listed; shared claims unreadable: {e}"
            )]
        }
        (Some(held), Ok(claims)) => (held, claims),
    };
    let mut held = held.clone();
    held.extend(
        (claims.iter().filter(|c| claim_holds(c, now)))
            .map(|c| c.scope.trim().to_ascii_uppercase()),
    );
    let stuck_age = Duration::hours(STUCK_AGE_HOURS);
    let stuck = backlog_report::stale_claims(open, &held, &signals.activity, now, stuck_age);
    let host = coordination::hostname();
    let releasable: Vec<&Claim> = (claims.iter())
        .filter(|c| c.host == host && coordination::exited_holder_is_dead(c, now))
        .collect();
    let mut out = vec![format!(
        "reconcile (report only): {} stuck spec(s), {} releasable claim(s)",
        stuck.len(),
        releasable.len()
    )];
    for (id, last) in stuck {
        let hours = (now - last).num_hours();
        out.push(format!("  {id} in-progress {hours}h, no lease/claim/PR"));
    }
    for c in releasable {
        let id = c.claim_id.as_deref().unwrap_or("(no id)");
        out.push(format!(
            "  claim {id} for {}: holder on this host has exited",
            c.scope
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_cmd::backlog_report::{assemble_signals, BacklogConfig, RawSignals};
    use std::collections::HashMap;

    fn now() -> DateTime<Utc> {
        "2026-12-12T12:00:00Z".parse().unwrap()
    }

    fn in_progress(id: &str, age: Duration) -> Requirement {
        let mut r = Requirement::new("work".into(), String::new());
        r.spec_id = Some(id.into());
        r.status = RequirementStatus::InProgress;
        r.modified_at = now() - age;
        r
    }

    fn signals(prs: Result<Vec<&str>, &str>, leases: Result<Vec<&str>, &str>) -> Signals {
        let change = |title: &str| crate::forge::ChangeRef {
            id: 1,
            url: String::new(),
            branch: "b".into(),
            base: "main".into(),
            title: Some(title.into()),
        };
        let raw = RawSignals {
            events: Vec::new(),
            open_changes: prs
                .map(|t| t.into_iter().map(change).collect())
                .map_err(str::to_string),
            lease_scopes: leases
                .map(|l| l.into_iter().map(str::to_string).collect())
                .map_err(str::to_string),
            churn_log: Ok(String::new()),
            landed_log: (String::new(), Vec::new()),
            opened: Ok(Vec::new()),
            activity: HashMap::new(),
        };
        let cfg = BacklogConfig::from_project_config(None).unwrap();
        assemble_signals(raw, &cfg, &HashMap::new(), now())
    }

    fn claim(scope: &str, host: &str, heartbeat_age: Duration) -> Claim {
        let hb = (now() - heartbeat_age).to_rfc3339();
        Claim {
            pid_namespace: None,
            claim_id: Some(format!("c-{scope}")),
            scope: scope.into(),
            node_id: "n".into(),
            clone_path: "/nonexistent/story-4063/clone".into(),
            checkout_is_primary: Some(false),
            host: host.into(),
            pid: u32::MAX,
            pid_start_time: None,
            agent: "a".into(),
            started_at: hb.clone(),
            heartbeat_at: hb,
            ttl_secs: coordination::DEFAULT_TTL_SECS,
            process_backed: false,
            review_verb: false,
            authorized_by: None,
            lease_id: None,
        }
    }

    // T1 + T2: an unheld spec idle 3 h is listed; 1 h, or named by an open PR, is not.
    #[test]
    fn story_4063_lists_unheld_idle_spec_only() {
        let (old, fresh) = (
            in_progress("STORY-1", Duration::hours(3)),
            in_progress("STORY-2", Duration::hours(1)),
        );
        let out = report(
            &[&old, &fresh],
            &signals(Ok(vec![]), Ok(vec![])),
            Ok(vec![]),
            now(),
        );
        assert_eq!(
            out,
            [
                "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)",
                "  STORY-1 in-progress 3h, no lease/claim/PR",
            ]
        );
        let pr = signals(Ok(vec!["feat: x (Refs STORY-1)"]), Ok(vec![]));
        assert_eq!(report(&[&old], &pr, Ok(vec![]), now()).len(), 1);
        let leased = signals(Ok(vec![]), Ok(vec!["story-1"]));
        assert_eq!(report(&[&old], &leased, Ok(vec![]), now()).len(), 1);
    }

    #[test]
    fn story_4063_deferred_specs_and_epics_are_not_stuck() {
        let idle = Duration::hours(3);
        let plain = in_progress("STORY-1", idle);
        let mut deferred = in_progress("STORY-2", idle);
        deferred.deferred = true;
        let mut tagged = in_progress("STORY-3", idle);
        tagged.tags.insert("deferred:later".into());
        let mut epic = in_progress("EPIC-4", idle);
        epic.req_type = RequirementType::Epic;
        let mut archived = in_progress("STORY-5", idle);
        archived.archived = true;

        let specs = [plain, deferred, tagged, epic, archived];
        let open: Vec<_> = specs.iter().filter(|r| is_open_work(r)).collect();
        let out = report(&open, &signals(Ok(vec![]), Ok(vec![])), Ok(vec![]), now());
        assert_eq!(
            out,
            [
                "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)",
                "  STORY-1 in-progress 3h, no lease/claim/PR",
            ]
        );
    }

    // T3: an unreadable PR or lease source lists nothing and names the source.
    #[test]
    fn story_4063_unreadable_holders_list_nothing() {
        let old = in_progress("STORY-1", Duration::hours(3));
        for (s, source) in [
            (signals(Err("gh down"), Ok(vec![])), "open PRs: gh down"),
            (signals(Ok(vec![]), Err("torn lease")), "leases: torn lease"),
        ] {
            let out = report(&[&old], &s, Ok(vec![]), now());
            assert_eq!(out.len(), 1, "{out:?}");
            assert!(
                out[0].contains("nothing listed") && out[0].contains(source),
                "{out:?}"
            );
        }
    }

    // T4: only this host's releasable claims are listed; an unparseable claim file lists nothing.
    #[test]
    fn story_4063_releasable_claims_this_host_only() {
        let here = coordination::hostname();
        let stale = Duration::days(3);
        let claims = vec![
            claim("TASK-8", &here, stale),
            claim("TASK-9", "other-host", stale),
        ];
        let out = report(&[], &signals(Ok(vec![]), Ok(vec![])), Ok(claims), now());
        assert_eq!(
            out,
            [
                "reconcile (report only): 0 stuck spec(s), 1 releasable claim(s)",
                "  claim c-TASK-8 for TASK-8: holder on this host has exited",
            ]
        );
        let store = tempfile::tempdir().unwrap();
        let dir = coordination::claim_path(store.path(), "x");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, "not = [toml").unwrap();
        let claims = read_claims(store.path());
        assert!(claims.is_err());
        let out = report(&[], &signals(Ok(vec![]), Ok(vec![])), claims, now());
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("shared claims unreadable"), "{out:?}");
    }

    // T6 (G): a remote claim past its TTL but under the floor still holds the spec.
    #[test]
    fn story_4063_remote_claim_under_floor_holds_spec() {
        let old = in_progress("STORY-1", Duration::hours(3));
        let remote = claim("STORY-1", "dell1", Duration::hours(2));
        let out = report(
            &[&old],
            &signals(Ok(vec![]), Ok(vec![])),
            Ok(vec![remote]),
            now(),
        );
        assert_eq!(
            out,
            ["reconcile (report only): 0 stuck spec(s), 0 releasable claim(s)"]
        );
        let gone = claim("STORY-1", "dell1", Duration::hours(25));
        assert_eq!(
            report(
                &[&old],
                &signals(Ok(vec![]), Ok(vec![])),
                Ok(vec![gone]),
                now()
            )
            .len(),
            2
        );
    }

    // T5: the module writes nothing, and only a non-hook tick calls it.
    #[test]
    fn story_4063_report_writes_nothing_and_hook_ticks_skip_it() {
        let src = include_str!("reconcile_report.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for banned in [
            "fs::write",
            "File::create",
            "OpenOptions",
            "remove_file",
            "rename",
            ".save(",
            "save_",
            "release_claim",
            "release_stale",
            "release_lock",
            "release_lease",
            "heal_",
            "mailbox",
            "send_",
            "create_dir",
            "set_permissions",
        ] {
            assert!(
                !body.contains(banned),
                "reconcile_report must not call {banned}"
            );
        }
        let tick = include_str!("maintenance_schedule.rs");
        assert_eq!(tick.matches("reconcile_report::lines").count(), 1);
        let call = tick.find("reconcile_report::lines").unwrap();
        let guard = tick[..call].rfind("fn full_tick_reads").unwrap();
        assert!(tick[guard..call].contains("if hook {\n        return Vec::new();"));
    }
}
