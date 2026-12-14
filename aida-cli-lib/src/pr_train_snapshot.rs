//! What a train proof binds of the inputs its successful member gates checked.
// trace:STORY-3181 | ai:claude

use super::*;
use crate::pr_cmd::ShipGateSpecRecord;
use serde_json::{json, Value};

/// What one member gate read. `store`: the source's real path (`None` = no
/// store, `Some(None)` = unresolvable); `withdrawn`: it applied the drain-default
/// withdrawal (off a consenting tty). trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, Default)]
pub(crate) struct GateInputs {
    store: Option<Option<PathBuf>>,
    ids: Vec<String>,
    records: Vec<ShipGateSpecRecord>,
    pub(crate) withdrawn: bool,
}

thread_local! {
    static SEEN: std::cell::RefCell<Option<Vec<GateInputs>>> = const { std::cell::RefCell::new(None) };
}

/// Run `gates`, keeping what each member gate in it read. trace:STORY-3181 | ai:claude
pub(crate) fn capture_gates<T>(gates: impl FnOnce() -> T) -> (T, Vec<GateInputs>) {
    let outer = SEEN.replace(Some(Vec::new()));
    (gates(), SEEN.replace(outer).unwrap_or_default())
}

/// While capturing, edit the latest member gate's entry. trace:STORY-3181 | ai:claude
pub(crate) fn note(edit: impl FnOnce(&mut GateInputs)) {
    SEEN.with_borrow_mut(|seen| seen.as_mut().and_then(|s| s.last_mut()).map_or((), edit));
}

/// The member gate's spec-record read, noting its store. trace:STORY-3181 | ai:claude
pub(crate) fn gate_spec_records(root: &Path, ids: &[String]) -> Vec<ShipGateSpecRecord> {
    let loaded = crate::gate::dispatch_deps::load_store_for_lookup_with_path(root);
    let records = loaded.as_ref().map_or_else(Vec::new, |(store, _)| {
        let unset_mode = crate::gate::unset_mode::UnsetModePolicy::load(root);
        crate::pr_cmd::ship_gate_spec_records_in(store, &unset_mode, ids.to_vec())
    });
    let store = loaded.map(|(_, src)| src.real_path.ok());
    SEEN.with_borrow_mut(|s| s.as_mut().map_or((), |s| s.push(GateInputs::default())));
    note(|seen| (seen.store, seen.ids, seen.records) = (store, ids.to_vec(), records.clone()));
    records
}

/// Per spec: the effective mode (after the gate's drain-default withdrawal, if it
/// applied one) and the draft-only tag; no other tag. trace:STORY-3181 | ai:claude
fn merge_policy(
    mut records: Vec<ShipGateSpecRecord>,
    paths: Option<&[String]>,
    withdraw: bool,
) -> Value {
    if withdraw {
        crate::pr_cmd::withdraw_unset_defaults(&mut records, || paths.map(<[String]>::to_vec));
    }
    let policy = |(id, tags, mode): &ShipGateSpecRecord| {
        let draft_only = crate::gate::ship::is_draft_only_tagged(tags);
        json!({"id": id, "mode": mode, "draft_only": draft_only})
    };
    records.iter().map(policy).collect()
}

/// The policy inputs a verified train's proof is bound to: the store its
/// member gates read and, per car, (PR, changed paths, normalized policy).
/// trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProofPolicy {
    pub(crate) store: Option<Option<PathBuf>>,
    pub(crate) cars: Vec<(u64, Option<Vec<String>>, Value)>,
}

impl ProofPolicy {
    /// Record what each car's member gate checked (`seen`, in car order), with
    /// paths at the immutable `base` and the car head. A re-read through the
    /// same reader refuses when the normalized policy or the store source
    /// changed; raw records (so other tags) are never compared. trace:STORY-3181 | ai:claude
    pub(crate) fn record(
        root: &Path,
        worktree: &Path,
        base: &str,
        cars: &[(u64, &str)],
        seen: Vec<GateInputs>,
    ) -> Result<Self> {
        anyhow::ensure!(
            seen.len() == cars.len(),
            "a train car's gate read is missing"
        );
        let store = seen.first().and_then(|s| s.store.clone());
        let mut out = Vec::new();
        for (&(pr, head), seen) in cars.iter().zip(seen) {
            let changed = crate::gate::unset_mode::changed_paths(worktree, base, head);
            let policy = merge_policy(seen.records, changed.as_deref(), seen.withdrawn);
            let ((), now) = capture_gates(|| drop(gate_spec_records(root, &seen.ids)));
            let now = now.into_iter().next().unwrap_or_default();
            anyhow::ensure!(
                now.store == seen.store
                    && merge_policy(now.records, changed.as_deref(), seen.withdrawn) == policy,
                "train car #{pr} spec policy or store changed after its gate; rebuild the train"
            );
            out.push((pr, changed, policy));
        }
        Ok(Self { store, cars: out })
    }
}
