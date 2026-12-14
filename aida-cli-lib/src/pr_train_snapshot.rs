//! The merge-gate inputs a verified train's proof records, the snapshot read
//! after the merge-attempt checkpoint, and their pure comparison (no I/O, no
//! clock, no store handle). Only [`ProofPolicy::record`] reads, at proof time.
// trace:STORY-3181 | ai:claude
// The snapshot is taken and compared in the forge merge closure from the next
// slice on; until then `compare` has only test callers.
#![cfg_attr(not(test), allow(dead_code))]

use super::*;
use crate::gate::ship::{self, ShipRefusal};
use crate::merge_hold::PinnedChange;
use crate::pr_cmd::ShipGateSpecRecord;
use serde_json::{json, Value};

/// The train's kind, assigned once at proof time. It decides which state the
/// final comparison reads.
// trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrainKind {
    /// Built under the advisor loop (`ADVISOR_LOOP`).
    Auto,
    /// A manual train in which at least one car has a live mandate cover.
    ManualSupervised,
    /// Every other manual train: the kind every train was before mandates.
    ManualLegacy,
}

impl TrainKind {
    pub(crate) fn of(automatic: bool, cars: &[Car]) -> Self {
        if automatic {
            Self::Auto
        } else if cars.iter().any(|car| car.member.live_cover().is_some()) {
            Self::ManualSupervised
        } else {
            Self::ManualLegacy
        }
    }
}

/// Which requirements store a read came from. Without a real path there is
/// no identity, and nothing is bound to it.
// trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreIdentity {
    pub(crate) real_path: Option<PathBuf>,
    pub(crate) distributed: bool,
}

/// One car as the proof recorded it.
// trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProofCar {
    pub(crate) pr: u64,
    /// The files the car's pinned head changes against the proof's base tip;
    /// `None` when git could not say (the drain default is then withdrawn).
    pub(crate) changed_paths: Option<Vec<String>>,
    /// [`merge_policy`] of the car's spec records at the proof.
    pub(crate) policy: Value,
    /// The car has a live mandate cover.
    pub(crate) covered: bool,
    /// The train released the car's hold under a mandate.
    pub(crate) released: bool,
}

/// The merge-gate inputs the proof recorded, for the final comparison.
// trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProofPolicy {
    /// The train PR.
    pub(crate) change: u64,
    /// The store the proof's spec records were read from; `None` = no store.
    pub(crate) store: Option<StoreIdentity>,
    /// The tty flag the proof's member gate used.
    pub(crate) tty: bool,
    /// The integrity-floor authority when the merge path started.
    pub(crate) floor: bool,
    /// The landing policy has the advisor perform merges.
    pub(crate) advisor_merges: bool,
    pub(crate) cars: Vec<ProofCar>,
}

impl ProofPolicy {
    /// Record the proof's inputs: ONE store load for every car's spec records,
    /// the paths each pinned head changes against `train.base`, and the
    /// member gate's tty flag. `evidence` is the proof `collect` returned.
    // trace:STORY-3181 | ai:claude
    pub(super) fn record(
        live: &LiveTrainForge<'_>,
        change: u64,
        train: &Built,
        evidence: &Value,
        landing: &crate::gate::landing_merge::Entry,
    ) -> Result<Self> {
        let loaded =
            crate::gate::dispatch_deps::load_store_for_lookup_with_path(&live.project_root);
        let unset_mode = crate::gate::unset_mode::UnsetModePolicy::load(&live.project_root);
        let tty = member_gate_tty(live.named);
        let sources = evidence["sources"]
            .as_array()
            .context("train sources missing")?;
        anyhow::ensure!(sources.len() == train.cars.len(), "train sources missing");
        let mut cars = Vec::new();
        for (car, source) in train.cars.iter().zip(sources) {
            let pr = car.member.pr;
            anyhow::ensure!(source["pr"] == pr, "train source #{pr} missing");
            let ids: Vec<String> = serde_json::from_value(source["specs"].clone())
                .context("train source specs missing")?;
            let records = loaded.as_ref().map_or_else(Vec::new, |(store, _)| {
                crate::pr_cmd::ship_gate_spec_records_in(store, &unset_mode, ids)
            });
            let changed_paths = crate::gate::unset_mode::changed_paths(
                &live.main_worktree,
                &train.base,
                &car.member.head,
            );
            cars.push(ProofCar {
                pr,
                policy: merge_policy(records, changed_paths.as_deref(), tty),
                changed_paths,
                covered: car.member.live_cover().is_some(),
                released: car.member.release.is_some(),
            });
        }
        Ok(Self {
            change,
            store: loaded.map(|(_, source)| StoreIdentity {
                real_path: source.real_path.ok(),
                distributed: source.distributed,
            }),
            tty,
            floor: landing.floor,
            advisor_merges: landing.policy.advisor_merges(),
            cars,
        })
    }
}

/// The state read after the merge-attempt checkpoint, each row once per
/// attempt (sketch §1 rows 1-7). Rows are keyed by PR; a PR the comparison
/// needs and the snapshot did not read once refuses.
// trace:STORY-3181 | ai:claude
#[derive(Debug, Clone, Default)]
pub(crate) struct TrainSnapshot {
    /// Row 1: the forge hold labels of the train PR and every source car;
    /// `None` = no pinned forge repository.
    pub(crate) labels: Vec<(u64, Option<PinnedChange>)>,
    /// Row 2: the store the one load read from; `None` = unreadable.
    pub(crate) store: Option<StoreIdentity>,
    /// Rows 2-3: each car's spec records with their effective modes, before
    /// the protected-path withdrawal the comparison applies.
    pub(crate) records: Vec<(u64, Vec<ShipGateSpecRecord>)>,
    /// Row 4: per car with a live cover, whether the mandate is still active.
    pub(crate) mandates: Vec<(u64, bool)>,
    /// Row 5: the integrity-floor authority now.
    pub(crate) floor: bool,
    /// Row 6: the caller's granted seat now.
    pub(crate) seat: Option<String>,
    /// Row 7: the canonical hold marker detail per PR, read last.
    pub(crate) markers: Vec<(u64, Option<String>)>,
}

/// Per spec: the effective mode after the member gate's own drain-default
/// withdrawal (skipped at a consenting tty, as there) and the draft-only tag.
/// Other tags are left out, so a categorization edit never changes it.
// trace:STORY-3181 | ai:claude
pub(crate) fn merge_policy(
    mut records: Vec<ShipGateSpecRecord>,
    changed_paths: Option<&[String]>,
    tty: bool,
) -> Value {
    if !tty {
        crate::pr_cmd::withdraw_unset_defaults(&mut records, || {
            changed_paths.map(<[String]>::to_vec)
        });
    }
    Value::Array(
        records
            .iter()
            .map(|(id, tags, mode)| {
                json!({"id": id, "mode": mode, "draft_only": ship::is_draft_only_tagged(tags)})
            })
            .collect(),
    )
}

/// The one row for `pr`. A missing or repeated row refuses: the comparison
/// never passes on state it did not read exactly once.
// trace:STORY-3181 | ai:claude
fn row<'a, T>(rows: &'a [(u64, T)], pr: u64, what: &str) -> Result<&'a T> {
    let mut found = rows.iter().filter(|(p, _)| *p == pr).map(|(_, v)| v);
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(only),
        _ => anyhow::bail!(
            "the final merge check did not read {what} of #{pr} exactly once; the train is not merged"
        ),
    }
}

/// Is the snapshot's store the one the proof recorded? A missing identity
/// never matches; `distributed_only` also refuses a legacy source.
// trace:STORY-3181 | ai:claude
fn store_bound(
    proof: Option<&StoreIdentity>,
    now: Option<&StoreIdentity>,
    distributed_only: bool,
) -> bool {
    proof.is_some_and(|p| {
        p.real_path.is_some() && (p.distributed || !distributed_only) && now == Some(p)
    })
}

/// Refuse the merge when the snapshot differs from the proof in any input the
/// train's kind is gated on (sketch §2). Pure: it reads only its arguments.
// trace:STORY-3181 | ai:claude
pub(crate) fn compare(proof: &ProofPolicy, snap: &TrainSnapshot, kind: TrainKind) -> Result<()> {
    use TrainKind::{Auto, ManualLegacy, ManualSupervised};
    let prs: Vec<u64> = std::iter::once(proof.change)
        .chain(proof.cars.iter().map(|car| car.pr))
        .collect();
    // Row 1. A car the train released under a mandate keeps its deferred
    // label, as at readiness, on a manual-supervised train only.
    for &pr in &prs {
        let released =
            kind == ManualSupervised && proof.cars.iter().any(|car| car.pr == pr && car.released);
        let labels = row(&snap.labels, pr, "the hold labels")?;
        if let Some(why) = labels
            .as_ref()
            .and_then(|c| member_label_refusal(c, released))
        {
            return Err(crate::forge::MergeHoldRefusal::new(pr, &why).into());
        }
    }
    // Rows 2-4. Manual-legacy reads no store, mode or mandate.
    let gated: Vec<&ProofCar> = match kind {
        Auto => proof.cars.iter().collect(),
        ManualSupervised => proof.cars.iter().filter(|car| car.covered).collect(),
        ManualLegacy => Vec::new(),
    };
    if kind != ManualLegacy {
        anyhow::ensure!(
            store_bound(proof.store.as_ref(), snap.store.as_ref(), kind == Auto),
            "spec store unreadable or changed during mandate collection"
        );
    }
    for car in &gated {
        let records = row(&snap.records, car.pr, "the spec records")?.clone();
        anyhow::ensure!(
            merge_policy(records, car.changed_paths.as_deref(), proof.tty) == car.policy,
            "train car #{} spec execution mode changed before the merge call; rebuild the train",
            car.pr
        );
    }
    let whose = match kind {
        Auto => "automatic train",
        _ => "train release",
    };
    for car in gated.iter().filter(|car| car.covered) {
        anyhow::ensure!(
            *row(&snap.mandates, car.pr, "the mandate")?,
            "{whose} mandate expired, was revoked, or was narrowed by a renewal"
        );
    }
    // Rows 5-6. The floor under every policy; the seat only when the advisor
    // performs merges, as in `caller_may_merge`.
    let subject = format!("PR-{}", proof.change);
    if let Some(why) = ship::floor_lapse_refusal(proof.floor, snap.floor, &subject).or_else(|| {
        ship::advisor_merge_refusal(
            proof.advisor_merges,
            snap.seat.as_deref(),
            snap.floor,
            &subject,
        )
    }) {
        return Err(ShipRefusal::Review.error(why));
    }
    // Row 7, the canonical hold markers of the train PR and every car.
    for &pr in &prs {
        if let Some(detail) = row(&snap.markers, pr, "the hold marker")? {
            return Err(crate::forge::MergeHoldRefusal::new(pr, detail).into());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/story_3181_snapshot_compare_tests.rs"]
mod story_3181_snapshot_compare_tests;
