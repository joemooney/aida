use super::*;

// trace:TASK-3875 | ai:codex
#[test]
fn task_3875_partial_routing_reconciles_covered_prs() {
    let mut memory = Memory::default();
    let mut report = build_report(
        &facts(vec![fact(1, &approved(0))]),
        &Policy::default(),
        &mut memory,
        now(),
    );
    report.partial = Some("partial listing".into());
    for key in ["PR-1@old", "PR-10@old"] {
        let stall = format!("STUCK-MERGE:{key}");
        memory.routed.insert(stall.clone(), now());
        memory.mail_pending.insert(stall);
        memory.reruns.insert(key.into(), vec![1]);
    }
    reconcile_routes(&report, &mut memory);
    let kept = "STUCK-MERGE:PR-10@old";
    assert_eq!(memory.routed, [(kept.into(), now())].into());
    assert_eq!(memory.mail_pending, [kept.into()].into());
    assert_eq!(memory.reruns, [("PR-10@old".into(), vec![1])].into());
}
