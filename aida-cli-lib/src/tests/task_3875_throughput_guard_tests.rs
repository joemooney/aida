use super::*;

// trace:TASK-3875 | ai:codex
#[test]
fn task_3875_partial_routing_reconciles_covered_prs() {
    let mut memory = Memory::default();
    let policy = Policy::default();
    let mut unknown = fact(1, &Fake::default());
    unknown.standing = Standing::Unknown("CI unreadable".into());
    let mut bare = red_pr(2, red(Vec::new(), &[]));
    bare.red = None;
    let mixed = red_pr(
        3,
        red(
            vec![
                check("Build", 1, &[], BaseCheck::Red),
                check("Test", 2, &[], BaseCheck::Pass),
            ],
            &[],
        ),
    );
    let inventory: Vec<_> = (1..=5).map(|id| change(id, "main", "topic")).collect();
    let report = build_report(
        &facts(vec![unknown, bare, mixed, fact(5, &approved(0))]),
        &policy,
        &mut memory,
        now(),
    );
    assert!(report.stuck[0].key.ends_with(":inspect"));
    assert!(report.stuck[1].key.ends_with(":inspect+base-red"));
    assert_eq!(
        plan_routes(&report, &memory, &policy, now()).seats["advisor"].new,
        report.stuck
    );

    let seed = |memory: &mut Memory, key: &str| {
        let stall = format!("STUCK-MERGE-RED:{key}:rerun");
        memory.routed.insert(stall.clone(), now());
        memory.mail_pending.insert(stall);
        memory.reruns.insert(key.into(), vec![1]);
    };
    for pr in &inventory[..4] {
        seed(&mut memory, &rerun_key(pr.id, &pr.head));
    }
    for item in &report.stuck {
        memory.routed.insert(item.key.clone(), now());
        memory.mail_pending.insert(item.key.clone());
    }
    let mut expected = memory.clone();
    seed(&mut memory, "PR-4@old");
    seed(&mut memory, "PR-6@closed");
    seed(&mut memory, &rerun_key(5, &inventory[4].head));
    expected
        .reruns
        .insert(rerun_key(5, &inventory[4].head), vec![1]);
    reconcile_routes(&report, &inventory, true, &mut memory);
    assert_eq!(memory, expected);

    let inspect = &report.stuck[0].key;
    let mut unread = fact(2, &Fake::default());
    unread.standing = Standing::Unknown("CI unreadable".into());
    let report = build_report(&facts(vec![unread]), &policy, &mut memory, now());
    assert!(report.stuck.is_empty());
    reconcile_routes(&report, &inventory, false, &mut memory);
    assert!(memory.routed.contains_key(inspect) && memory.mail_pending.contains(inspect));
}
