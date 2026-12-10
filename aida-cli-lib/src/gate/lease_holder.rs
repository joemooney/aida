//! Lease-holder authority (BUG-2912, moved verbatim from
//! `session/lease_lock.rs`): only the live recorded holder of a session lease
//! may change it through `aida session sync-branch`.
// mandate-gate
// trace:BUG-2912 | ai:claude

// trace:BUG-2912 | ai:claude
pub(crate) fn holder_observed_alive(r: &aida_core::proc_identity::HolderRecord) -> bool {
    matches!(r.observe(), Ok(aida_core::proc_identity::Verdict::Alive))
}

/// BUG-2912: `None` when `caller` is (a descendant of) the live recorded holder
/// with its recorded start time. No holder record refuses (no creator_pid).
// trace:BUG-2912 | ai:claude
pub(crate) fn sync_holder_refusal(
    l: &crate::SessionLease,
    caller: u32,
    alive: &dyn Fn(&aida_core::proc_identity::HolderRecord) -> bool,
) -> Option<String> {
    let record = crate::leases::lease_holder_record(l);
    let id = record.as_ref().and_then(|r| r.identity());
    let live = record.as_ref().is_some_and(|r| alive(r));
    let ok = id.filter(|_| live).is_some_and(|id| {
        let now = aida_core::proc_identity::ProcIdentity::capture(id.pid);
        crate::agent_registry::ancestor_depth(caller, id.pid).is_some()
            && now.is_ok_and(|now| now == *id)
            && aida_core::pid_observer::PidObserver::current().can_observe(l.pid_namespace)
    });
    let pid = id.map_or("unrecorded".into(), |id| id.pid.to_string());
    let lid = &l.id;
    (!ok).then(|| format!("not the holder of lease {lid} (holder pid {pid}); only that session can run this; otherwise use `aida session end {lid}`"))
}
