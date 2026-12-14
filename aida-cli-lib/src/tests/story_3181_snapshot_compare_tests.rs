//! The pure post-checkpoint comparison, per train kind (sketch §2).
// trace:STORY-3181 | ai:claude

use super::*;
use aida_core::ExecutionMode;
use TrainKind::{Auto, ManualLegacy, ManualSupervised};

const TRAIN: u64 = 100;
/// Car 1 has a live mandate cover (on supervised and auto trains); car 2 none.
const COVERED: u64 = 1;
const PLAIN: u64 = 2;

fn record(id: &str, mode: ExecutionMode, tags: &[&str]) -> ShipGateSpecRecord {
    (
        id.to_string(),
        tags.iter().map(|t| t.to_string()).collect(),
        Some(mode).into(),
    )
}

fn records(pr: u64, mode: ExecutionMode, tags: &[&str]) -> Vec<ShipGateSpecRecord> {
    vec![record(&format!("STORY-{pr}"), mode, tags)]
}

fn store(path: &str, distributed: bool) -> Option<StoreIdentity> {
    Some(StoreIdentity {
        real_path: Some(PathBuf::from(path)),
        distributed,
    })
}

fn clear() -> PinnedChange {
    PinnedChange {
        merged: false,
        state: crate::merge_hold::ChangeState::Open,
        head_sha: None,
        hold_label: false,
        recorded_label: false,
        cleared_label: false,
    }
}

/// A proof and an unchanged snapshot of `kind`: every row read once, every
/// label and marker clear, the floor held throughout, both cars at Drive.
fn fixture(kind: TrainKind) -> (ProofPolicy, TrainSnapshot) {
    let canonical = store("/store/canonical", true);
    let car = |pr: u64| {
        let changed_paths = Some(vec![format!("src/car{pr}.rs")]);
        let drive = records(pr, ExecutionMode::Drive, &[]);
        ProofCar {
            pr,
            policy: merge_policy(drive, changed_paths.as_deref(), false),
            changed_paths,
            covered: pr == COVERED && kind != ManualLegacy,
            released: false,
        }
    };
    let proof = ProofPolicy {
        change: TRAIN,
        store: canonical.clone(),
        tty: false,
        floor: true,
        advisor_merges: false,
        cars: vec![car(COVERED), car(PLAIN)],
    };
    let prs = [TRAIN, COVERED, PLAIN];
    let snap = TrainSnapshot {
        labels: prs.iter().map(|&pr| (pr, Some(clear()))).collect(),
        store: canonical,
        records: [COVERED, PLAIN]
            .iter()
            .map(|&pr| (pr, records(pr, ExecutionMode::Drive, &[])))
            .collect(),
        mandates: vec![(COVERED, true)],
        floor: true,
        seat: None,
        markers: prs.iter().map(|&pr| (pr, None)).collect(),
    };
    (proof, snap)
}

fn set<T>(rows: &mut [(u64, T)], pr: u64, value: T) {
    rows.iter_mut().find(|(p, _)| *p == pr).unwrap().1 = value;
}

/// A typed `MergeHoldRefusal` naming `pr`.
fn hold_refusal(result: Result<()>, pr: u64) {
    let error = result.expect_err("a hold must refuse");
    error
        .downcast_ref::<crate::forge::MergeHoldRefusal>()
        .unwrap_or_else(|| panic!("not a merge-hold refusal: {error:#}"));
    let text = error.to_string();
    assert!(
        text.starts_with(&format!("refusing to merge PR-{pr}:")),
        "{text}"
    );
}

fn review_refusal(result: Result<()>) -> String {
    let error = result.expect_err("an authority lapse must refuse");
    let failure = error
        .downcast_ref::<ship::ShipFailure>()
        .unwrap_or_else(|| panic!("not a ship refusal: {error:#}"));
    assert_eq!(failure.reason, ShipRefusal::Review);
    failure.message.clone()
}

fn refusal(result: Result<()>) -> String {
    format!("{:#}", result.expect_err("must refuse"))
}

#[test]
fn story_3181_an_unchanged_snapshot_passes_for_every_kind() {
    for kind in [Auto, ManualSupervised, ManualLegacy] {
        let (proof, snap) = fixture(kind);
        compare(&proof, &snap, kind).unwrap_or_else(|e| panic!("{kind:?}: {e:#}"));
    }
}

/// T1 shape: a manual-legacy train reads no store, records or mandate, so a
/// project with only a legacy store, unreadable now, still merges.
#[test]
fn story_3181_t1_manual_legacy_with_a_legacy_only_source_passes() {
    let (mut proof, mut snap) = fixture(ManualLegacy);
    proof.store = store("/project/requirements.yaml", false);
    snap.store = None;
    snap.records.clear();
    snap.mandates.clear();
    compare(&proof, &snap, ManualLegacy).unwrap();
}

/// T4/T5 shape: the floor lapse refuses under every policy, advisor or not.
#[test]
fn story_3181_t4_t5_a_lapsed_floor_refuses_under_ci_gated_and_review_gated() {
    for kind in [ManualLegacy, Auto, ManualSupervised] {
        let (proof, mut snap) = fixture(kind);
        assert!(
            !proof.advisor_merges,
            "a non-advisor (ci- or review-gated) policy"
        );
        snap.floor = false;
        let why = review_refusal(compare(&proof, &snap, kind));
        assert!(why.contains("has lapsed"), "{kind:?}: {why}");
    }
}

/// T6 shape: an automatic car's mode moved from Drive to Guided.
#[test]
fn story_3181_t6_auto_mode_drive_to_guided_refuses() {
    let (proof, mut snap) = fixture(Auto);
    set(
        &mut snap.records,
        PLAIN,
        records(PLAIN, ExecutionMode::Guided, &[]),
    );
    let why = refusal(compare(&proof, &snap, Auto));
    assert!(why.contains("#2 spec execution mode changed"), "{why}");
}

/// Manual-supervised compares the covered cars' modes only; manual-legacy none.
#[test]
fn story_3181_mode_is_compared_by_kind() {
    let (proof, mut snap) = fixture(ManualSupervised);
    set(
        &mut snap.records,
        COVERED,
        records(COVERED, ExecutionMode::Guided, &[]),
    );
    assert!(refusal(compare(&proof, &snap, ManualSupervised)).contains("#1 spec execution mode"));
    let (proof, mut snap) = fixture(ManualSupervised);
    set(
        &mut snap.records,
        PLAIN,
        records(PLAIN, ExecutionMode::Guided, &[]),
    );
    compare(&proof, &snap, ManualSupervised).unwrap();
    let (proof, mut snap) = fixture(ManualLegacy);
    set(
        &mut snap.records,
        PLAIN,
        records(PLAIN, ExecutionMode::Guided, &[]),
    );
    compare(&proof, &snap, ManualLegacy).unwrap();
}

/// The draft-only tag is a policy field: adding it refuses an automatic train.
#[test]
fn story_3181_a_draft_only_tag_refuses_auto() {
    let (proof, mut snap) = fixture(Auto);
    let tagged = records(PLAIN, ExecutionMode::Drive, &["review:draft-only"]);
    set(&mut snap.records, PLAIN, tagged);
    assert!(refusal(compare(&proof, &snap, Auto)).contains("execution mode changed"));
}

/// T7: a hold label on a car refuses every kind with `MergeHoldRefusal`.
#[test]
fn story_3181_t7_a_hold_label_on_a_car_refuses() {
    for kind in [Auto, ManualSupervised, ManualLegacy] {
        let (proof, mut snap) = fixture(kind);
        let held = PinnedChange {
            hold_label: true,
            ..clear()
        };
        set(&mut snap.labels, PLAIN, Some(held));
        hold_refusal(compare(&proof, &snap, kind), PLAIN);
    }
}

/// A car the train released keeps its deferred label on a manual-supervised
/// train only; an automatic train refuses any hold label.
#[test]
fn story_3181_a_released_car_keeps_its_deferred_label_on_manual_supervised_only() {
    let deferred = Some(PinnedChange {
        hold_label: true,
        recorded_label: true,
        ..clear()
    });
    let (mut proof, mut snap) = fixture(ManualSupervised);
    proof.cars[0].released = true;
    set(&mut snap.labels, COVERED, deferred.clone());
    compare(&proof, &snap, ManualSupervised).unwrap();
    let (mut proof, mut snap) = fixture(Auto);
    proof.cars[0].released = true;
    set(&mut snap.labels, COVERED, deferred);
    hold_refusal(compare(&proof, &snap, Auto), COVERED);
}

/// T14/T15: a canonical hold marker on a SOURCE car only, the train PR clear.
#[test]
fn story_3181_t14_t15_a_hold_marker_on_a_source_car_only_refuses() {
    for kind in [Auto, ManualSupervised, ManualLegacy] {
        let (proof, mut snap) = fixture(kind);
        set(
            &mut snap.markers,
            PLAIN,
            Some("held by a human".to_string()),
        );
        hold_refusal(compare(&proof, &snap, kind), PLAIN);
    }
    let (proof, mut snap) = fixture(Auto);
    set(&mut snap.markers, TRAIN, Some("held".to_string()));
    hold_refusal(compare(&proof, &snap, Auto), TRAIN);
}

/// T9: the seat lapsed under an advisor-merges policy.
#[test]
fn story_3181_t9_a_seat_lapse_under_advisor_merges_refuses() {
    for kind in [Auto, ManualLegacy] {
        let (mut proof, mut snap) = fixture(kind);
        proof.advisor_merges = true;
        proof.floor = false;
        snap.floor = false;
        snap.seat = Some("advisor".to_string());
        compare(&proof, &snap, kind).unwrap();
        snap.seat = Some("implementer".to_string());
        let why = review_refusal(compare(&proof, &snap, kind));
        assert!(why.contains("advisor perform"), "{kind:?}: {why}");
        snap.seat = None;
        review_refusal(compare(&proof, &snap, kind));
    }
    // Without the advisor policy the seat is not read.
    let (proof, mut snap) = fixture(Auto);
    snap.seat = Some("implementer".to_string());
    compare(&proof, &snap, Auto).unwrap();
}

/// T10: a neutral tag never refuses; the comparison ignores tags.
#[test]
fn story_3181_t10_a_neutral_tag_added_passes() {
    for kind in [ManualLegacy, Auto, ManualSupervised] {
        let (proof, mut snap) = fixture(kind);
        for pr in [COVERED, PLAIN] {
            let tagged = records(pr, ExecutionMode::Drive, &["category:cleanup"]);
            set(&mut snap.records, pr, tagged);
        }
        compare(&proof, &snap, kind).unwrap_or_else(|e| panic!("{kind:?}: {e:#}"));
    }
}

/// T12 and the auto store pin: a different, missing, legacy or pathless
/// store refuses an automatic train.
#[test]
fn story_3181_t12_auto_with_a_different_store_identity_refuses() {
    let (proof, mut snap) = fixture(Auto);
    snap.store = store("/elsewhere/store", true);
    assert!(refusal(compare(&proof, &snap, Auto)).contains("spec store"));
    snap.store = None;
    assert!(refusal(compare(&proof, &snap, Auto)).contains("spec store"));
    let (mut proof, mut snap) = fixture(Auto);
    proof.store = store("/project/requirements.yaml", false);
    snap.store = proof.store.clone();
    assert!(refusal(compare(&proof, &snap, Auto)).contains("spec store"));
    let (mut proof, mut snap) = fixture(Auto);
    let pathless = Some(StoreIdentity {
        real_path: None,
        distributed: true,
    });
    proof.store = pathless.clone();
    snap.store = pathless;
    assert!(refusal(compare(&proof, &snap, Auto)).contains("spec store"));
}

/// T16 / Q1: a stopped mandate refuses auto and manual-supervised trains.
#[test]
fn story_3181_t16_a_stopped_mandate_refuses_auto_and_manual_supervised() {
    for (kind, whose) in [
        (Auto, "automatic train"),
        (ManualSupervised, "train release"),
    ] {
        let (proof, mut snap) = fixture(kind);
        set(&mut snap.mandates, COVERED, false);
        let why = refusal(compare(&proof, &snap, kind));
        assert!(why.contains(&format!("{whose} mandate expired")), "{why}");
    }
}

/// Q2: manual-supervised binds to the source the proof recorded, even a
/// legacy one; a different or missing source refuses.
#[test]
fn story_3181_q2_manual_supervised_binds_to_the_recorded_source() {
    let legacy = store("/project/requirements.yaml", false);
    let (mut proof, mut snap) = fixture(ManualSupervised);
    proof.store = legacy.clone();
    snap.store = legacy;
    compare(&proof, &snap, ManualSupervised).unwrap();
    snap.store = store("/other/requirements.yaml", false);
    assert!(refusal(compare(&proof, &snap, ManualSupervised)).contains("spec store"));
    snap.store = None;
    assert!(refusal(compare(&proof, &snap, ManualSupervised)).contains("spec store"));
}

/// A row the comparison needs and the snapshot did not read exactly once
/// refuses: missing state never passes.
#[test]
fn story_3181_a_missing_or_repeated_snapshot_row_refuses() {
    let (proof, mut snap) = fixture(Auto);
    snap.labels.retain(|(pr, _)| *pr != TRAIN);
    assert!(refusal(compare(&proof, &snap, Auto)).contains("exactly once"));
    let (proof, mut snap) = fixture(Auto);
    snap.markers.push((PLAIN, Some("held".to_string())));
    assert!(refusal(compare(&proof, &snap, Auto)).contains("exactly once"));
    let (proof, mut snap) = fixture(ManualSupervised);
    snap.mandates.clear();
    assert!(refusal(compare(&proof, &snap, ManualSupervised)).contains("exactly once"));
    let (proof, mut snap) = fixture(Auto);
    snap.records.retain(|(pr, _)| *pr != PLAIN);
    assert!(refusal(compare(&proof, &snap, Auto)).contains("exactly once"));
}

/// The kind is assigned from the advisor loop flag and the cars' covers.
#[test]
fn story_3181_train_kind_is_assigned_from_the_loop_flag_and_covers() {
    let car = |cover: bool| Car {
        member: Member {
            pr: 1,
            cover: cover.then(|| crate::gate::mandate_ship::MandateCover {
                gate_match: None,
                issued_supervised: true,
                supervised_by_mode: false,
                checked_hold: None,
                checked_head: None,
                id: "m-1".into(),
                principal: "joe".into(),
            }),
            ..Member::default()
        },
        commit: String::new(),
        patch_id: String::new(),
        row_merged: Vec::new(),
    };
    assert_eq!(TrainKind::of(true, &[car(false)]), Auto);
    assert_eq!(
        TrainKind::of(false, &[car(false), car(true)]),
        ManualSupervised
    );
    assert_eq!(TrainKind::of(false, &[car(false)]), ManualLegacy);
}

/// T13: withdrawal unsets a protected-path default drain. trace:STORY-3181 | ai:claude
#[test]
fn story_3181_t13_a_protected_path_project_default_drain_refuses() {
    use {crate::gate::unset_mode::ModeSource::ProjectDefault, ExecutionMode::Drain};
    let refuses = |path: &str, tty: bool| {
        let (mut proof, mut snap) = fixture(Auto);
        let mut drain = records(COVERED, Drain, &[]);
        (proof.tty, proof.cars[0].changed_paths) = (tty, Some(vec![path.into()]));
        proof.cars[0].policy = merge_policy(drain.clone(), Some(&[path.into()]), tty);
        drain[0].2.source = ProjectDefault {
            req_type: "story".into(),
            safe_paths: None,
            protected: crate::gate::mandate_gates::ProtectedPaths::floor(),
        };
        set(&mut snap.records, COVERED, drain);
        compare(&proof, &snap, Auto).is_err()
    };
    let gate = "aida-cli-lib/src/gate/ship.rs";
    assert!(refuses(gate, false) && !refuses("src/car1.rs", false) && !refuses(gate, true));
}
