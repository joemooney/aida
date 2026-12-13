// trace:STORY-3181 | ai:codex
use super::*;
use crate::gate::mandate_gates::{GateMatch, PathSource};
use aida_core::{ExecutionMode, ExecutionMode::*, Requirement, RequirementsStore};

fn check(
    count: usize,
    modes: Option<&[Option<ExecutionMode>]>,
    hit: Option<&GateMatch>,
) -> std::result::Result<(), MemberGateError> {
    let policy = crate::landing_policy::LandingPolicy {
        auto_train_supervised_under_mandate: true,
        ..Default::default()
    };
    let store = modes.map(|modes| {
        let mut store = RequirementsStore::new();
        for (index, mode) in modes.iter().enumerate() {
            let mut req = Requirement::new("fixture".into(), String::new());
            req.spec_id = Some(format!("TASK-{}", index + 1));
            req.execution_mode = *mode;
            store.requirements.push(req);
        }
        store
    });
    let ids = (1..=count).map(|n| format!("TASK-{n}")).collect::<Vec<_>>();
    drive_lane_refusal(&policy, &ids, store.as_ref(), hit)
}

fn refused(result: std::result::Result<(), MemberGateError>, cause: &str) {
    assert!(
        matches!(result, Err(MemberGateError::Refused(ref why)) if why.contains(cause)),
        "{result:?}"
    );
}

#[test]
fn t3_checks_every_shipped_spec() {
    for mode in [Guided, Operator, Decide, Drain] {
        refused(
            check(2, Some(&[Some(Drive), Some(mode)]), None),
            &format!("TASK-2 is {mode}"),
        );
    }
}

#[test]
fn t4_unset_is_supervised() {
    refused(
        check(1, Some(&[None]), None),
        "TASK-1 is unset (supervised)",
    );
}

#[test]
fn t5_refuses_the_protected_floor() {
    for path in ["aida-cli-lib/src/gate/ship.rs", ".aida/config.toml"] {
        let hit = GateMatch {
            path: path.into(),
            entry: path.into(),
            source: PathSource::BuiltIn,
        };
        refused(
            check(1, Some(&[Some(Drive)]), Some(&hit)),
            &format!("it changes the protected path {path}"),
        );
    }
}

#[test]
fn t6_store_failures_and_empty_ids_fail_closed() {
    let result = check(1, None, None);
    assert!(
        matches!(result, Err(MemberGateError::Unavailable(ref why)) if why.contains("could not be read")),
        "{result:?}"
    );
    for (count, cause) in [
        (0, "the PR ships no specs"),
        (2, "TASK-2 is not in the spec store"),
    ] {
        refused(check(count, Some(&[Some(Drive)]), None), cause);
    }
}
