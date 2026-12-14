# STORY-3181 S3: the train's post-checkpoint snapshot (sketch)

<!-- trace:STORY-3181 | ai:claude -->

Status: SKETCH. No code until the advisor signs. Base: `main` at c28848596b7.
The knob `[landing] auto_train_supervised_under_mandate` stays OFF.

## Why this sketch

#6018 (S3) was closed at f2e33a9b, and the branch `story-3181-s3-post-checkpoint-recheck`
is kept. Its re-review found four merge-gate regressions against `main`:

- **R2-1.** It refused manual trains in projects that only have the legacy store. The
  final check filtered on `source.distributed` for every train.
- **R2-2.** It lost the durable merge-attempt status. The branch moved
  `reached_forge = true` from the end of `enforce` to after the new check.
- **R2-3.** It missed a floor lapse under a non-advisor policy. The new final step
  checked the floor only when `policy.advisor_merges()` held.
- **R2-4.** The mode and label evidence could go stale. The branch read the store, then
  made one network label fetch per PR, then read the seat and the markers. A mode edit
  during the fetches was never seen again, and a label added after its fetch was missed.

The cause in each case is the same: the check re-read state piecemeal and in
different places, and some reads were scoped to the wrong kind of train. This sketch
replaces that with a single snapshot. It is taken once per attempt, then compared in
a pure function, with no I/O between the comparison and the merge call.

## 1. The snapshot

**Where.** In the `GitHubForge::merge_train_change` attempt closure
(`aida-cli-lib/src/forge.rs:2403-2438` on main), immediately after
`before_train_forge_call("GitHub merge attempt")` (forge.rs:2428). That call writes the
durable journal checkpoint. Everything slow runs before it: `enforce`'s `refresh`
(`collect`, the network work), `change_metadata`, the history scan
(`unrecorded_marker_removals`) and `authority()`, which fetches refs.

**Fields.** `TrainSnapshot`, built by `VerifiedTrainMerge::snapshot(&self, root, change)`.
Phase A does all of the snapshot's network work. Phase B is local reads only.

| # | Field | Source (one read each) | Phase |
|---|---|---|---|
| 1 | Forge hold labels for the train PR and every source car | `merge_hold::fetch_pinned_change`. The only network reads; they come first | A |
| 2 | Spec records of every car | ONE store load from the source identity the proof recorded (§2). Not one load per car | B |
| 3 | Effective execution mode per spec | The member gate's own `pr_cmd::withdraw_unset_defaults` on (2). Changed paths come from the proof and the tty flag the proof's member gate used | B |
| 4 | Mandate liveness per live cover | `mandate_ship::mandate_cover_still_active`, a local mandate-dir read | B |
| 5 | Integrity floor now | `role_authority::has_integrity_floor_authority` | B |
| 6 | Seat and grant now | `seat_authority::current_seat` (seat_authority.rs:1494) | B |
| 7 | Canonical hold markers for the train PR and every source car | `merge_hold_core::read_hold_record`, read LAST | B |

**Compare.** `compare(&ProofPolicy, &TrainSnapshot, kind) -> Result<(), Refusal>` is pure.
It has no I/O, no clock and no store handle, and it returns the existing typed refusals:

- `MergeHoldRefusal` for holds
- `ShipRefusal::Review` for floor and seat
- the existing mandate and mode messages

The closure then spawns `gh` directly. No code runs between `compare` and the spawn.

**Why nothing can go stale between the snapshot and the merge.**

1. Every field is read exactly once per attempt, and no field is read again.
2. The only network reads (row 1) run before every local read. A mode, mandate, seat or
   marker change during the fetches is therefore seen.
3. The changed paths are not re-read, because they are a function of the pinned head
   SHA and the proof's `base_tip`. Both are immutable, so the proof records the paths
   and the `git diff` subprocess leaves the final window.
4. Phase B is file reads only. The markers are read last, so a canonical hold placed
   during the store load is seen. This is the 02:05 (1) requirement.
5. The residual window is `compare` plus the process spawn. It is the same residual
   that main and S2 name. A label added during phase B is caught by the marker (7)
   when `aida merge hold` writes both. A label-only hold added from the forge UI in
   that window of milliseconds is a residual (Q3).

`retry_output` retries the closure. Each attempt writes its own checkpoint and takes its
own snapshot, so "once" means once per attempt.

## 2. Which state each train kind reads

Each train has exactly one kind, assigned at proof time and recorded in the proof:

- **auto:** `ADVISOR_LOOP` is set (`automatic_cars` is `Some`).
- **manual-supervised:** not auto, and at least one car has `member.live_cover()`, from
  a mandate release or a policy cover.
- **manual-legacy:** every other manual train. This is the kind `main` had before
  STORY-3181.

| State | auto | manual-supervised | manual-legacy |
|---|---|---|---|
| Labels (1) | read. Any hold label refuses (`member_label_refusal(_, false)`) | read. A released car keeps its deferred label (`released = true`), as at readiness | read. `member_label_refusal(_, false)`, as the member gate's label read does today (pr_train.rs:2990) |
| Store (2) | the canonical distributed store at the proof's pinned real path and snapshot (the pin in `mandate_cover`, pr_train.rs:3204-3240). Missing, different or legacy: refuse | read only for the cars with a cover, from the source identity the proof recorded. A different source refuses (Q2) | **not read** |
| Mode (3) | compared, policy fields only: `{id, effective mode, draft_only}` | compared for the covered cars | **not read**. Main's full-record comparison inside `enforce`'s refresh is unchanged |
| Mandate (4) | every live cover must still be active | every live cover must still be active (Q1) | **not read**; there are no covers |
| Floor (5) | `floor_lapse_refusal(entry.floor, now)` under **every** policy | same | same |
| Seat and grant (6) | `advisor_merge_refusal` when `advisor_merges()` | same | same |
| Markers (7) | read last. Any hold refuses | read last. Any hold refuses (a release has removed the marker) | read last. Any hold refuses |

**Manual-legacy is unchanged.** It reads no state that `main` does not already read:

- Labels, markers, floor and seat are the same sources, the same functions and the same
  refusals that `enforce` and `train_recheck` apply moments earlier.
- It reads no store, so a project with only `requirements.db` or `requirements.yaml`
  is never refused (R2-1).
- It reads no mandate, so it never needs state that only a supervised train has.
- It refuses only where `main` would refuse if the same change had happened earlier.
- It never compares tags, so a neutral tag edit lands (#6018 r1 finding 3).

## 3. Merge-attempt status: where it is persisted, and why it survives

The status is persisted in three places today:

1. **The in-process flag.** `VerifiedTrainMerge::reached_forge = true` is set at the end
   of `enforce` (pr_train_verified.rs:188), before the checkpoint. `merge()`
   (pr_train_verified.rs:239-243) tags any later error with `ForgeMergeCallFailed`.
   `land` (pr_train.rs:6015-6049) then re-reads the forge (`merged_despite_error`). With a
   journal, it returns `TrainCiUnavailable("merge call failed; resume from journal")`.
2. **The journal.** `journal::before("merge verified train")` (pr_train.rs:5996) and
   `journal::before("GitHub merge attempt")` (via pr_train.rs:194). Both call
   `pr_train_journal::update` and then `save` to the journal dir before the call.
3. **The attempt record.** `forge_calls::record` runs at process launch
   (`output_at_launch`, forge.rs:2437), giving one record per real attempt.

**Design: nothing about persistence changes.** The flag stays exactly where `main` sets
it, and the snapshot runs after the flag and after the checkpoint. A snapshot refusal
is therefore tagged, as any error after `enforce` is on main today. `land` then re-reads
the forge and confirms the train was not landed, re-arms the released holds, and returns
"resume from journal" with the journal's `GitHub merge attempt` entry intact. The next pass re-gates and refuses with the typed member-gate reason. Nothing is
written after the call, and nothing is dropped. A journal save failure stays tagged as
on main (R2-2). The cost is one extra forge re-read per refused attempt. Q4 offers the
alternative.

## 4. The floor lapse under a non-advisor policy

**Today.** `train_recheck` calls `landing_merge::recheck`, which applies
`floor_lapse_refusal` for every policy (landing_merge.rs:780 and 789). It runs inside
`authority()`, which is before the checkpoint. The kept branch put the post-checkpoint
floor check inside `if advisor_merges()`. A deputy marker that expired during the
checkpoint under a `ci-gated` or `review-gated` policy therefore merged (R2-3).

**In the snapshot.** Field 5 is read for every kind and every policy, and `compare`
applies `floor_lapse_refusal(landing.floor, floor_now)` unconditionally. Only the seat
rule (`advisor_merge_refusal`) stays conditioned on `advisor_merges()`, as it is in
`caller_may_merge`.

## 5. Test matrix

**Merges** means the merge must happen: one forge merge call, and the train lands.
**Refused** means the merge must be refused with the named refusal and zero forge merge
calls. Every row is a must-pass test. The "hook point" is the test-only
`CHECKPOINT_HOOK`, reused from the kept branch, at the named snapshot step.

All fixtures activate the production journal (`journal::activate`), so the checkpoint
is persisted.

| ID | Origin | Kind | Injected change (hook point) | Expected |
|---|---|---|---|---|
| T1 | R2-1 | manual-legacy | the project has only `requirements.yaml`, no distributed store | **Merges** |
| T2 | R2-2 | auto | `gh` fails with HTTP 502 after the checkpoint | Tagged `ForgeMergeCallFailed`. The journal file still records `GitHub merge attempt`. `land` returns "resume from journal" |
| T3 | R2-2 | auto | a hold is placed after the checkpoint and the snapshot refuses | **Refused**, the error tagged, the journal entry intact, the released holds re-armed |
| T4 | R2-3 | manual-legacy, `ci-gated` | the floor holds at entry and lapses at the checkpoint | **Refused** with the floor-lapse refusal |
| T5 | R2-3 | auto, `review-gated` | the same | **Refused** with the floor-lapse refusal |
| T6 | R2-4 | auto | the mode changes from Drive to Guided during the label fetch (A) | **Refused** with the mode-changed refusal |
| T7 | R2-4 | auto | a hold label is added to a car after the checkpoint, before A | **Refused** with `MergeHoldRefusal` for that car |
| T8 | r1 #1 | auto | a canonical hold is placed on the train PR during the store load (B2) | **Refused** with `MergeHoldRefusal` |
| T9 | r1 #2 / 02:05 | auto, `advisor-merges` | the seat grant expires during the store load | **Refused** with `ShipRefusal::Review` |
| T10 | r1 #3 / 02:05 | manual-legacy and auto | a neutral category tag is added after refresh | **Merges** |
| T11 | r1 #4 | auto | the canonical store is unreadable and a matching legacy copy exists | **Refused**: the store is unavailable |
| T12 | F6 | auto | the canonical dir is gone and a second distributed source has matching rows | **Refused**: the store identity changed |
| T13 | r1 #5 / 02:05 | auto | an explicit Drain on a protected-path bug car is cleared during A | **Refused**: the drain default is withdrawn |
| T14 | r1 #6 / 02:05 | auto | a canonical hold on a SOURCE car only, after the persisted checkpoint | **Refused** for that car |
| T15 | 02:05 | manual-supervised | the same source-car hold | **Refused** |
| T16 | 22:58 (c) | auto | the mandate is stopped during the checkpoint | **Refused** with the mandate refusal |
| T17 | baseline | auto, knob OFF | an eligible supervised Drive car | **Refused** with today's knob-off reason (no snapshot reached) |
| T18 | baseline | manual-legacy | nothing changes | **Merges**, byte-identical to main's journal and forge call log |

Row 7 of #6018 r1 (docs wording) is documentation, checked by inspection in slice S3c.

**Mutation proof (reported in the PR body).** Each mutation must fail its own rows:
remove phase A (T7); load the store before A (T6, T13); gate the floor on
`advisor_merges` (T4, T5); drop the source-car iteration (T14, T15); read the store for
manual-legacy (T1); move `reached_forge` (T2, T3).

## 6. Code slices

Each slice is at most about 300 lines (tests may run over, as accepted on 02:05).

| Slice | Content | Reused from the kept branch (f2e33a9b) |
|---|---|---|
| S3a | The proof records `kind`, the store source identity, per-car `policy` (`merge_policy`), `changed_paths` and the tty flag. Adds `TrainSnapshot` and the pure `compare`, with unit tests of `compare` per kind. Not wired | `merge_policy`, `ship_gate_spec_records_in` (the pr_service.rs split), the `released` vec |
| S3b | `snapshot()`, wired after the checkpoint in forge.rs. The flag stays where it is. Adds T1-T18 | `CHECKPOINT_HOOK` and `run_checkpoint_hook`, the fixtures in `story_3181_auto_train_knob_tests.rs` (rewritten onto the hook points), the `store-writers.toml` row |
| S3c | Docs: the knob gates the supervised mandate lane only, and Drain cars take the normal lane (`docs/configuration-guide.md:69`). Regenerate the showcase | the kept branch's guide wording, corrected per finding 9c331719 |

**Not reused** from the kept branch: its `before_merge_call` ordering, the `distributed`
filter for every train, moving `reached_forge`, and the floor check gated on the advisor
policy. The knob flip remains its own one-line PR after S3c.

## 7. Open questions for the advisor

1. **The mandate re-read for manual-supervised trains.** On `main`, the explicit mandate
   check at the end of `enforce` covers only auto trains. `enforce`'s refresh (`collect`,
   pr_train_verified.rs:463-470) already re-checks liveness for any car that has a live
   cover, manual cars included. Should the snapshot also refuse a manual-supervised
   train whose mandate lapsed at the checkpoint? Recommendation: yes. It is the same
   reader at a later point, and it refuses only trains that have a cover.
2. **The store source for manual-supervised trains.** Should the snapshot bind to the
   source identity the proof recorded, even when that source is legacy, or require the
   distributed store as auto does? Recommendation: bind to the recorded identity. A
   different or missing source refuses, which covers F6 without refusing legacy setups.
3. **The label-only hold residual.** Is a hold placed only as a forge label during
   phase B (milliseconds, file reads only) an accepted residual, like the spawn race?
   The alternative is a second label fetch after B, which reopens R2-4 for that fetch.
4. **Merge-attempt tagging.** §3 keeps main's tagging, so a snapshot refusal becomes
   "resume from journal" and the typed reason surfaces on the next pass. The
   alternative is a typed `Withheld` error plus a durable
   `journal::before("GitHub merge attempt withheld")` checkpoint, left untagged so the
   reason surfaces at once. That alternative changes persistence code. Recommendation:
   keep main's tagging.
5. **My reading of R2-2.** The closing note does not spell out R2-2. Please confirm that
   it means the moved `reached_forge` flag, which un-tagged errors after the checkpoint.
   If it names a different store, T2 and T3 change.
