# AIDA monitor contract

Contract name: `aida-monitor`  
Current version: `1.15.0`

This is a versioned, **read-only** interface for external dashboards. It grants
no write or dispatch capability. Consumers must never parse human output and
must depend only on fields listed by `aida contract --json`. A field that is
visible in JSON but absent from that manifest is not promised. If a consumer
needs another field, file an AIDA spec; do not read `.aida-store` directly.

The contract covers eleven polling surfaces and the single follow feed shown by
`aida contract --json`. Additive fields or event kinds require a minor version
bump. Removing or renaming a covered field, or changing its type, requires a major version bump
and a migration note in this document. Patch releases may clarify docs or fix
behavior without changing the shape.

`aida watch --all --json` follows the local `.aida/events.jsonl` file and writes
one JSON object per newly appended event. It performs no network access. It
starts at end-of-file by default; add `--backlog` to replay existing events
before following, or `--once` to render the existing backlog and exit.

## Consumer example

This one-page shell consumer uses only contracted fields to display drain,
queue, and gate state. Each command remains independently pollable; the follow
feed can trigger a refresh without repeatedly polling while nothing changes.

```sh
drain=$(aida drain status --json)
queue=$(aida queue progress --json)
findings=$(aida findings list --json)

jq -n --argjson d "$drain" --argjson q "$queue" --argjson f "$findings" '
  {drain_running: $d.drain.running,
   in_flight: ($d.in_flight | length),
   queue: {queued: $q.queued, active: $q.in_progress, done: $q.done},
   gates_waiting: ($f.findings | length)}'

aida watch --all --json | jq -c '{at: .ts, event: .kind.event, spec: .spec}'
```

`QueueDrained` is the terminal boundary for a drain, not proof that every
optional diagnostic was measured. In particular, `excluded_from_batch: 0`
means the exclusion count was measured and was genuinely zero; an absent
`excluded_from_batch` means it was not measured (including legacy events and
chained-batch drains). Consumers must preserve that distinction instead of
coercing an absent field to zero. // trace:BUG-1425 | ai:codex

`.aida/events.jsonl` records what a drain does plus, since `1.1.0`, what
`aida pr ship` does, and since `1.2.0`, a recorded review verdict
(`aida review record`) and a disposition or `execution_mode` change
(`aida edit --status`/`--mode`, including groom/approve/reject, which shell
out to `aida edit`). **Events written before `1.2.0` still miss the review
and disposition/mode paths** — a review verdict recorded, or a spec approved,
rejected, deferred, or re-classified by execution_mode outside a drain phase,
emitted nothing before this version. Any seat count or activity count a
consumer computes from an event log that spans back before `1.2.0` is
therefore a **lower bound**, not a complete account. `seat` (present on
`MergeHoldChanged`, `ReviewVerdictRecorded`, `DispositionChanged`,
`ExecutionModeChanged`, and, when known, on `PrMerged`) is `null`/absent on
every event recorded before this field existed, and on drain-phase events,
whose actor is instead identified by `run_uuid`. // trace:BUG-1423 | ai:claude // trace:TASK-1450 | ai:claude

## Updating event fixtures

Run `python3 docs/internal/monitor-contract-fixtures/generate.py` after changing
`EventKind::known_names()`. The generator refreshes only the event-kind registry;
the covered field subset remains explicitly reviewed. Additive event kinds
require a minor bump to `monitor_contract::VERSION` and a migration note here.
Then run `python3 docs/internal/monitor-contract-fixtures/verify.py origin/main`
with `AIDA_BIN` pointing to a binary built from the updated tree.
<!-- trace:TASK-3119 | ai:codex -->

## Migration notes

- `1.15.0` adds the `ReviewFilterRefused` event kind (`pr`, `head`,
  `vendor`): `aida review watch` holds a head because the content filter of
  `vendor` refused its review. It is emitted once per head and is actionable.
  An `aida watch` older than `1.15.0` reads it as `Unknown`, which is
  actionable. Additive only.
  <!-- trace:BUG-3078 | ai:claude -->
- `1.14.0` adds the optional `consent_source` field to `UncontainedLaunch`
  (`path` and `commit`). It names the committed default-branch config whose
  standing choice allowed the launch; it is `null` or absent when the operator
  allowed the launch at the terminal, and on every row written before this
  version. `aida watch` shows it as `(allowed by <path> at <commit>)`. Additive
  only. <!-- trace:STORY-HOME-1053 | ai:claude -->
- `1.13.0` adds the silent `UncontainedLaunch` event with the operator’s shell-supplied name,
  containment debt, vendor and launch directory after binary resolution. A subsequent startup failure
  adds a row with the same `run_uuid` and a failure detail.
- `1.12.0` adds the actionable `CompletionWithheld` event kind. It records a
  completion withheld because required acceptance criteria remain unchecked
  (`unchecked`). Older versions of `aida watch` read it as actionable `Unknown`.
  <!-- trace:TASK-HOME-2092 | ai:codex -->

- `1.11.0` — the new `LandModeChanged` event kind records that `aida land
  mode set` or `reconcile` changed the forge's required checks or the
  `[landing] mode` config, or rolled a change back (`action`, `from`, `to`,
  `outcome`, `forge_before`, `forge_after`, `grant_id`, `mandate`). It is
  actionable. An `aida watch` older than `1.11.0` reads it as `Unknown`,
  which is actionable. Additive only.
  // trace:STORY-2897 | ai:claude

- `1.10.0` — the new `RelayParentGrantRenewal` event kind mirrors the audit
  receipt for a mandate-backed relay parent-grant replacement (`receipt`). It
  is actionable. An `aida watch` older than `1.10.0` reads it as `Unknown`,
  which is actionable. Additive only.
  // trace:TASK-3119 | ai:codex

- `1.9.0` — the new `ReviewWatchReady` event kind records that `aida review
  watch` found a PR ready to ship (`pr`, `head`, and `after_update_branch`,
  true when the branch must be updated from its base first). It is emitted
  once per head and readiness, and it is actionable. The watcher only
  reports; it never merges. An `aida watch` older than `1.9.0` reads it as
  `Unknown`, which is actionable. Additive only.
  // trace:TASK-1945 | ai:claude
- `1.7.0` — two new event kinds come from the drive mandate.
  `MandateDriveAction` records one action taken under a mandate (`mandate_id`,
  `actor` = `tick` or `session`, `lane`, `subject`, `action`, `outcome` =
  done | routed | gated | refused | skipped, optional `why`). It is not
  actionable. `MandateDriveDue` records a lane's next action that the drive
  tick routed to the advisor seat (`mandate_id`, `key`, `lane`, `action`,
  `subject`, `command`, optional `detail`). It is emitted once per lane,
  action and head, and it is actionable. An `aida watch` older than `1.7.0`
  reads both kinds as `Unknown`, which is actionable. Additive only.
  // trace:STORY-1700 | ai:claude
- `1.6.0` — the new `PlanRecorded` event kind records a plan pinned for a
  spec (`aida plan promote`, `aida import-plan`) or verified (`aida plan
  verify` PASS), with one field, `verified`. It is not actionable (absorbed
  by `aida watch`). An `aida watch` older than `1.6.0` reads it as `Unknown`,
  which is actionable. The interactive surfaces also now emit EXISTING kinds
  outside a drain, always with an empty `run_uuid`: the `aida queue work`
  claim emits `PhaseEntered`, PR creation (`aida pr ship` / the recover
  adoption) emits `PhaseDonePr`, and the ship's CI wait emits `CiTerminal`.
  Counts per kind therefore rise at `1.6.0` without any drain behavior
  change; a consumer separating drain activity from interactive activity
  should split on `run_uuid` being empty. Additive only.
  // trace:STORY-1480 | ai:claude
- `1.5.0` — the new `SpecRequeued` event kind records a spec leaving
  NeedsAttention and going back into flight (`via`, optional `actor`, `from`,
  `to`, plus `cleared_tags`/`kept_tags` when present). Dropping a parked
  spec (to Rejected, Superseded or Draft) is not a requeue and does not emit
  it. Every requeue door emits it: `aida queue rework`, `aida edit --status`, the `queue_rework` MCP
  tool, and the re-drive supervisor. It is separate from `SpecReDriven`, which
  stays the supervisor's attempt record, so a human requeue neither advances
  nor resets the supervisor's attempt count. `SpecRequeued` is not actionable
  (absorbed by `aida watch`). An `aida watch` older than `1.5.0` reads it as
  `Unknown`, which is actionable. Additive only. // trace:STORY-1429 | ai:claude
- `1.4.0`: the new `ShiftTick` event kind records one night-shift tick that
  did something: a wave launched, a breaker tripped, a guard changed, or a
  spec was escalated. It is actionable only when a breaker tripped or a spec
  was escalated for a human; a routine tick is absorbed by `aida watch`. An
  `aida watch` older than `1.4.0` reads `ShiftTick` as `Unknown`, which is
  actionable and wakes the supervisor, so upgrade those binaries. Additive
  only. (STORY-1218) // trace:STORY-1218 | ai:claude
- `1.3.0` — the new `GateHeld` event kind records a gate that REFUSED or
  HELD (`gate`, optional `pr`, `reason`, optional `actor`, plus `seat`):
  the merge-hold clear floor, the `aida pr ship` hold-release refusals, a
  stale approval, a review in progress, a refused fresh pickup (BlockedBy
  named distinctly), a closure hold, and an ambiguous-id refusal. A human
  `aida merge-hold clear` now also emits `MergeHoldChanged { placed: false }`,
  so floor refusals can be counted against releases
  (`aida history --kind gate-held`). `GateHeld` is not actionable (absorbed by
  `aida watch`). Before `1.3.0` no refusal was recorded: any refusal count
  over an older log is zero by omission, not by measurement. An `aida watch`
  older than `1.3.0` reads `GateHeld` as `Unknown`, which is actionable and
  wakes the supervisor, so upgrade those binaries. Additive only.
  (STORY-1436) // trace:STORY-1436 | ai:claude
- `1.2.0` — `aida review record` now emits `ReviewVerdictRecorded` (spec, PR,
  verdict, reviewed sha); `aida edit --status`/`--mode` now emit
  `DispositionChanged`/`ExecutionModeChanged` with before/after values
  (covers groom/approve/reject, which shell out to `aida edit`). All three
  are seat-tagged. Additive only — no covered field changed shape. (TASK-1450)
- `1.1.0` — `aida pr ship` now emits `PrMerged` (parity with the drain merge
  phase) and the new `MergeHoldChanged` event kind for a coordination-seat
  hold placed/lifted; `Event` gained an additive `seat` field. Additive only —
  no covered field changed shape. (BUG-1423)
- `1.0.0` — initial contract: eleven polling surfaces and the events follow
  feed. The promised subset is recorded in `monitor-contract-fixtures/`.
