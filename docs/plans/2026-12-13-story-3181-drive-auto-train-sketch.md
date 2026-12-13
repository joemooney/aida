# STORY-3181 S0: the automatic train lands DRIVE PRs under a ship-held mandate (sketch)

Read at main `c26618af773`. This is a sketch only. No code changes, and no
code is written before the advisor signs off.

Scope (advisor ruling 2026-12-13 12:24, fixed): with
`[landing] auto_train_supervised_under_mandate = true` and an active mandate
that covers the PR (ship-held), the automatic train may land a PR only when
ALL its specs are `drive`. Guided, operator, decide, unset (supervised), and
any PR that touches a protected gate path stay refused. Knob off behaves
exactly as today. Admission uses the mandate's existing evidence rules, with
no new exclusion and nothing widened.

## 1. Where the predicate goes

### Today's refusal path

1. The service calls `advisor_train_handler` (`pr_train.rs:6680`). It sets the
   `ADVISOR_LOOP` flag for this thread (`pr_train.rs:6687`) and runs
   `pr_train_handler` with `all_ready`.
2. For each candidate, `admit_member` (`pr_train.rs:6386`) runs the member
   gate `typed_gate_member_with` (`pr_train.rs:2599`). The read-only pre-scan
   runs the same gate through `AutomaticPrescan::admits` (`pr_train.rs:6853`).
3. Under `ADVISOR_LOOP`, the gate first calls
   `review_watch::advisor_train_eligible` (`pr_train.rs:2626`, which calls
   `advisor_loop_train::eligible`, `review_watch.rs:6038`).
4. At the spec-policy step, `member_spec_policy_refusal_at`
   (`pr_train.rs:2505`) finds the supervised specs (`supervised_specs_in`,
   `pr_service.rs:282`). `drive` is supervised: only `drain` lets a merge
   through unattended (`merge_requires_supervision`, `gate/ship.rs:530`).
   So it asks for the mandate cover (`pr_train.rs:2739`).
5. `LiveChecks::mandate_cover` (`pr_train.rs:3143`), under `ADVISOR_LOOP`,
   calls `auto_train_supervised_refusal` (`pr_train.rs:3155`, then
   `pr_train.rs:2813`). That calls `LandingPolicy::auto_train_supervised_refusal`
   (`landing_policy.rs:463`), which refuses with either knob value. With the
   knob on, the text is "this build of the automatic train does not land
   supervised PRs yet" (`landing_policy.rs:466`).

### The one place

The predicate replaces that refusal inside the `ADVISOR_LOOP` block of
`LiveChecks::mandate_cover`, `pr_train.rs:3154-3159`. Why there:

- Every automatic judgment of a supervised member goes through it: the
  pre-scan (`read_only`), admission, the re-check after a hold release
  (`released_member`), and the final proof and pre-merge refresh in
  `pr_train_verified::collect`, which builds a fresh `LiveChecks` and re-runs
  the whole gate (`pr_train_verified.rs:411-424`).
- It runs only under `ADVISOR_LOOP`, so a manual train and `aida pr ship`
  never reach it.
- It already sits before any mandate read, so the S1 rule "knob off refuses
  before the mandate is read" stays true.
- It is outside `aida-cli-lib/src/gate/`, so the decision needs no protected
  file change (see section 6).

The code shape: a pure function `drive_lane_refusal` next to
`pr_train.rs:2813` takes the policy, the per-spec lookups and the cover's
protected-path match. It returns `Ok`, a settled refusal, or `Unavailable`.
`LandingPolicy::auto_train_supervised_refusal` keeps only the knob-off text.
`mandate_cover` calls `drive_lane_refusal` once before the mandate read
(knob and modes). After the mandate's own cover returns `Ok`, it calls it
once more for the path half (section 3). Both calls are in this one function.

## 2. Resolving each spec's mode

- The IDs are the `ids` that `mandate_cover` already receives. They are the
  spec-policy IDs (`pr_train.rs:2721-2725`): `member_spec_ids` reads the
  branch and the title trailer, the composed subject, and every body line's
  trailing and `Refs` groups (`pr_train.rs:2417`). The body is the member's
  composed squash body, so commit trailers and a promotion's constituent
  lines are included. `covered_ids` then maps agreed IDs to their source IDs
  (`pr_train.rs:2899`).
- The store view is the one the supervised gate reads:
  `load_store_for_lookup(project_root)`, the same as
  `ship_gate_spec_records_for_ids` (`pr_service.rs:197`). The mode is
  `gate::ship::gating_execution_mode` (`gate/ship.rs:489`), the rule every
  merge gate uses. It follows a bundled spec's superseded-by carrier.
- A spec counts as drive only if that mode is exactly `Some(Drive)`. An unset
  mode never counts. The project's unset default resolves only to drain
  (`gate/unset_mode.rs:294`), and a drain spec never reaches this code.
- Fail closed. `ship_gate_spec_records_for_ids` silently skips an ID it
  cannot find (`pr_service.rs:217-232`). The predicate does not reuse that
  list. It walks `ids` itself:
  - store not loadable → `Unavailable` ("the spec store could not be read to
    check each spec's mode; failing closed"). The automatic pass stops and
    keeps its members, as for any other unreadable evidence
    (`pr_train.rs:6399-6403`). It never lands.
  - an ID not in a loaded store → settled refusal: "… (<ID> is not in the
    spec store) …".
  - an empty `ids` list → settled refusal. This cannot happen today, because
    the cover is asked for only when some spec is supervised. It is checked
    anyway.

## 3. Mandate coverage and evidence: reused, not changed

After the drive check passes, `mandate_cover` continues exactly as today:

- Pre-scan: `gate::mandate_ship::preview_ship_cover` (`gate/mandate_ship.rs:572`).
- Admission: `mandate_ship_cover_for_ship` (`gate/mandate_ship.rs:411`), bound to
  `gate::mandate::ship_decision` (`gate/mandate.rs:1798`). That runs
  `gate_checks` (`:1500`), `hold_cover` (`:1942`, including
  `include_supervised` at `:1988` and the releasable hold kinds), the
  always-human classes (`always_human_class`, `:1737`), the approval
  authority and head checks, and the two-person rule
  (`approver_is_not_shipper`, `:1845`).
- After a hold release: `recheck_train_release` (`gate/mandate_ship.rs:438`).
- Before the merge: `mandate_cover_still_active` (`gate/mandate_ship.rs:1158`)
  in `release_hold` (`pr_train.rs:5191`) and in `collect`
  (`pr_train_verified.rs:397`, `:436`, `:471`).

Nothing is added to or removed from these functions. The drive predicate is
not a mandate exclusion. It is the condition under which the knob stops
refusing. When it fails, the member gets the same kind of settled refusal it
gets today.

Protected paths: every cover is built in one place,
`MandateCover::from_checked_paths` (`gate/mandate_ship.rs:37`, called at
`:921`). It stores `gate_match` from `touches_gates` over the mandate's own
protected set. Without `include_gate_paths`, `gate_checks` already refuses a
gate-touching PR. With it, the cover is `Ok` and carries a `gate_match`, and
`drive_lane_refusal` refuses on that. No new path read and no new path list.

## 4. Holds, the journal, gate paths, and a mode change mid-train

- **Merge holds (the second blocker).** A drive PR opened by the drain is
  given a typed `Supervision` hold when its PR is opened
  (`phase_driver.rs:637-648`). Before the member gate runs, `eligible`
  refuses any hold ("merge hold present", `advisor_loop_train.rs:28-35`).
  Its readiness call refuses one again ("held: …",
  `review_watch_ready.rs:145-146`). So slice 1 alone lands only unheld drive
  PRs. Those reach the cover as `HoldFacts::SupervisedByMode`, which needs
  `include_supervised`. Slice 2 lets exactly one hold kind through `eligible`:
  a typed, non-legacy `Supervision` marker, only when the knob is on and a
  mandate is active. It does not decide anything. The member gate decides: the
  drive predicate, then `hold_cover`'s releasable-kind rules. Decision,
  Rework, legacy and missing-marker holds keep today's "merge hold present".
  The hold is released only at landing, under the merge lease, by the
  existing `release_hold` path (`pr_train.rs:5175-5220`).
- **Train journal.** The predicate writes nothing. A refusal at admission
  becomes an ejection, and the train posts "Not landed by the merge train:
  <reason>." (`pr_train.rs:5983`). A refusal at the final refresh is an
  error from `collect`. The land path then re-arms every released hold
  (`rearm_released`, `pr_train.rs:5807` ff.) and retires the train. The
  journal steps are unchanged.
- **Mode change mid-train.** The mode is read again on every gate run. That
  includes the re-gate under the lease and both `collect` passes (proof and
  pre-merge refresh). So a spec moved from drive to guided after admission
  ejects its member before the merge. Residual risk: the same window as the
  deferred finding cc8ca5af. A change made after the last read inside
  `collect`, but before the forge merge call, is not seen. This sketch does
  not widen that window.
- **Gate path added mid-train.** A new push moves the head. The existing head
  checks eject the member (`pr_train_verified.rs:443-445`).

## 5. Must-fail tests

Unit tests of the pure `drive_lane_refusal` go in a new
`tests/story_3181_drive_lane_tests.rs`. The wiring tests extend
`tests/story_3181_auto_train_knob_tests.rs`, which already builds a
`LiveChecks` over a committed-config clone. They add a spec store fixture
like the one `tests/bug2406_train_tests.rs` uses, and an active mandate from
the `gate/tests/story_1698_mandate_tests.rs` helpers.

| # | Setup | Asserts | Red if removed |
|---|---|---|---|
| T1 knob off | default config, one drive spec, active mandate | `Refused` containing "`[landing] auto_train_supervised_under_mandate` is off"; the mandate is not read (pre-scan and pass) | the knob check is dropped → no refusal, or the mandate text appears |
| T2 no mandate | knob on, all drive, no mandate | today's text: "<ID> is marked drive: its merge needs a human at a terminal or an active mandate" (`Err(None)` path) | a predicate that returns early with `Ok` → the member is admitted |
| T3 one guided | knob on, mandate live, specs drive+guided | `Refused` containing "<GUIDED-ID> is guided" | the per-spec loop checks only the first spec or `any` → admitted |
| T4 unset | knob on, mandate live, one spec with no mode (and none on its carrier) | `Refused` containing "<ID> is unset (supervised)" | `None` is treated as drive → admitted |
| T5 gate path | knob on, mandate with `include_gate_paths`, all drive, a change under `aida-cli-lib/src/gate/` | `Refused` containing "changes the protected path aida-cli-lib/src/gate/" | the `gate_match` check is dropped → admitted |
| T6 unreadable / missing | (a) store missing; (b) one ID absent from a loaded store | (a) `Unavailable` "could not be read"; (b) `Refused` "is not in the spec store" | the records list is reused → the ID is skipped and the PR is admitted |
| T7 success | knob on, mandate live with `include_supervised`, all drive, independent approval at the exact head | `mandate_cover` returns `Ok(cover)` with the mandate id; the pre-scan `admits` returns `Ok` | — (pins parity with T1-T6) |
| T8 mode flips (slice 1) | T7, then the spec is set to guided before a second gate run | the second run returns T3's refusal | the mode is cached across gate runs |
| T9 held drive (slice 2) | T7 with a typed `Supervision` marker | `eligible` returns `Ok`; with the knob off it returns "merge hold present" | the knob/mandate condition is dropped → held PRs pass with the knob off |
| T10 other holds (slice 2) | knob on, mandate live, `Decision` or legacy marker | "merge hold present" | the kind filter is dropped |

Each "red if removed" was chosen so that deleting the check flips the
assertion. Slice 1's PR will run each mutation by hand once and report the
exit codes.

S1's `story3181_knob_on_is_not_yet_a_landing_path` asserts the old "is on,
but" text. Slice 1 replaces it with T3/T7. That test is not weakened: its
claim (knob on alone lands nothing) is kept by T2 and T3-T6.

Refusal wording (proposed; see question Q1): "the automatic train lands
only drive specs under a mandate (<cause>); a human ships it". The cause is
one of: "<ID> is <mode label>", "<ID> is not in the spec store", or
"it changes the protected path <path>".

## 6. Slices

- **Slice 1 (about 220 lines, about 90 of them production):**
  `landing_policy.rs` (the knob-off text only),
  `pr_train.rs` (`drive_lane_refusal` and the two calls in `mandate_cover`),
  `tests/story_3181_drive_lane_tests.rs` (T3-T6 pure), and
  `tests/story_3181_auto_train_knob_tests.rs` (T1, T2, T7, T8 wiring). This
  slice lands only unheld drive PRs.
- **Slice 2 (about 150 lines):** `advisor_loop_train.rs` `eligible` and the
  readiness hold read it passes in. It reads the hold record with
  `gate::merge_hold_core::read_hold_record`, a read-only call. Tests T9 and
  T10 go in `advisor_loop_train.rs`'s test module.

Files under `aida-cli-lib/src/gate/`: none change. Both slices only call
existing gate functions. Protected floor (`gate/mandate_gates.rs:672`):
neither slice touches a listed path. Flipping the knob on main edits
`.aida/config.toml`, which is protected, so Joe merges that in its own PR.

New env or config reads: none. The knob is already read by
`landing_policy::load`, which is the trusted reader registered in
`scripts/config-trust.toml:382`. The store read is the existing
`load_store_for_lookup`. No `story_2326` disposition changes.

## 7. Rejected alternatives

- **The predicate in `member_spec_policy_refusal_at` (`pr_train.rs:2505`),
  over the records it already holds.** That function serves manual trains
  too, and it would need the knob and `ADVISOR_LOOP` passed in. Its
  records also skip missing IDs.
- **A new `MandateRefusal` variant or a change to `ship_decision` in
  `gate/mandate.rs`.** That adds an exclusion to the mandate's evidence (the
  #4803 r3 finding). It is also a protected file.
- **Checking gate paths with a new diff read.** The cover's `gate_match`
  already holds the answer from the exact protected set.
- **Reusing PR #4803's carry-over and every-check changes.** They are out of
  this ruling's scope.

## Open questions for the advisor

- **Q1.** The ruling says guided, unset and gate-touching PRs stay refused
  "with today's knob-off reason". Read literally, that text says the knob "is
  off" while it is on. I propose the wording at the end of section 5. Say if
  you want byte-identical text instead.
- **Q2.** Does "gate/" mean only `aida-cli-lib/src/gate/`, or the whole
  protected floor (`gate/mandate_gates.rs:672`, which also covers
  `.aida/config.toml` and `admission_owner.rs`)? The sketch uses the whole
  floor because it is the existing definition. It never refuses less than
  `gate/`.
- **Q3.** A drive spec reached only through a trace comment, and not named
  by the PR, is not checked for drive. The mandate still applies its
  always-human rule to it. Is that intended, or must trace-reached specs be
  drive too?
- **Q4.** Do you want slice 2 (held drive PRs)? Without it, the drain's
  drive PRs, which are held when opened, still go to the deputy.
- **Q5.** The pre-scan's refusal cache re-judges after 10 minutes
  (`advisor_loop_train.rs:200`). After a knob flip or a mandate start, a
  drive PR can wait up to one window. Is that acceptable, or should slice 1
  key the cache on the knob and the mandate id?
