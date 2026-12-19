# STORY-3181 S3. Binding and using the train's policy proof
<!-- trace:STORY-3181 | ai:codex -->

Read at origin/main `9fb2203b3b4ca8a6c6bd45d5396dfbf32a1f3270`. PR 6297 is still open.

This replaces the earlier [S3 sketch](2026-12-14-story-3181-s3-post-checkpoint-snapshot-sketch.md) §§1–2 (snapshot, binding and train scope), §5 (fixtures), §6 (slices), and §7 Q2
(store identity). It also specifies how §3 meets the binding Q5 journal correction.
Carry forward §3's error tagging, §4's floor check, and the signed answers to Q1,
Q3 and Q4. S3 needs advisor signoff. Keep `[landing] auto_train_supervised_under_mandate` off through S3.
Only Drive uses the supervised automatic lane. Guided and protected paths stay with a human.

## Decision (advisor, 2026-12-18)

The advisor signed design A in the 05:30 MST ruling, superseding the recommendation for design B below. Fresh eligibility is sufficient, including a switch to another eligible store or mode.

- A1. Run `check_at_transport` after the merge checkpoint before each merge attempt, including outer retries. Store nothing. Exercise the production path in tests.
- A2. Automatic trains reread pinned labels without checkpointing, then evaluate mode and draft-only policy against the verified base and car head, then check floor, seat and grant as required, live covers, and canonical holds last.
- A3. Manual trains retain the S3-1 covered-car check and existing policy and store behavior.
- A4. Give label reads 5 seconds per try and one retry. Try local reads once without worker threads. Name the car and failed read on refusal. A slow local disk is an accepted residual.
- A5. Accept label-only holds placed after their label read and the window from the last local read to the forge merge. `aida merge-hold` writes the canonical marker read last.
- A6. Keep the existing routing behavior for cars from multiple stores.
- A7. Complete BUG-2833 under its separate sketch before enabling the setting.

Land S3-1, S3-2a (labels and authority), S3-2b (spec policy), S3-3, and BUG-2833 in that order, then enable the setting in its own PR.
The signed decision supersedes the stored row, source binding, source-switch tests, routing refusals, and read budgets proposed in sections 2 to 5.

## 1. What is really still open

`collect` re-runs the member gate before each transport attempt. Its spec read precedes source metadata and later forge work
(`gate_member_with`, `aida-cli-lib/src/pr_train.rs:2589`, called at `aida-cli-lib/src/pr_train_verified.rs:440`, before `aida-cli-lib/src/pr_train_verified.rs:481`).
The train label read is earlier (`aida-cli-lib/src/pr_train_verified.rs:376`).

| Order from the end of `enforce` to transport | Network wait? |
|---|---|
| Scan hold history, then read the train and each source hold in order. `aida-cli-lib/src/pr_train_verified.rs:160`, `aida-cli-lib/src/pr_train_verified.rs:162`. | No. Local history and hold state. |
| `authority` calls `train_recheck`. `aida-cli-lib/src/pr_train_verified.rs:195`, `aida-cli-lib/src/gate/landing_merge.rs:615`. It fetches base/head refs, resolves the default branch (forge fallback), and fetches it if distinct. `aida-cli-lib/src/gate/landing_merge.rs:795`, `aida-cli-lib/src/gate/landing_merge.rs:798`, `aida-cli-lib/src/forge.rs:7585`. | Yes. |
| Load and compare trusted policy, optionally check review-gated base freshness (another fetch), then check train floor and caller authority. `aida-cli-lib/src/gate/landing_merge.rs:811`, `aida-cli-lib/src/gate/landing_merge.rs:841`, `aida-cli-lib/src/gate/landing_merge.rs:468`, `aida-cli-lib/src/gate/landing_merge.rs:843`. | Yes. The conditional fetch and advisor authorship lookup. |
| Reload policy, compare the fetched base tip, then check cars in order. `aida-cli-lib/src/gate/landing_merge.rs:635`, `aida-cli-lib/src/gate/landing_merge.rs:644`, `aida-cli-lib/src/gate/landing_merge.rs:666`. | Yes for advisor authorship when required. `caller_may_merge` can read PR metadata and commits before its last seat and floor reads (`aida-cli-lib/src/gate/landing_merge.rs:571`, `aida-cli-lib/src/pr_service.rs:447`). |
| Re-read automatic cars' live covers in order, then set `reached_forge` and return. `aida-cli-lib/src/pr_train_verified.rs:179`, `aida-cli-lib/src/gate/mandate_ship.rs:1158`, `aida-cli-lib/src/pr_train_verified.rs:188`. | No. Mandate state is local. |
| Return to the attempt closure. The optional guard branch is empty for trains. `aida-cli-lib/src/forge.rs:2494`, `aida-cli-lib/src/forge.rs:2500`, `aida-cli-lib/src/forge.rs:4075`. | No. |
| Checkpoint `GitHub merge attempt`. `aida-cli-lib/src/forge.rs:2503` calls `aida-cli-lib/src/pr_train.rs:192`. `journal::before` replaces `Entry.call`, saves, syncs the file, renames it and syncs the directory. `aida-cli-lib/src/pr_train_journal.rs:398`, `aida-cli-lib/src/pr_train_journal.rs:384`, `aida-cli-lib/src/pr_train_journal.rs:236`. | No network call. Disk or the save mutex can wait. |
| Build the `gh` command, start timing, set stdio, and spawn. `aida-cli-lib/src/forge.rs:2505`, `aida-cli-lib/src/forge.rs:2512`, `aida-term/src/process_retry.rs:81`. Spawn can retry five times with 50 ms sleeps (`aida-term/src/process_retry.rs:25`). The launch record follows successful spawn. | No network wait before spawn. The running child calls GitHub. Outer retries run the attempt closure again. |

- **Hold.** Yes. A train or car hold placed during the final fetch escapes the last
  local read. A label-only hold also escapes after its earlier label read. The
  stacked train can land the held changes if the forge accepts the merge.
- **Mode.** Yes. A car can go from Drain to Guided during that fetch today.
  The authority recheck does not re-run the member's mode gate. With the setting
  enabled, Drive to Guided has the same race and can land a now human-only car.
- **Mandate.** Yes. For an automatic covered car, the final local read catches a
  stop during the fetch, but a stop, narrowing or expiry after that car's read,
  including during the checkpoint, escapes. With the setting enabled this can
  land a Drive car after its cover ended. Manual covered cars already have a gap
  after `collect`, which checks liveness at `aida-cli-lib/src/pr_train_verified.rs:423`
  and `aida-cli-lib/src/pr_train_verified.rs:461`. Q1 covers those cars too.

## 2. Is a stored proof needed at all?

**A.** With no stored proof, add one automatic-only read of pinned hold labels,
effective policy and mandate at the transport boundary. Read local policy against
the verified base and the car head. Apply today's eligibility rules and read the
canonical holds last. This catches the three named races up to those reads.
It misses a switch to an equally eligible store or another allowed mode.
Q1 still requires the manual covered-car mandate check.

**B.** Keep one typed row per car in the verified invocation. Return it from
the successful member gate, compare on refresh and consume it at transport.
Reuse the gate's path result and mode evaluator. This detects a source switch
even when the new store has identical rows. It detects effective drift that still passes eligibility. Both options
have a race between the final observation and the forge merge.

Recommend B for that source binding. Keep the row in memory under the merge
lease. On resume, run the gates to build a fresh proof. The audit grants no authority.

## 3. Where it is used at the merge

Add one refusing method, `VerifiedTrainMerge::check_at_transport`. Its caller is
the attempt closure of `GitHubForge::merge_checked` (`aida-cli-lib/src/forge.rs:2416`).
Run it after the existing journal checkpoint and before each spawn. Read pinned
labels first. Give this read a narrow no-checkpoint path through the pinned
reader. The normal reader checkpoints `read hold labels`
(`aida-cli-lib/src/merge_hold.rs:1494`), which would overwrite the merge intent.
Read local policy next, then local floor for every policy, seat/grant when the
advisor-merger policy calls for it, live covers and canonical holds last.
Respect each car's actual released-label state. No new network work follows the
local reads. If spawn retries, re-enter the checked attempt for trains using this check.

Exercise `merge` → `verified` → `collect` → `GitHubForge::merge_checked` with fake `gh` and an active journal
(`aida-cli-lib/src/pr_train_verified.rs:211`, `aida-cli-lib/src/pr_train_verified.rs:246`,
`aida-cli-lib/src/pr_train_verified.rs:306`). Switch the source after the checkpoint,
with matching policy in the replacement store. Expect zero merge spawns.
Deleting the transport call or replacing the recorder must turn fixtures red. Assert the source
drift reason and require the unchanged control to spawn. At that spawn, read
the saved journal from the child fixture. Add a missing-row refusal and a
controlled changed-row refusal so an unchecked recorder fails independently.

## 4. What it is compared with

Use the successful gate's resolved IDs and its evaluated
`{spec id, effective mode, draft_only}`. Share its carrier and unset-default
resolution and draft tag predicate (`aida-cli-lib/src/pr_service.rs:201`,
`aida-cli-lib/src/pr_service.rs:243`). Compare the mode value after withdrawal
where applicable. Raw mode provenance and unrelated tags are outside the comparison.
Bind the row to the store and paths checked by `LiveChecks::mandate_cover` (`aida-cli-lib/src/pr_train.rs:3186`). For automatic proof equality, use
these rows instead of the raw `policy_specs` re-read
(`aida-cli-lib/src/pr_train_verified.rs:538`). Keep existing manual audit behavior.

At the verified member gate, pass the already verified `train.base` SHA and
the car head SHA to the path reader. `collect` checks the fetched base against
that SHA at `aida-cli-lib/src/pr_train_verified.rs:335`. Pass it to the
existing merge-base diff in place of `origin/{base}`
(`aida-cli-lib/src/pr_train.rs:3170`, `aida-cli-lib/src/gate/unset_mode.rs:743`).
Supply the same SHA to the mandate path collector (`aida-cli-lib/src/gate/mandate_traces.rs:73`) and keep its unique-merge-base rule. Compare gate path results on refresh and reuse them at transport.
Pin committed defaults and protection inputs to the verified commit and
reapply current operator protection to those paths at transport.

Record the gate's terminal decision once when it makes it
(`aida-cli-lib/src/pr_train.rs:3180`). A terminal without consent uses the
off-terminal rule. Consent skips default withdrawal as it does today.
The shared evaluator uses the same pinned path input even with consent and
records the resulting mode. Automatic callers never take that consent branch.
Production manual trains keep their existing spec-policy path. Covered manual
cars get Q1 liveness with no new store or path prerequisite.

## 5. A read that fails

Return a named unavailable reason for access, timeout, malformed evidence or
an unstable read. A successful read showing drift returns a refusal naming
the car and changed field. Only a confirmed absent hold means clear.
Use checked results in the new path. The optional store and boolean mandate interfaces collapse failures (`aida-cli-lib/src/gate/dispatch_deps.rs:106`, `aida-cli-lib/src/gate/mandate.rs:652`).

Proposed budgets apply to the new reads, capped by a 30 s attempt-wide budget.
Local deadlines need a bounded worker or cancellable read. Checking time
after an unbounded I/O call is insufficient.

| Read | Limit and tries | After failure |
|---|---|---|
| Pinned labels for train and cars | 5 s each, one retry for a transient error | Withhold with PR and cause. Missing pinned forge evidence is unavailable. |
| Selected store and effective mode, including needed config/protection reads | 2 s per source/view, one retry for a transient error or torn read | Withhold with source and cause. A missing bound source or spec in a successful lookup is drift. |
| Pinned changed paths at gate evaluation | 2 s per car, one retry for a transient error | Withhold with SHA pair and cause. Path reads use a gate budget before the transport budget starts. |
| Floor, seat/grant, mandate and canonical hold evidence | 1 s per read, one try | Withhold on unreadable state. Report a known lapse, stop or hold as a refusal. |

A retry restarts the observation. Restart the local phase on a local retry.
Keep main's `reached_forge` handling. After a late refusal, land confirms the result and re-arms released holds. Keep the journal and report the cause, then re-gate on resume (`aida-cli-lib/src/pr_train.rs:6020`, `aida-cli-lib/src/pr_train.rs:6034`,
`aida-cli-lib/src/pr_train.rs:6049`).

Key rows by car PR and head. Use the actual canonical source identity for
each row, including backend kind. Reopen that source without fallback and
verify it is still selected for the car. Share a successful view only for
cars bound to the same source. Today every car uses the same project root (`aida-cli-lib/src/pr_train_verified.rs:440`,
`aida-cli-lib/src/pr_train.rs:3166`). Main has no deliberate per-car store
routing or cross-car source equality check. If selection changes between
cars, main can land when each gate passes. Keep each recorded source distinct
if routing can prove it. Refuse ambiguous automatic routing with its reason.
Legacy manual store selection and fallback stay as on main.

## 6. The carried defect of BUG-2833

Require BUG-2833 before activation. A later automatic pass can retire a green
train before it lands. Enabling unattended Drive increases exposure to lost
tested candidates and wasted CI. The 01:46 ruling parks retention for its own sketch.

## Test matrix

Merge fixtures use production. “Refuse” means zero new merge spawns.

| Train | Setup and change at step | Expected | Mutation that must turn the test red |
|---|---|---|---|
| Automatic | Drive covered. Place a source hold during the final fetch. Place a train hold during the store read in a second case. | Refuse with the held PR. | Skip the source or train terminal hold read. |
| Automatic | Drive covered. Flip to Guided or toggle draft-only during the last label fetch. | Refuse with the changed field. | Skip effective-mode or draft-only comparison. |
| Automatic | Neutral tag edit between verified gate and refresh. | Lands. | Compare raw tags. |
| Automatic | Replace one car's store after the checkpoint. Keep matching rows. | Refuse source drift. Stable two-car control spawns. | Delete transport call, source comparison or per-car binding. |
| Automatic | Fail the first store read, then succeed. Repeat with both reads failing. | Spawn once in the first case. Second case reports unavailable. | Delete retry or turn failure into a clear row. |
| Automatic | After gate capture, move the base ref. Clear explicit Drain on a safe path, then on a protected path in a separate run. | Use original SHA. Safe stays Drain. Protected becomes supervised. | Use live ref, compare raw mode provenance, or skip path withdrawal. |
| Automatic | Stop, expire or narrow the cover during the checkpoint. Include a later transport retry. | Refuse and re-arm. | Skip the late cover check or omit it on retry. |
| Automatic | Label placed before its final read. Stable control reaches fake transport with active journal. | Refuse held row. Control child reads `GitHub merge attempt`. | Skip label read, or restore its journal overwrite. |
| Automatic | Default off. Drive with active mandate. | Existing knob refusal. | Bypass the setting gate. |
| Manual covered | Cover lapses during checkpoint. Stable legacy-store control keeps cover. | Refuse lapse. Stable control lands. | Skip Q1 or require a distributed store. |
| Manual uncovered | Legacy DB/YAML, neutral tag edit or safe explicit-to-default Drain swap after refresh. Separately, named consenting TTY has supervised spec. | All land as on main. | Add strict proof read to manual path, compare raw mode, or drop consent. |
| Manual and automatic | Floor lapses after checkpoint under ci-gated policy. | Refuse on floor lapse. | Check floor only under advisor-merger policy. |

## Smallest first slice

Budget 250 changed hand-written lines including tests. Wire the late live-cover
check in the real attempt closure after the existing checkpoint, for automatic
and manual covered cars. Refuse with “cover liveness could not be established”
on an inconclusive read. Keep other gates as on main.
Test checkpoint lapse, a stable covered car and an uncovered legacy landing.
The stable child sees the merge attempt. Deleting or moving the check before
the checkpoint, or dropping the checkpoint, turns a fixture red.

## Later slices

1. Bind pinned gate policy and per-car sources to the invocation and consume
   them at transport in the same slice. Exercise recorder removal and
   transport-call removal with real gate inputs. Keep the setting off.
2. Complete the late label, canonical hold and local authority reads with
   bounded failures, per-attempt freshness and the Q5 journal fixture.
3. Update the configuration guide and generated showcase. Land the separately
   designed BUG-2833 correction before activation. Flip the setting in its own
   PR after independent review.

## Open questions for the advisor

- **Q2.** Is fresh eligibility alone sufficient? Recommend per-car proof B
  for source continuity, with the first successful verified member gate as baseline.
- **Read budgets.** Approve the bounds above. Prefer bounded retry of transient
  reads and a named refusal at exhaustion.
- **Label freshness.** A label-only hold on an early car can arrive while a
  later label read waits. Accept that additional residual explicitly or require
  a forge-side condition. Recommend accepting it with canonical holds read last.
  Q3 already accepts the later local-phase label-only window. Local reads also
  age during later reads and scheduling. They do not form an atomic snapshot.
- **Store routing.** Recommend per-car binding and refusal when automatic source
  selection cannot be proved. Keep legacy manual behavior and Q1 liveness.
