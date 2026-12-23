//! Invocation-only mechanical train coverage. Stored evidence is never an authorization.
// trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:codex

use super::*;
use crate::forge::{ChangeRef, Forge, MergeMethod, MergeOptions};
use crate::gate::{approval, ledger, merge_hold_core as corpus, review_verdict as rv};
use serde_json::{json, Value};

const MAX_EVIDENCE_BYTES: u64 = 16 * 1024 * 1024;

const PATCH_VERSION: u32 = 1; // binary/full-index diff + git patch-id --verbatim

type Bodies = Vec<(String, Value)>;

#[cfg(test)]
thread_local! {
    pub(super) static TRANSPORT_BUDGET: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

// trace:STORY-3181 | ai:codex
#[cfg(test)]
pub(super) static STALLED_POLICY_READ: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> =
    std::sync::Mutex::new(None);

/// Private fields, no Deserialize/Clone or public constructor. The borrowed
/// refresh owns the normal live ports and lease for this one merge invocation.
pub(crate) struct VerifiedTrainMerge<'a> {
    root: PathBuf,
    change: ChangeRef,
    tip: String,
    evidence: Value,
    mapped: Bodies,
    refresh: Box<dyn FnMut() -> Result<(Value, Bodies)> + 'a>,
    /// BUG-2433: a forge merge subprocess was about to start; nothing refuses after this.
    reached_forge: bool,
    /// The final gate left CI undecided before any merge call was issued. The
    /// forge passes errors on as I/O errors, so the type is kept here.
    // trace:STORY-3607 | ai:codex
    ci_unavailable: Option<String>,
    /// STORY-2905: what each car's merge authority is re-judged from before
    /// every attempt: the cars (PR and spec ids), the landing policy and
    /// floor authority at the proof, and the base the stacked proof is on.
    // trace:STORY-2905 | ai:claude
    cars: Vec<(u64, Vec<String>)>,
    // trace:STORY-3181 | ai:codex
    built: &'a [Car],
    automatic_cars: Option<&'a [Car]>,
    landing: crate::gate::landing_merge::Entry,
    base_ref: String,
    base_tip: String,
}

impl VerifiedTrainMerge<'_> {
    /// Called by the shared production forge gate before EACH transport attempt.
    pub(crate) fn enforce(
        &mut self,
        forge: &dyn Forge,
        root: &Path,
        change: &ChangeRef,
        opts: &MergeOptions,
    ) -> Result<()> {
        anyhow::ensure!(
            root.canonicalize()? == self.root
                && change == &self.change
                && opts.match_head.as_deref() == Some(self.tip.as_str())
                && opts.method == MergeMethod::Rebase,
            "train merge identity or pin changed"
        );
        // Per-car merge authority and the proof's base, judged afresh before
        // each attempt (STORY-2905 S1t-b), first to fail fast, and again
        // below after the last refresh and wait. trace:STORY-2905 | ai:claude
        self.authority(root, change)?;
        let (evidence, mapped) = (self.refresh)().map_err(|e| {
            self.ci_unavailable = e.downcast_ref().map(|TrainCiUnavailable(why)| why.clone());
            e
        })?;
        // The refresh judged the CI of the train again by itself. Its record
        // may differ, for example when the train's own CI has passed by now.
        // trace:STORY-3607 | ai:codex
        let basis = |evidence: &Value| {
            let mut basis = evidence.clone();
            if let Some(keys) = basis.as_object_mut() {
                keys.remove("train_ci");
            }
            basis
        };
        anyhow::ensure!(
            basis(&evidence) == basis(&self.evidence) && mapped == self.mapped,
            "train proof or original source review evidence changed; rebuild and retest"
        );
        // trace:BUG-2584 | ai:claude
        let phase = FinalGatePhase::start("recheck: train review corpus");
        // A persisted audit is required, but it cannot create this value or
        // substitute for the live refresh above.
        let store = ledger::store_root(root)?;
        validate_ledger(&store, &format!("PR-{}", change.id))?;
        anyhow::ensure!(ledger::project::events(&store, ledger::ChangeKey::pr(change.id))
            .iter().any(|e| matches!(&e.body, ledger::EventBody::TrainCoverage { proof } if proof == &self.evidence)),
            "train coverage audit missing or changed");
        let mut hints: Vec<String> = self.evidence["specs"]
            .as_array()
            .context("train specs missing")?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        // Never narrower than the standalone gate: union the source aliases
        // with the ordinary hints for the train change itself (its branch,
        // title and commit-trailer ids).
        // trace:BUG-b6b1278890774ef993d2ebc327862470-179 | ai:claude
        hints.extend(crate::forge::corpus_gate_spec_hints(root, change));
        hints
            .iter_mut()
            .for_each(|id| *id = id.to_ascii_uppercase());
        hints.sort();
        hints.dedup();
        let bodies = read_bodies(root, change.id, &hints, &self.tip)?;
        let live_bodies: Vec<String> = bodies
            .iter()
            .map(|(_, record)| serde_json::to_string(record))
            .collect::<std::result::Result<_, _>>()?;
        // Inspect the complete corpus BEFORE mapping source artifacts away:
        // an actual at-tip blocker/conflict in a record's round history still
        // holds the train, even when that record also carries source evidence.
        let at_tip = rv::reconcile_artifacts_for_sha(
            live_bodies
                .iter()
                .filter(|body| rv::parse_recorded_verdict(body).is_none_or(|v| !v.is_closed()))
                .map(String::as_str),
            &self.tip,
        );
        if !match at_tip {
            Ok(None) => true,
            Ok(Some(kind)) => kind.approves(),
            Err(_) => false,
        } {
            let all: Vec<_> = bodies
                .iter()
                .zip(&live_bodies)
                .map(|((key, _), body)| (key.clone(), body.clone()))
                .collect();
            corpus::enforce_corpus_decision(
                root,
                change.id,
                corpus::corpus_merge_gate(change.id, &all, Some(self.tip.as_str())),
            )?;
        }
        let remaining: Vec<(String, String)> = bodies
            .into_iter()
            .filter(|(key, record)| {
                !self.mapped.iter().any(|(mapped_key, original)| {
                    mapped_key.eq_ignore_ascii_case(key) && original == record
                })
            })
            .map(|(key, record)| Ok((key, serde_json::to_string(&record)?)))
            .collect::<Result<_>>()?;
        // Original source artifacts cover only their proved cars. Everything
        // else still passes the ordinary exact-tip corpus decision (including
        // actual train-head blockers); no virtual at-tip verdict is created.
        corpus::enforce_corpus_decision(
            root,
            change.id,
            corpus::corpus_merge_gate(change.id, &remaining, Some(self.tip.as_str())),
        )?;
        drop(phase);
        let _phase = FinalGatePhase::start("recheck: train head");
        // trace:TASK-4264 | ai:codex
        let meta = forge
            .change_metadata(change.id, &mut crate::network_retry::NoopSink)
            .inspect_err(|error| crate::landing_read_failures::record(root, change.id, error))?;
        let readable = !meta.base_ref.trim().is_empty();
        let diagnostic = "train base could not be read during final gate";
        if !readable {
            crate::landing_read_failures::record(root, change.id, diagnostic);
        }
        anyhow::ensure!(
            meta.head_sha == self.tip,
            "train head moved during final gate"
        );
        anyhow::ensure!(readable, "{diagnostic}");
        anyhow::ensure!(
            meta.base_ref == self.base_ref,
            "train was moved to another base during final gate"
        );
        drop(_phase);
        // Scan history once before reading current holds. A ledger placement
        // during the scan can suppress the missing-marker finding for that PR.
        // trace:STORY-3181 | ai:codex
        let missing_markers = corpus::unrecorded_marker_removals(root);
        for pr in std::iter::once(change.id).chain(self.cars.iter().map(|(pr, _)| *pr)) {
            let record = corpus::read_hold_record(root, pr);
            let reason = record
                .as_ref()
                .map(|hold| hold.detail.as_str())
                .or_else(|| {
                    missing_markers
                        .contains(&pr)
                        .then_some(corpus::MARKER_MISSING_REASON)
                });
            if let Some(reason) = reason {
                return Err(crate::forge::MergeHoldRefusal::new(pr, reason).into());
            }
        }
        // The CI wait and hold reads can outlast a grant or mandate.
        // trace:STORY-2905 | ai:claude
        self.authority(root, change)?;
        // trace:STORY-3181 | ai:codex
        if let Some(cars) = self.automatic_cars {
            for cover in cars.iter().filter_map(|car| car.member.live_cover()) {
                anyhow::ensure!(
                    crate::gate::mandate_ship::mandate_cover_still_active(cover),
                    "automatic train mandate expired, was revoked, or was narrowed by a renewal"
                );
            }
        }
        Ok(())
    }

    // trace:STORY-3181 | ai:codex
    pub(crate) fn record_merge_launch(&mut self) {
        self.reached_forge = true;
    }

    /// Recheck authority before observing the protected base and train destination.
    // trace:STORY-3181 | ai:codex
    fn target_at_transport(&self, forge: &dyn Forge) -> Result<bool> {
        self.authority(&self.root, &self.change)?;
        let floor = crate::gate::role_authority::has_integrity_floor_authority();
        // Read the remote base identity and tip together, after the per-car
        // authority reads. The earlier fetch cannot attest to the current tip.
        let remote = origin_git(&self.root, &["ls-remote", "--symref", "origin", "HEAD"])?;
        let (targets, tips): (Vec<_>, Vec<_>) = remote
            .lines()
            .filter_map(|line| line.strip_suffix("\tHEAD"))
            .partition(|value| value.starts_with("ref: "));
        let expected = format!("ref: refs/heads/{}", self.base_ref);
        anyhow::ensure!(
            targets == [expected.as_str()],
            "the protected base changed or could not be read before the merge call"
        );
        anyhow::ensure!(
            tips == [self.base_tip.as_str()],
            "{} moved since its stacked proof",
            self.base_ref
        );
        let mut sink = crate::network_retry::NoopSink;
        let meta = forge.change_metadata(self.change.id, &mut sink)?;
        anyhow::ensure!(
            meta.head_sha == self.tip && meta.base_ref == self.base_ref,
            "the train's head or base changed before the merge call"
        );
        #[cfg(test)]
        journal::run_checkpoint_hook("late target reads done");
        // A read cut short by the limit must not count as an answer.
        crate::forge_lookup::remaining_call_budget(std::time::Duration::MAX)
            .map(|_| floor)
            .context("the checks before the merge call ran out of time")
    }

    /// An automatic train rereads labels, authority and target, then checks
    /// local spec policy, covers, seat, floor and canonical holds.
    // trace:STORY-3181 | ai:codex
    pub(crate) fn check_at_transport(&self, forge: &dyn Forge) -> Result<()> {
        use crate::gate::{mandate, unset_mode::UnsetModePolicy};
        use chrono::Utc;

        let automatic = self.automatic_cars.is_some();
        let floor_before_target = if let Some(cars) = self.automatic_cars {
            for pr in std::iter::once(self.change.id).chain(cars.iter().map(|car| car.member.pr)) {
                let labels = crate::merge_hold::fetch_pinned_change_at_transport(
                    &self.root,
                    crate::forge::ForgeKind::GitHub,
                    pr,
                )
                .and_then(|labels| labels.ok_or_else(|| "no pinned forge".into()))
                .map_err(|why| {
                    anyhow::anyhow!(
                        "the labels of #{pr} could not be read before the merge call ({why})"
                    )
                })?;
                if let Some(why) = member_label_refusal(&labels, false) {
                    anyhow::bail!("#{pr} is not merged: {why} (read before the merge call)");
                }
            }
            let limit = std::time::Duration::from_secs(15);
            #[cfg(test)]
            let limit = TRANSPORT_BUDGET.get().unwrap_or(limit);
            let floor = crate::forge_lookup::with_forge_lookup_deadline(limit, || {
                let floor = self.target_at_transport(forge)?;
                journal::before("GitHub merge call")?;
                if self.landing.policy.auto_train_supervised_under_mandate {
                    let (root, base, cars) =
                        (self.root.clone(), self.base_tip.clone(), cars.to_vec());
                    read_policy_before_deadline(move || {
                        let body = crate::trusted_config::read_local_config_at_sha(&root, &base)
                            .map_err(anyhow::Error::msg)
                            .context("spec policy unreadable before the merge call")?;
                        let mut unset = UnsetModePolicy::from_body(body.as_deref());
                        if unset.drains_any() {
                            unset = unset
                                .with_operator_layer(crate::gate::mandate_gates::operator_layer());
                        }
                        Self::check_spec_policy(&root, &base, &cars, &unset)
                    })?;
                }
                Ok::<_, anyhow::Error>(floor)
            })?;
            floor
        } else {
            false
        };
        let ended = |pr| {
            anyhow::anyhow!(
                "the mandate covering car #{pr} expired, was revoked, or was narrowed by a renewal before the merge call"
            )
        };
        let mut accepted = Vec::new();
        for car in self.built {
            for cover in [&car.member.cover, &car.member.release]
                .into_iter()
                .flatten()
            {
                let pr = car.member.pr;
                let unreadable = |cause| {
                    anyhow::anyhow!(
                        "the mandate covering car #{pr} could not be read before the merge call ({cause})"
                    )
                };
                let dir = mandate::mandate_dir().map_err(|error| unreadable(error.to_string()))?;
                let (records, warnings) =
                    mandate::load_valid(&dir, &mandate::operator_principal(), Utc::now());
                match judge_transport_cover(cover, &records, Utc::now()) {
                    TransportCover::Unreadable => {
                        let path = dir.join(format!("{}.json", cover.id));
                        let prefix = format!("ignoring mandate record {}:", path.display());
                        return Err(unreadable(
                            warnings
                                .into_iter()
                                .find(|warning| warning.starts_with(&prefix))
                                .unwrap_or_else(|| "no valid record".into()),
                        ));
                    }
                    TransportCover::Ended => return Err(ended(pr)),
                    TransportCover::Active => accepted.push((pr, cover, records)),
                }
            }
        }
        let check_holds = || -> Result<()> {
            for pr in std::iter::once(self.change.id).chain(self.cars.iter().map(|(pr, _)| *pr)) {
                if let Some(hold) = corpus::read_hold_record(&self.root, pr) {
                    return Err(crate::forge::MergeHoldRefusal::new(pr, &hold.detail).into());
                }
            }
            Ok(())
        };
        if !automatic && !accepted.is_empty() {
            check_holds()?;
        }
        let now = Utc::now();
        for (pr, cover, records) in &accepted {
            if judge_transport_cover(cover, records, now) != TransportCover::Active {
                return Err(ended(*pr));
            }
        }
        if automatic {
            self.recheck_local_seat_and_floor(floor_before_target)?;
            check_holds()?;
            #[cfg(test)]
            journal::run_checkpoint_hook("late hold reads done");
            let now = Utc::now();
            for (pr, cover, records) in accepted {
                if judge_transport_cover(cover, &records, now) != TransportCover::Active {
                    return Err(ended(pr));
                }
            }
        }
        Ok(())
    }

    // trace:STORY-3181 | ai:codex
    fn check_spec_policy(
        root: &Path,
        base: &str,
        cars: &[Car],
        unset: &crate::gate::unset_mode::UnsetModePolicy,
    ) -> Result<()> {
        let store = crate::pr_lookup::load_review_story_inventory_with(
            root,
            aida_core::GitBackend::read_regular_metadata_only,
            |path| {
                #[cfg(test)]
                {
                    let stall = STALLED_POLICY_READ.lock().unwrap().take();
                    if let Some(release) = stall {
                        let _ = release.recv();
                    }
                }
                crate::forge_lookup::remaining_call_budget(std::time::Duration::MAX)?;
                aida_core::object_store::read_regular_object_from_path(path)
            },
            || anyhow::bail!("canonical requirements store unavailable"),
        )
        .context("spec inventory could not be read before the merge call")?;
        for member in cars.iter().map(|car| &car.member) {
            check_car_policy(root, base, &store, unset, member)
                .with_context(|| format!("car #{} spec policy before the merge call", member.pr))?;
        }
        Ok(())
    }

    // Reuse the policy validated by train_recheck against the fetched base.
    // trace:STORY-3181 | ai:codex
    fn recheck_local_seat_and_floor(&self, floor_before_target: bool) -> Result<()> {
        use crate::gate::{role_authority, seat_authority, ship};

        let subject = format!("PR-{}", self.change.id);
        let advisor_only = self.landing.policy.advisor_merges();
        let seat = advisor_only
            .then(|| seat_authority::current_seat(&self.root))
            .flatten();
        let floor = role_authority::has_integrity_floor_authority();
        if let Some(why) =
            ship::floor_lapse_refusal(self.landing.floor || floor_before_target, floor, &subject)
                .or_else(|| {
                    ship::advisor_merge_refusal(advisor_only, seat.as_deref(), floor, &subject)
                })
        {
            anyhow::bail!("{why}");
        }
        Ok(())
    }

    /// [`crate::gate::landing_merge::train_recheck`] over this merge's cars,
    /// landing snapshot and proof base.
    // trace:STORY-2905 | ai:claude
    fn authority(&self, root: &Path, change: &ChangeRef) -> Result<()> {
        let _phase = FinalGatePhase::start("recheck: train merge authority");
        #[cfg(test)]
        journal::run_checkpoint_hook("recheck: train merge authority");
        crate::gate::landing_merge::train_recheck(
            root,
            change,
            &self.cars,
            &self.landing,
            &self.base_ref,
            &self.base_tip,
        )
        .map_err(|(kind, why)| kind.error(why))
    }
}

// trace:STORY-3181 | ai:codex
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TransportCover {
    Unreadable,
    Ended,
    Active,
}

pub(super) fn judge_transport_cover(
    cover: &crate::gate::mandate_ship::MandateCover,
    records: &[crate::gate::mandate::Mandate],
    now: chrono::DateTime<chrono::Utc>,
) -> TransportCover {
    use crate::gate::{mandate::state_at, mandate_ship::cover_active_in};

    if !records.iter().any(|record| record.id == cover.id) {
        TransportCover::Unreadable
    } else if cover_active_in(cover, &state_at(records, now)) {
        TransportCover::Active
    } else {
        TransportCover::Ended
    }
}

/// The sole constructor and consumer. Called from land with its actual guard;
/// normal member gates are repeated here and before each retry, under that guard.
pub(super) fn merge(
    live: &mut LiveTrainForge<'_>,
    change: &ChangeRef,
    train: &Built,
    lease: &dyn std::any::Any,
) -> Result<()> {
    let lease = lease
        .downcast_ref::<crate::merge_lock::MergeLease>()
        .context("verified train merge requires the normal live merge lease")?;
    let forge = live.forge;
    let opts = MergeOptions {
        method: MergeMethod::Rebase,
        squash_subject: None,
        squash_body: None,
        delete_branch: true,
        match_head: Some(train.tip.clone()),
    };
    let mut context = verified(live, change, train, lease)?;
    let merged = forge.merge_train_change(
        change,
        &opts,
        &mut crate::network_retry::StderrSink,
        &mut context,
    );
    // BUG-2433: only an error from (or after) an issued merge call can hide a
    // merge that took effect; a refusal before any call stays untagged, so
    // it surfaces at once instead of waiting through post-error re-reads.
    // trace:BUG-2433 | ai:claude
    match merged {
        Ok(_) => Ok(()),
        Err(e) if context.reached_forge => Err(e.context(ForgeMergeCallFailed)),
        Err(e) => Err(match context.ci_unavailable.take() {
            Some(why) => TrainCiUnavailable(why).into(),
            None => e,
        }),
    }
}

fn verified<'a>(
    live: &'a mut LiveTrainForge<'_>,
    change: &'a ChangeRef,
    train: &'a Built,
    lease: &'a crate::merge_lock::MergeLease,
) -> Result<VerifiedTrainMerge<'a>> {
    let (evidence, mapped) = collect(live, change, train, lease, "proof")?;
    // trace:BUG-2584 | ai:claude
    let phase = FinalGatePhase::start("proof: record the coverage audit");
    let root = live.project_root.canonicalize()?;
    let store = ledger::store_root(&root)?;
    let mut event = ledger::GateEvent::new(
        ledger::ChangeKey::pr(change.id),
        ledger::EventBody::TrainCoverage {
            proof: evidence.clone(),
        },
    );
    event.head = Some(train.tip.clone());
    event.base_ref = Some(live.base.clone());
    event.base_tip = Some(train.base.clone());
    validate_ledger(&store, &format!("PR-{}", change.id))?;
    let path = ledger::store::ledger_file(&store, ledger::ChangeKey::pr(change.id));
    let existing = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    ensure_budget(existing + serde_json::to_vec(&event)?.len() as u64 + 1024)?;
    ledger::record_event(&store, event).context("persisting train coverage audit")?;
    drop(phase);
    let cars = train
        .cars
        .iter()
        .map(|car| {
            let mut ids = crate::pr_ship::extract_spec_ids_from_text(&car.member.subject);
            ids.extend(crate::pr_ship::extract_spec_ids_from_text(&car.member.body));
            ids.sort();
            ids.dedup();
            (car.member.pr, ids)
        })
        .collect();
    let landing = crate::gate::landing_merge::Entry::capture(&live.project_root);
    let base_ref = live.base.clone();
    Ok(VerifiedTrainMerge {
        root,
        change: change.clone(),
        tip: train.tip.clone(),
        evidence,
        mapped,
        refresh: Box::new(|| collect(live, change, train, lease, "recheck")),
        reached_forge: false,
        ci_unavailable: None,
        cars,
        // trace:STORY-3181 | ai:codex
        built: train.cars.as_slice(),
        automatic_cars: ADVISOR_LOOP.with(|flag| flag.get().then_some(train.cars.as_slice())),
        landing,
        base_ref,
        base_tip: train.base.clone(),
    })
}

fn collect(
    live: &mut LiveTrainForge<'_>,
    change: &ChangeRef,
    train: &Built,
    lease: &crate::merge_lock::MergeLease,
    pass: &str,
) -> Result<(Value, Bodies)> {
    // One line per phase, labelled by pass: the proof is collected once, then
    // collected again before each merge attempt. trace:BUG-2584 | ai:claude
    let phase = FinalGatePhase::start(format!("{pass}: train structure"));
    live.dispatch_check()?;
    crate::standalone_implementer::refuse_under_marker("pr train")?;
    anyhow::ensure!(
        lease.covers(&live.main_worktree, &live.base, change.id),
        "train merge lease lost"
    );
    anyhow::ensure!(
        live.forge.kind() == crate::forge::ForgeKind::GitHub,
        "unsupported train forge"
    );
    let origin = git(&live.main_worktree, &["remote", "get-url", "origin"])?;
    let repository = live.main_worktree.canonicalize()?;
    let protected = crate::gate::review_carryover::protected_base(&live.main_worktree)
        .map_err(|e| anyhow::anyhow!(e.reason()))?;
    anyhow::ensure!(
        protected == live.base && change.base == live.base,
        "train protected base changed"
    );
    anyhow::ensure!(
        live.fetch_main()? == train.base,
        "train main moved; rebuild and retest"
    );
    let structure = super::timing::phase("structure verify");
    let cars = verify_structure(
        &live.main_worktree,
        train,
        super::regen::ledger_gate(&live.project_root),
    )?;
    drop(structure);
    drop(phase);
    let phase = FinalGatePhase::start(format!("{pass}: train PR state"));
    let meta = live
        .forge
        .change_metadata(change.id, &mut crate::network_retry::NoopSink)?;
    anyhow::ensure!(
        meta.state == crate::forge::ChangeState::Open
            && !meta.is_draft
            && !meta.is_cross_repository
            && meta.base_ref == live.base
            && meta.head_sha == train.tip
            && meta.head_ref == change.branch,
        "train metadata or tested head changed"
    );
    anyhow::ensure!(
        crate::pr_cmd::probe_ship_drive_block(&live.main_worktree, change.id).is_none(),
        "a live drive owns the train"
    );
    anyhow::ensure!(
        !matches!(
            crate::gate::review_marker::merge_gate(&live.main_worktree, change.id, || Some(
                train.tip.clone()
            )),
            crate::gate::review_marker::MergeGate::UnderReview(_)
        ),
        "train is under review"
    );
    anyhow::ensure!(
        corpus::read_hold(&live.main_worktree, change.id).is_none(),
        "train has a merge hold"
    );
    let labels =
        crate::merge_hold::fetch_pinned_change(&live.project_root, live.forge.kind(), change.id)
            .map_err(anyhow::Error::msg)?;
    if let Some(labels) = labels {
        anyhow::ensure!(
            member_label_refusal(&labels, false).is_none(),
            "train labels hold the merge"
        );
    }
    drop(phase);
    let phase = FinalGatePhase::start(format!("{pass}: exact-tip CI"));
    // Read CI by exact commit, never by branch. Required-check discovery must
    // itself succeed; an API error is not an empty required-check policy.
    let required = crate::forge::github_required_checks(&live.project_root, change)?;
    // Bind the live CI read and every refreshed proof to its workflow content.
    // trace:STORY-2401 | ai:codex
    let ci_key =
        crate::ci_digest::CiEvidenceKey::read(&live.project_root, &train.tip, live.forge.kind())?;
    let names: Vec<&str> = required.iter().map(String::as_str).collect();
    // Hold release can re-run a required context even after the PR-level
    // wait passed. Every proof refresh must settle the exact commit too.
    // trace:BUG-2528 | ai:codex
    let clock = ExactTipCiClock::default();
    // trace:STORY-3607 | ai:codex
    use check::train_ci_display as display;
    let root = live.main_worktree.clone();
    let read = || display::skip_identical(&root, train, change, Box::new(train_policy_read));
    let mut reuse = read();
    let (on, valid) = (reuse.is_some(), matches!(reuse, Some(Ok(_))));
    let refresh: &mut dyn FnMut() -> bool = &mut || display::refresh(&mut reuse, read);
    let run_reason = wait_exact_tip_ci(
        &ci_key.head_sha,
        &names,
        on.then_some((valid, refresh)),
        180,
        || {
            live.dispatch_check()?;
            let checks = live.forge.commit_checks(&ci_key.head_sha)?;
            let selection = if live.forge.kind() == crate::forge::ForgeKind::GitHub {
                train_runs_at(&live.project_root, &ci_key.head_sha, change)?
            } else {
                Default::default()
            };
            Ok((checks, selection))
        },
        || clock.elapsed(),
        || clock.sleep(),
    )?;
    drop(phase);
    let mut sources = Vec::new();
    let mut mapped = Vec::new();
    // trace:BUG-2438 | ai:claude
    let mut superseded = Vec::new();
    let mut all_specs = Vec::new();
    for car in &train.cars {
        if let Some(cover) = &car.member.release {
            // trace:STORY-2733 | ai:codex
            anyhow::ensure!(
                crate::gate::mandate_ship::mandate_cover_still_active(cover),
                "train release mandate expired, was revoked, or was narrowed by a renewal"
            );
        }
        let phase =
            FinalGatePhase::start_member_gate(format!("{pass}: member #{} gate", car.member.pr));
        // trace:BUG-2666 | ai:codex
        let released_member = car
            .member
            .release
            .as_ref()
            .filter(|cover| cover.checked_hold.is_some())
            .map(|_| &car.member);
        live.dispatch_check()?;
        let fresh = gate_member_with(
            &mut LiveChecks {
                project_root: &live.project_root,
                main_worktree: &live.main_worktree,
                forge: live.forge,
                base: &live.base,
                named: live.named,
                read_only: false,
                actor_probe: None,
                request_full: false,
                dry_run: false,
                released_member,
            },
            &live.base,
            car.member.pr,
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            fresh.release.is_none(),
            "train member has an active merge hold"
        );
        if car.member.release.is_none() {
            // trace:STORY-3181 | ai:codex
            let expected = car.member.live_cover();
            if expected.is_some() || ADVISOR_LOOP.with(std::cell::Cell::get) {
                anyhow::ensure!(
                    fresh.live_cover() == expected
                        && expected
                            .is_none_or(crate::gate::mandate_ship::mandate_cover_still_active),
                    "train member mandate coverage changed"
                );
            }
        }
        drop(phase);
        let _phase = FinalGatePhase::start(format!("{pass}: member #{} evidence", car.member.pr));
        anyhow::ensure!(
            fresh.head == car.member.head
                && fresh.subject == car.member.subject
                && fresh.body == car.member.body,
            "train source head or ship metadata changed"
        );
        let source = live
            .forge
            .change_metadata(fresh.pr, &mut crate::network_retry::NoopSink)?;
        anyhow::ensure!(
            source.head_sha == fresh.head && member_metadata_refusal(&source, &live.base).is_none(),
            "source metadata moved during the train gate"
        );
        // A released marker may make the fresh member gate skip mandate cover.
        // Retain the under-lease cover, but bind its audit to today's protected
        // set on every final refresh, including transport retries.
        // trace:STORY-2733 | ai:codex
        if fresh.gate_audit.is_some() {
            anyhow::ensure!(
                fresh.gate_audit == car.member.gate_audit,
                "train protected-path mandate audit changed; rebuild the train"
            );
        }
        if car.member.gate_audit.is_some() || car.member.release.is_some() {
            // trace:STORY-2733 | ai:claude
            let cover = crate::pr_train::final_live_cover(&fresh, &car.member)
                .context("train protected-path audit has no live mandate cover")?;
            anyhow::ensure!(
                crate::gate::mandate_ship::mandate_cover_still_active(cover)
                    && cover.gate_audit() == car.member.gate_audit,
                "train protected-path mandate audit changed; rebuild the train"
            );
            let evidence = crate::gate::mandate_traces::collect_pr(
                &live.main_worktree,
                &source.base_ref,
                &fresh.head,
                &source.head_sha,
            )?;
            let gates = crate::gate::mandate_gates::load_human_gates(&live.main_worktree)?;
            let paths: Vec<_> = evidence.paths.into_iter().collect();
            let current = crate::gate::mandate_ship::MandateCover::from_checked_paths(
                cover.id.clone(),
                cover.principal.clone(),
                &paths,
                &crate::gate::mandate_gates::ProtectedPaths::of(&Ok::<_, String>(gates)),
                cover.issued_supervised,
            );
            anyhow::ensure!(
                current.gate_audit() == car.member.gate_audit,
                "train protected-path mandate audit changed; rebuild the train"
            );
        }
        let metadata = json!({"state":format!("{:?}",source.state), "title":source.title,
            "author":source.author,"base":source.base_ref,"branch":source.head_ref,"head":source.head_sha,
            "draft":source.is_draft,"cross_repository":source.is_cross_repository,"repository":source.head_repo});
        let ids = merge_step_spec_ids(
            &live.project_root,
            fresh.pr,
            &source.head_ref,
            &source.title,
            &fresh.subject,
            &fresh.body,
        )?;
        let mut policy_specs =
            crate::pr_cmd::ship_gate_spec_records_for_ids(&live.project_root, ids.clone());
        for (_, tags, _) in &mut policy_specs {
            tags.sort();
            tags.dedup();
        }

        // The exact-head publication answers first, as it does at the member
        // gate. Without one, alias-aware local inputs retain every conflict.
        // These reads do not change M1 binding or spec-only routing.
        let bodies = read_bodies(&live.project_root, fresh.pr, &ids, &fresh.head)?;
        anyhow::ensure!(!bodies.is_empty(), "train source approval evidence missing");
        corpus::enforce_corpus_gate_before_merge(
            &live.project_root,
            fresh.pr,
            &ids,
            Some(&live.base),
            || Some(fresh.head.clone()),
        )?;
        let mut verdicts = Vec::new();
        for (key, record) in &bodies {
            let body = serde_json::to_string(record)?;
            let verdict = rv::parse_recorded_verdict(&body).context("unparseable source review")?;
            verdicts.push((key, record, verdict));
        }
        // Head-scoped effective verdict, the same reading the corpus gate
        // above applies: once any of the PR's keys holds a verdict reviewed
        // at the current head, a verdict reviewed at an older head is
        // superseded (it is a past round, not the standing decision). With
        // no current-head verdict every body still counts, so an off-head
        // approval stands only as the patch-identity carry-over the corpus
        // gate proved. At the same head, append-order selection is shared
        // with the corpus gate above.
        // trace:BUG-2438 | ai:claude
        let reviewed_at_head = |v: &rv::RecordedVerdict| {
            v.reviewed_sha
                .as_deref()
                .is_some_and(|sha| rv::same_reviewed_sha(sha, &fresh.head))
        };
        let at_head = verdicts
            .iter()
            .any(|(_, _, v)| !v.is_closed() && reviewed_at_head(v));
        // trace:BUG-2474 trace:TASK-2964 | ai:codex
        let raw_bodies: Vec<_> = verdicts
            .iter()
            .filter(|(_, _, verdict)| !verdict.is_closed())
            .map(|(_, record, _)| serde_json::to_string(record))
            .collect::<std::result::Result<_, _>>()?;
        let effective =
            rv::effective_recordings_for_sha(raw_bodies.iter().map(String::as_str), &fresh.head)
                .map_err(anyhow::Error::msg)?;
        let mut originals: Bodies = Vec::new();
        let mut superseded_here = Vec::new();
        let mut authority = AuthorityAnswers::default();
        for (key, record, verdict) in verdicts {
            if verdict.is_closed() {
                continue;
            }
            // Only a well-formed SHA (>= 7 hex) naming a different commit is
            // an older head; a malformed or too-short one keeps counting, so
            // the refusal it carries fails closed.
            let mut identity = record
                .as_object()
                .context("source review is not an object")?
                .clone();
            identity.remove("rounds");
            identity.remove("unarchived_rounds");
            let is_superseded = at_head
                && verdict.reviewed_sha.as_deref().is_some_and(|sha| {
                    let sha = sha.trim();
                    sha.len() >= 7
                        && sha.bytes().all(|c| c.is_ascii_hexdigit())
                        && (!rv::same_reviewed_sha(sha, &fresh.head)
                            || !effective.contains(&identity))
                });
            if is_superseded {
                // Covered by this car's current-head verdict, so the train's
                // own exact-tip corpus gate must not re-weigh it either.
                superseded_here.push((key.clone(), record.clone()));
                if !superseded.contains(&(key.clone(), record.clone())) {
                    superseded.push((key.clone(), record.clone()));
                }
                continue;
            }
            anyhow::ensure!(
                verdict.kind.approves(),
                "train source has a refusing review"
            );
            // trace:BUG-2584 | ai:claude
            let refused = authority.refused(&verdict, || {
                let policy = approval::ship_approval_policy(
                    &live.main_worktree,
                    &ids,
                    Some(&source.head_ref),
                    std::slice::from_ref(&verdict),
                );
                crate::gate::ship::approval_authority_refusal(
                    std::slice::from_ref(&verdict),
                    &policy,
                )
                .is_some()
            });
            anyhow::ensure!(!refused, "train original review authority refused");
            originals.push((key.clone(), record.clone()));
            if !mapped.contains(&(key.clone(), record.clone())) {
                mapped.push((key.clone(), record.clone()));
            }
        }
        anyhow::ensure!(
            !originals.is_empty(),
            "train car has no original authorized approval"
        );
        sources.push(json!({"pr": fresh.pr, "head": fresh.head, "branch": source.head_ref, "specs": ids, "originals": original_references(&live.project_root, &originals)?, "superseded": compact_bodies(&superseded_here)?, "metadata":metadata, "policy_specs":policy_specs, "mandate_ship_reason":fresh.live_cover().filter(|c| c.supervised_by_mode).map(|_| "supervised-by-mode")}));
        all_specs.extend(ids);
    }
    all_specs.sort();
    all_specs.dedup();
    let _phase = FinalGatePhase::start(format!("{pass}: bind the train review"));
    // The train-key exemption is ONLY the selected M1 copy bound to one of
    // these covered source aliases. Content equality at an unrelated key or
    // with an unrelated spec is not provenance. Pin the exact event too.
    let train_key = format!("PR-{}", change.id);
    let bound = ledger::project::newest_verdict_event(&live.project_root, &train_key)
        .filter(|event| {
            event
                .spec
                .as_ref()
                .is_some_and(|spec| all_specs.iter().any(|id| id.eq_ignore_ascii_case(spec)))
        })
        .filter(|event| {
            event.verdict_record().is_some_and(|record| {
                mapped
                    .iter()
                    .any(|(_, original)| original == &Value::Object(record.clone()))
            })
        });
    if let Some(event) = &bound {
        // trace:TASK-2964 | ai:codex
        // The exact bound event also owns its derived append-history views.
        // The at-tip gate still checks all retained evidence before mapping.
        let store = ledger::store_root(&live.project_root)?;
        for body in rv::bodies_with_ledger_history(&store, event).map_err(anyhow::Error::msg)? {
            mapped.push((train_key.clone(), serde_json::from_str(&body)?));
        }
    }
    // Superseded bodies join the mapped set only after the train-key binding
    // above, so an older-head refusal can never be the M1 copy it binds.
    // trace:BUG-2438 | ai:claude
    for entry in superseded {
        if !mapped.contains(&entry) {
            mapped.push(entry);
        }
    }
    anyhow::ensure!(
        live.fetch_main()? == train.base,
        "main moved during train re-gate"
    );
    let mut evidence = json!({"v": PATCH_VERSION, "repository": repository, "origin": origin,
        "change": change.id, "branch": change.branch, "base_ref": live.base,
        "base_tip": train.base, "tip": train.tip, "ci_key": ci_key, "cars": cars, "sources": sources,
        "specs": all_specs, "bound_source_event": bound.as_ref().map(compact_event).transpose()?});
    if let Some(record) = train_ci_record(reuse, run_reason) {
        evidence["train_ci"] = record;
    }
    Ok((evidence, mapped))
}

/// What the landing record says about the train's CI: the source run that
/// proved the same files, or why the train needed its own CI. Record only.
// trace:STORY-3607 | ai:codex
fn train_ci_record(reuse: check::train_ci_display::Reuse, reason: Option<&str>) -> Option<Value> {
    Some(match reuse? {
        Ok(proof) if reason.is_none() => json!({"decision": "skip", "proof": proof}),
        Ok(_) => json!({"decision": "run", "reason": reason}),
        Err(reason) => {
            let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
            let reason: String = reason.chars().take(200).collect();
            json!({"decision": "run", "reason": reason})
        }
    })
}

/// One car's approval-authority answers in one evidence pass, by verdict.
///
/// A member's ledger history expands into one body per prior verdict event,
/// and every expanded body parses to the same top-level verdict. The policy
/// re-reads the authorship ledger, every lease and session manifest, and the
/// reviewed commit's date (fetching it when absent) for each body, so a
/// 110-event history cost 226 policy reads per member per pass. The policy's
/// inputs are fixed for the car within the pass (its spec ids, branch and
/// checkout), so an equal verdict gets an equal answer: it is asked once.
/// A refusal is remembered too, and the next pass asks afresh.
// trace:BUG-2584 | ai:claude
#[derive(Default)]
struct AuthorityAnswers(Vec<(rv::RecordedVerdict, bool)>);

impl AuthorityAnswers {
    fn refused(&mut self, verdict: &rv::RecordedVerdict, ask: impl FnOnce() -> bool) -> bool {
        if let Some((_, refused)) = self.0.iter().find(|(seen, _)| seen == verdict) {
            return *refused;
        }
        let refused = ask();
        self.0.push((verdict.clone(), refused));
        refused
    }
}

// trace:BUG-2538 | ai:codex
// Audit hashes bind the exact live inputs without copying growing review histories.
// Full bodies remain invocation-local and still pass all ordinary authority checks.
fn digest(value: &impl serde::Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

fn compact_event(event: &ledger::GateEvent) -> Result<Value> {
    Ok(json!({"change": event.change, "seq": event.seq, "sha256": digest(event)?}))
}

fn compact_bodies(bodies: &Bodies) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let mut keys = std::collections::BTreeMap::<&str, (Sha256, usize)>::new();
    for (key, record) in bodies {
        let (hash, count) = keys.entry(key).or_default();
        // Fixed-size framed hashes preserve order and multiplicity per key.
        hash.update(digest(record)?.as_bytes());
        *count += 1;
    }
    Ok(Value::Array(keys.into_iter().map(|(key, (hash, count))|
        json!({"key": key, "count": count, "sha256": format!("{:x}", hash.finalize())})
    ).collect()))
}

// Pin the answering event as well as the body set: a new ledger recording
// must invalidate a sealed context even when its review body is identical.
fn original_references(root: &Path, bodies: &Bodies) -> Result<Value> {
    let mut references = compact_bodies(bodies)?;
    for entry in references
        .as_array_mut()
        .expect("body summaries are an array")
    {
        let key = entry["key"]
            .as_str()
            .context("review summary key missing")?;
        let reference = ledger::project::newest_verdict_event(root, key)
            .as_ref()
            .map(compact_event)
            .transpose()?;
        entry["ledger_reference"] = serde_json::to_value(reference)?;
    }
    Ok(references)
}

// trace:BUG-2538 | ai:codex
#[derive(Debug)]
pub(super) struct EvidenceTooLarge;

impl std::fmt::Display for EvidenceTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("train evidence would exceed the 16 MiB cap; ship this rider separately")
    }
}
impl std::error::Error for EvidenceTooLarge {}

fn ensure_budget(bytes: u64) -> Result<()> {
    if bytes > MAX_EVIDENCE_BYTES {
        return Err(EvidenceTooLarge.into());
    }
    Ok(())
}

/// Conservative byte budget before branch push, PR creation or CI. Include
/// possible M1 unbound imports, proof metadata and a MiB for event envelopes,
/// the bounded source-event reference and subsequent gate events. Recheck the
/// actual ledger plus serialized event immediately before writing the audit.
pub(super) fn preflight(live: &LiveTrainForge<'_>, train: &Built, branch: &str) -> Result<()> {
    if train.cars.is_empty() {
        return Ok(());
    }
    let mut bytes = 1024 * 1024;
    bytes += serde_json::to_vec(&verify_structure(
        &live.main_worktree,
        train,
        super::regen::ledger_gate(&live.project_root),
    )?)?
    .len() as u64;
    bytes += serde_json::to_vec(&(
        branch,
        &live.base,
        &live.project_root,
        &train.tip,
        &train.base,
    ))?
    .len() as u64;
    let mut imported = std::collections::BTreeSet::new();
    let store = ledger::store_root(&live.project_root)?;
    for car in &train.cars {
        let source = live
            .forge
            .change_metadata(car.member.pr, &mut crate::network_retry::NoopSink)?;
        let ids = resolved_member_spec_ids(
            &live.project_root,
            &source.head_ref,
            &source.title,
            &car.member.subject,
            &car.member.body,
        )?;
        let (title, subject, body) = (&source.title, &car.member.subject, &car.member.body);
        let origin = |id: &str| member_spec_id_origin(&source.head_ref, title, subject, body, id);
        let ids = aliases(&live.project_root, &ids, origin)?;
        let bodies = read_bodies(&live.project_root, car.member.pr, &ids, &car.member.head)?;
        // Budget both possible summaries using the full key set and include
        // the source envelope (not just metadata nested inside it).
        let references = original_references(&live.project_root, &bodies)?;
        let metadata = json!({"state":format!("{:?}",source.state), "title":source.title,
            "author":source.author,"base":source.base_ref,"branch":source.head_ref,"head":source.head_sha,
            "draft":source.is_draft,"cross_repository":source.is_cross_repository,"repository":source.head_repo});
        let policy = crate::pr_cmd::ship_gate_spec_records_for_ids(&live.project_root, ids.clone());
        bytes += serde_json::to_vec(&json!({"pr":car.member.pr, "head":car.member.head,
            "branch":source.head_ref, "specs":ids, "metadata":metadata, "policy_specs":policy,
            "originals":references, "superseded":references}))?
        .len() as u64;
        // The top-level spec union is no larger than the per-car alias sets.
        bytes += serde_json::to_vec(&ids)?.len() as u64;
        // M1 only binds explicit trailing subject specs; aliases overestimate
        // that set safely. Count every unbound line, including already-bound
        // ones that M1 will skip. No rider ledger history is copied by M1.
        for id in ids {
            if imported.insert(id.clone()) {
                let path = ledger::ledger_dir(&store)
                    .join("by-spec")
                    .join(format!("{id}.jsonl"));
                match std::fs::metadata(path) {
                    Ok(meta) => bytes += meta.len() * 2,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        ensure_budget(bytes)?;
    }
    ensure_budget(bytes)
}

// Keep integration tests on the real final-gate path without wall-clock polling.
// The same polling loop and deadline apply; unit tests advance logical time.
// trace:BUG-2528 | ai:codex
struct ExactTipCiClock {
    #[cfg(not(test))]
    started: std::time::Instant,
    #[cfg(test)]
    seconds: std::cell::Cell<u64>,
}

impl Default for ExactTipCiClock {
    fn default() -> Self {
        Self {
            #[cfg(not(test))]
            started: std::time::Instant::now(),
            #[cfg(test)]
            seconds: std::cell::Cell::new(0),
        }
    }
}

impl ExactTipCiClock {
    fn elapsed(&self) -> u64 {
        #[cfg(not(test))]
        {
            self.started.elapsed().as_secs()
        }
        #[cfg(test)]
        {
            self.seconds.get()
        }
    }

    fn sleep(&self) {
        #[cfg(not(test))]
        std::thread::sleep(std::time::Duration::from_secs(TRAIN_CI_POLL_SECS));
        #[cfg(test)]
        self.seconds.set(self.seconds.get() + TRAIN_CI_POLL_SECS);
    }
}

/// Only an in-flight context may defer the final decision. Never substitute
/// branch CI, an earlier green snapshot, or an unreadable observation.
/// `reuse` is set when the train may use a source proof: whether there is a
/// valid one now, and how to read it again. Return the observed green reason,
/// or None if the final snapshot omitted pending train CI using that proof.
// trace:BUG-2528 | ai:codex
fn wait_exact_tip_ci(
    tip: &str,
    required: &[&str],
    mut reuse: Option<(bool, &mut dyn FnMut() -> bool)>,
    limit_secs: u64,
    mut snapshot: impl FnMut() -> Result<(
        crate::forge::CommitChecks,
        crate::forge::tier_runs::TierSelection,
    )>,
    mut elapsed: impl FnMut() -> u64,
    mut sleep: impl FnMut(),
) -> Result<Option<&'static str>> {
    let mut proven = matches!(reuse, Some((true, _)));
    loop {
        let mut left_running = false;
        let (mut checks, mut selection) = snapshot()?;
        anyhow::ensure!(checks.sha == tip, "train exact-tip CI SHA changed");
        // trace:STORY-3607 | ai:codex
        if proven && leave_exact_tip_ci_running(&checks, &mut selection, required)? {
            proven = reuse.as_mut().is_some_and(|(_, refresh)| refresh());
            // Read again after the proof, so a job that failed meanwhile counts.
            (checks, selection) = snapshot()?;
            anyhow::ensure!(checks.sha == tip, "train exact-tip CI SHA changed");
            if proven {
                left_running = leave_exact_tip_ci_running(&checks, &mut selection, required)?;
            }
        }
        match selection.judge_commit_checks(checks, required)? {
            crate::forge::CommitCi::Green => {
                let passed = selection.selected.iter().any(|run| {
                    run.path == ".github/workflows/ci.yml" && run.conclusion == "success"
                });
                return Ok(match (left_running, passed) {
                    (true, _) => None,
                    (false, true) => Some("the train's own CI passed"),
                    (false, false) => Some("no passing train CI run was selected; the final gate passed on the required checks present"),
                });
            }
            crate::forge::CommitCi::Pending(names) => {
                let seconds = elapsed();
                if seconds >= limit_secs && reuse.is_some() {
                    return Err(TrainCiUnavailable("Source CI proof is unavailable. The train is kept; its CI or a new proof is read on resume.".into()).into());
                }
                anyhow::ensure!(
                    seconds < limit_secs,
                    "train exact-tip required CI still pending after {limit_secs}s: {}",
                    names.join(", ")
                );
                println!(
                    "  train exact-tip CI pending ({seconds}/{limit_secs}s): {}",
                    names.join(", ")
                );
                sleep();
            }
            state => anyhow::bail!("train exact-tip required CI is not green: {state:?}"),
        }
    }
}

/// Verify the existing objects, without rebuilding timestamped commits. Exact
/// parent/message/tree and patch checks reject hand-edited Built/Car manifests.
/// `ledger` is the keyed-ledger entry the train may still row-merge (E2).
pub(crate) fn verify_structure(
    repo: &Path,
    train: &Built,
    ledger: crate::gate::train_generated::Tolerance,
) -> Result<Vec<Value>> {
    anyhow::ensure!(!train.cars.is_empty(), "empty train proof");
    let mut parent = train.base.clone();
    let mut seen = std::collections::HashSet::new();
    let mut proof = Vec::new();
    for car in &train.cars {
        anyhow::ensure!(seen.insert(car.member.pr), "duplicate train member");
        anyhow::ensure!(
            rev_parse(repo, &car.member.head)? == car.member.head,
            "source head is not full"
        );
        let ancestry = git(repo, &["rev-list", "--parents", "-n", "1", &car.commit])?;
        anyhow::ensure!(
            ancestry == format!("{} {}", car.commit, parent),
            "train car order or parent changed"
        );
        let message = git(repo, &["show", "-s", "--format=%B", &car.commit])?;
        anyhow::ensure!(
            message.trim_end() == car_message(&car.member).trim_end(),
            "train car message changed"
        );
        let fork =
            crate::gate::review_carryover::single_merge_base(repo, &train.base, &car.member.head)
                .map_err(|e| anyhow::anyhow!(e.reason()))?;
        // A row-merged car (E2) is proved by its patch-id without the ledger
        // and by rebuilding its row merge. trace:TASK-3966 | ai:claude
        // A derived-exclusion car (E1) is rebuilt from the same excluded
        // list, which must be exactly the one its member earns. trace:TASK-3973 | ai:claude
        let exclude: Vec<&str> = car.row_merged.iter().map(String::as_str).collect();
        let row_merge = exclude == [crate::gate::train_generated::LEDGER];
        if !exclude.is_empty() {
            let paths =
                super::regen::touched(repo, &fork, &car.member.head).map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                match row_merge {
                    true => ledger.ledger.is_some_and(|e| {
                        crate::gate::train_generated::ledger_member(e, &paths)
                    }),
                    false =>
                        exclude == crate::gate::train_generated::derived_excluded(ledger, &paths),
                },
                "train car row merge is not allowed"
            );
        }
        let patch = |from: &str, to: &str| {
            crate::gate::review_carryover::patch_id_excluding(repo, from, to, &exclude)
                .map_err(|e| anyhow::anyhow!(e.reason()))
        };
        let source_patch = patch(&fork, &car.member.head)?;
        let car_patch = patch(&parent, &car.commit)?;
        anyhow::ensure!(
            source_patch == car_patch && car_patch == car.patch_id,
            "train patch proof changed"
        );
        let tree = if exclude.is_empty() {
            git(
                repo,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--no-messages",
                    "--merge-base",
                    &fork,
                    &parent,
                    &car.member.head,
                ],
            )?
        } else if row_merge {
            super::regen::ledger_car_tree(repo, &fork, &parent, &car.member.head)?
        } else {
            super::regen::derived_car_tree(repo, &fork, &parent, &car.member.head, &exclude)
                .map_err(|e| e.unwrap_or_else(|| anyhow::anyhow!("train car exclusion changed")))?
        };
        anyhow::ensure!(
            tree.trim() == git(repo, &["rev-parse", &format!("{}^{{tree}}", car.commit)])?,
            "train car tree changed"
        );
        proof.push(json!({"pr": car.member.pr, "source": car.member.head, "fork": fork,
            "parent": parent, "commit": car.commit, "patch_id": car_patch, "message": message, "tree": tree, "row_merged": car.row_merged,
            "release_cover": car.member.release.as_ref().map(|cover| json!({"id":cover.id,"principal":cover.principal}))}));
        parent = car.commit.clone();
    }
    // At most one regeneration commit, last, on the last car. trace:TASK-3963 | ai:claude
    if let Some(regen) = &train.regen {
        let ancestry = git(repo, &["rev-list", "--parents", "-n", "1", &regen.commit])?;
        anyhow::ensure!(
            ancestry == format!("{} {}", regen.commit, parent),
            "train regeneration commit parent changed"
        );
        let message = git(repo, &["show", "-s", "--format=%B", &regen.commit])?;
        let touched =
            super::regen::touched(repo, &parent, &regen.commit).map_err(anyhow::Error::msg)?;
        crate::gate::train_generated::verify_regen(&message, &touched, regen)
            .map_err(anyhow::Error::msg)?;
        super::regen::ledger_check(repo, &parent, &regen.commit, &touched)
            .map_err(anyhow::Error::msg)?;
        proof.push(
            json!({"regen": regen.commit, "parent": parent, "message": message,
            "touched": touched, "report": regen.report}),
        );
        parent = regen.commit.clone();
    }
    anyhow::ensure!(parent == train.tip, "train tip or car count changed");
    Ok(proof)
}

/// The spec ids the merge step asks the verdict corpus about for one member:
/// every id its branch, title and car message name, through the coverage
/// filter, with each spec's aliases. The member gate asks about the same set
/// ([`MemberChecks::corpus_ids`]), so a verdict that would stop the merge
/// stops the member before the train is built.
// trace:BUG-2569 | ai:claude
pub(crate) fn merge_step_spec_ids(
    root: &Path,
    pr: u64,
    head_ref: &str,
    title: &str,
    subject: &str,
    body: &str,
) -> Result<Vec<String>> {
    let ids = resolved_member_spec_ids(root, head_ref, title, subject, body)?;
    let covered =
        crate::gate::trailer_coverage::covered_gate_ids(root, head_ref, Some(pr), ids.clone());
    // trace:TASK-3111 trace:TASK-2843 | ai:codex
    anyhow::ensure!(
        ids.is_empty() || !covered.is_empty(),
        "train source specs are uncovered by the branch/lease coverage filter"
    );
    aliases(root, &covered, |id| {
        member_spec_id_origin(head_ref, title, subject, body, id)
    })
}

// This belongs to the admitted Member, and is lost on journal recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverageBaseline {
    pub(super) branch: String,
    pub(super) title: String,
    pub(super) specs: Vec<(uuid::Uuid, String)>,
}

// trace:STORY-3181 | ai:codex
pub(super) fn covered_specs_in<'s>(
    root: &Path,
    store: &'s aida_core::RequirementsStore,
    pr: u64,
    branch: &str,
    title: &str,
    subject: &str,
    body: &str,
) -> Result<Vec<(String, &'s aida_core::Requirement)>> {
    use crate::gate::trailer_coverage::TrailerCoverage;
    use crate::pr_ship::extract_spec_ids_from_text;

    let scopes = crate::trailer_coverage::lease_scopes_for_branch(root, branch);
    for id in extract_spec_ids_from_text(branch).into_iter().chain(
        scopes
            .iter()
            .flat_map(|scope| extract_spec_ids_from_text(scope)),
    ) {
        source_spec(store, &id)?;
    }
    let coverage = TrailerCoverage::for_pr(store, branch, &scopes, Some(pr));
    let ids = resolved_member_spec_ids_in(store, branch, title, subject, body)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut specs = Vec::new();
    for id in ids {
        if coverage
            .as_ref()
            .is_some_and(|c| c.uncovered(store, &id).is_some())
        {
            continue;
        }
        let req = source_spec(store, &id)?
            .with_context(|| format!("covered spec {id} could not be resolved"))?;
        if seen.insert(req.id) {
            specs.push((id, req));
        }
    }
    Ok(specs)
}

// Bound the caller's wait even if the OS cannot cancel the worker's read.
// trace:STORY-3181 | ai:codex
fn read_policy_before_deadline(read: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    use crate::forge_lookup::{forge_lookup_deadline, with_forge_lookup_deadline_at};
    let deadline = forge_lookup_deadline().context("missing target-read deadline")?;
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(with_forge_lookup_deadline_at(Some(deadline), read));
    })?;
    receive
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .context("spec policy exceeded the target-read deadline before the merge call")??;
    crate::forge_lookup::remaining_call_budget(std::time::Duration::MAX)
        .map(|_| ())
        .context("spec policy before the merge call ran out of time")
}

// trace:STORY-3181 | ai:codex
fn check_car_policy(
    root: &Path,
    base: &str,
    store: &aida_core::RequirementsStore,
    unset: &crate::gate::unset_mode::UnsetModePolicy,
    member: &Member,
) -> Result<()> {
    let baseline = member
        .coverage_baseline
        .as_ref()
        .context("no reliable build coverage baseline")?;
    let specs = covered_specs_in(
        root,
        store,
        member.pr,
        &baseline.branch,
        &baseline.title,
        &member.subject,
        &member.body,
    )?;
    for (uuid, name) in &baseline.specs {
        if specs.iter().all(|(_, req)| req.id != *uuid) {
            anyhow::bail!("{name} was covered at build and is no longer covered");
        }
    }
    let requirements = specs.iter().map(|(_, req)| *req).collect::<Vec<_>>();
    let mut records = crate::pr_cmd::ship_gate_spec_records_with_policy(store, unset, specs);
    let draft = crate::pr_cmd::draft_only_specs_in(&records);
    anyhow::ensure!(draft.is_empty(), "review:draft-only: {draft:?}");
    if records.iter().any(|(_, _, mode)| mode.is_project_default()) {
        let paths = crate::gate::unset_mode::changed_paths(root, base, &member.head)
            .context("the car's changed paths could not be read")?;
        crate::pr_cmd::withdraw_unset_defaults(&mut records, || Some(paths));
    }
    let needs_cover = crate::gate::ship::effective_supervised_merge_holds(&records, false);
    if !needs_cover.is_empty() {
        for req in &requirements {
            if let Some(class) = crate::gate::mandate::always_human_class(req) {
                anyhow::bail!("{} requires a human ({class})", req.friendly_id());
            }
        }
        let cover = member.live_cover().context(format!(
            "supervision requires mandate coverage: {needs_cover:?}"
        ))?;
        drive_specs_refusal(store, &requirements, cover.gate_match.as_ref())
            .map_err(|why| anyhow::Error::msg(why.reason()))?;
    }
    Ok(())
}

fn spec_store(root: &Path) -> Result<aida_core::RequirementsStore> {
    crate::load_store_for_lookup(root).context("the requirements store could not be read")
}

/// The one lookup of a source spec: the literal id, then its node label
/// expanded (the store lookup is `node_alias::resolve_literal_first`). An
/// ambiguous literal id is an error, never retried as a label.
// trace:BUG-2920 | ai:claude
fn source_spec<'s>(
    store: &'s aida_core::RequirementsStore,
    id: &str,
) -> Result<Option<&'s aida_core::Requirement>> {
    let found = store.get_requirement_unambiguous(id);
    found.map_err(anyhow::Error::msg)
}

/// `ids` with each label form replaced by its spec's agreed id, for the gates
/// that compare ids as text. Every other id is kept as written.
// trace:BUG-2920 | ai:claude
pub(super) fn agreed_source_ids(root: &Path, mut ids: Vec<String>) -> Vec<String> {
    for id in &mut ids {
        let Some(expanded) = aida_core::node_alias::expand_spec_id(id) else {
            continue;
        };
        let Ok(store) = spec_store(root) else {
            *id = expanded; // never the label, which a text compare misses
            continue;
        };
        if let Ok(Some(req)) = source_spec(&store, id) {
            if !req.matches_id_ignore_case(id) {
                *id = req.display_id(); // canonical-id: gate key
            }
        }
    }
    ids
}

/// Branch names are hints: queue-work may append a rework suffix which the
/// broad ID parser includes. Only discard an unresolved branch-only hint when
/// explicit metadata supplies a resolvable spec. Ambiguous lookups still refuse,
/// and explicit unknown IDs remain inputs to the strict alias check below.
// trace:BUG-2441 | ai:codex
fn resolved_member_spec_ids(
    root: &Path,
    head_ref: &str,
    title: &str,
    subject: &str,
    body: &str,
) -> Result<Vec<String>> {
    resolved_member_spec_ids_in(&spec_store(root)?, head_ref, title, subject, body)
}

// trace:STORY-3181 | ai:codex
fn resolved_member_spec_ids_in(
    store: &aida_core::RequirementsStore,
    head_ref: &str,
    title: &str,
    subject: &str,
    body: &str,
) -> Result<Vec<String>> {
    let ids = member_spec_ids(head_ref, title, subject, body);
    let explicit = member_spec_ids("", title, subject, body);
    let mut strict = member_spec_ids("", "", subject, body);
    strict.extend(member_line_spec_ids(title));
    let mut explicit_resolves = false;
    for id in &explicit {
        explicit_resolves |= source_spec(store, id)?.is_some();
    }
    let mut out = Vec::new();
    for id in ids {
        // An unknown ID only in the title's prose (no trailing or Refs group)
        // is a word such as `non-UTF-8`, not a claim. trace:BUG-2798 | ai:claude
        let named = |list: &[String]| list.iter().any(|s| aida_core::id_identity::same_id(s, &id));
        if named(&explicit) && !named(&strict) && source_spec(store, &id)?.is_none() {
            continue;
        }
        if !explicit.contains(&id) && source_spec(store, &id)?.is_none() {
            // Queue-work appends a numeric rework suffix. Preserve the owning
            // spec's policy gates when that exact stripped hint resolves.
            // trace:TASK-3112 | ai:codex
            if let Some((base, suffix)) = id.rsplit_once('-') {
                if !suffix.is_empty()
                    && suffix.bytes().all(|b| b.is_ascii_digit())
                    && source_spec(store, base)?.is_some()
                {
                    if !out.iter().any(|s: &String| s.eq_ignore_ascii_case(base)) {
                        out.push(base.to_string());
                    }
                    continue;
                }
            }
            if explicit_resolves {
                continue;
            }
        }
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// The alias set of `ids`; an unresolved ID refuses, naming its `origin`.
// trace:BUG-2798 | ai:claude
fn aliases(root: &Path, ids: &[String], origin: impl Fn(&str) -> String) -> Result<Vec<String>> {
    // trace:BUG-2441 | ai:codex
    anyhow::ensure!(!ids.is_empty(), "train source has no resolvable spec");
    let store = spec_store(root)?;
    let mut out = ids.to_vec();
    for id in ids {
        let req = source_spec(&store, id)?
            .with_context(|| format!("unresolved train source spec {}", placed(id, origin(id))))?;
        out.extend(
            [
                req.spec_id.clone(),
                req.agreed_id.clone(),
                Some(req.display_id()), // canonical-id: alias set for gate matching
                Some(req.friendly_id()),
            ]
            .into_iter()
            .flatten(),
        );
    }
    out.iter_mut().for_each(|id| *id = id.to_ascii_uppercase());
    out.sort();
    out.dedup();
    Ok(out)
}

// trace:STORY-2492.ac540936 | ai:codex
pub(crate) fn read_bodies(root: &Path, pr: u64, ids: &[String], head: &str) -> Result<Bodies> {
    let main = crate::main_worktree_root_from(root);
    for root in [root, main.as_path()] {
        let store = ledger::store_root(root)?;
        validate_ledger(&store, &format!("PR-{pr}"))?;
        for id in ids {
            validate_ledger(&store, id)?;
        }
    }
    // The member gate accepts this exact-head signed publication. Carry the
    // same body into the mechanical source proof, without requiring a local
    // reviewer receipt or ledger copy. Query only this PR: spec aliases must
    // never project a rider's approval onto the train PR's own head.
    let key = format!("PR-{pr}");
    for site in [root, main.as_path()] {
        if let Some(publication) =
            crate::gate::review_publication::current_at_head(site, &[key.as_str()], head)
        {
            return Ok(vec![(key, serde_json::from_str(&publication.body)?)]);
        }
    }
    // trace:BUG-2569 | ai:claude — the same head-aware read the gate makes.
    corpus::corpus_gate_bodies_at(&[root, main.as_path()], pr, ids, Some(head))
        .map_err(anyhow::Error::msg)?
        .into_iter()
        .map(|(key, body)| Ok((key, serde_json::from_str(&body)?)))
        .collect()
}

/// The legacy projection intentionally tolerates torn lines. This authority
/// path must refuse unreadable/invalid ledger or index evidence instead.
fn validate_ledger(root: &Path, key: &str) -> Result<()> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    fn read(path: &Path) -> Result<Option<String>> {
        for parent in path.ancestors().skip(1) {
            if let Ok(meta) = std::fs::symlink_metadata(parent) {
                anyhow::ensure!(
                    !meta.file_type().is_symlink(),
                    "linked train evidence directory"
                );
            }
        }
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        anyhow::ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_EVIDENCE_BYTES,
            "invalid train evidence file"
        );
        let mut body = String::new();
        file.by_ref()
            .take(MAX_EVIDENCE_BYTES + 1)
            .read_to_string(&mut body)?;
        anyhow::ensure!(
            body.len() as u64 <= MAX_EVIDENCE_BYTES,
            "train evidence too large"
        );
        Ok(Some(body))
    }
    let dir = ledger::ledger_dir(root);
    let key = key.to_ascii_uppercase();
    anyhow::ensure!(
        !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !key.starts_with('.'),
        "invalid train evidence key"
    );
    if ledger::ChangeKey::parse(&key).is_some() {
        if let Some(body) = read(&dir.join(format!("{key}.jsonl")))? {
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                let event: ledger::GateEvent = serde_json::from_str(line)?;
                // trace:BUG-2531 | ai:claude — readers accept every version.
                anyhow::ensure!(
                    (1..=ledger::event::EVENT_VERSION).contains(&event.v) && event.change == key,
                    "train evidence identity/version changed"
                );
            }
        }
    } else {
        if let Some(body) = read(&dir.join("by-spec").join(format!("{key}.json")))? {
            let index: Value = serde_json::from_str(&body)?;
            for change in index["changes"]
                .as_array()
                .context("invalid train spec index")?
            {
                let change = change.as_str().context("invalid indexed change")?;
                anyhow::ensure!(
                    ledger::ChangeKey::parse(change).is_some(),
                    "invalid indexed change key"
                );
                validate_ledger(root, change)?;
            }
        }
        if let Some(body) = read(&dir.join("by-spec").join(format!("{key}.jsonl")))? {
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                let event: ledger::GateEvent = serde_json::from_str(line)?;
                anyhow::ensure!(
                    (1..=ledger::event::EVENT_VERSION).contains(&event.v)
                        && event.change.eq_ignore_ascii_case(&key),
                    "invalid unbound train evidence"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/bug2406_train_tests.rs"]
mod bug2406;
