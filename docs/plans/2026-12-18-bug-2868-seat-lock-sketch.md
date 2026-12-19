# BUG-2868 — Interrupted session end and the seat lock

This design is not scheduled.
The 2026-12-18 advisor ruling on BUG-2868 cites the existing lease release command and the rarity of the case.

## What main does today

Reviewed `origin/main` at `d412cc2c13259a516b87954379d2ad34c9bdfc60`.
File and line references below use `aida-cli-lib/src/` unless stated otherwise.

| Criterion | State | PR | Code and test evidence |
| --- | --- | --- | --- |
| 1. Next launch | Open | None for automatic recovery | Pickup calls ordinary end and propagates refusal (`queue_cmd/work.rs:6717–6769`). Review startup does the same via a child (`session_start.rs:3200–3231`). `tests/story_2315_pr_lease_takeover_tests.rs:62` checks the missing-seat decision alone. |
| 1. Next `session end` | Open | None. PR 6106 covers manual dismiss. | `session_end.rs:1181–1208` refuses a missing clone before cleanup. Explicit discard can release the lease but keeps the target and pin. `worktree_dismiss.rs:84–97,387–411` provides a distinct manual path. `tests/task_2053_seat_clone_lifecycle_tests.rs:4201` exercises missing-clone dismiss with an exact lease and no pin. |
| 2. Report actual state | Partly | PR 5370 | `standalone_implementer.rs:475–477,491–520` reports timeout and observes the folder and lease. `tests/bug_2436_finished_lane_lease_tests.rs:190` checks the 300-second budget and timeout result. Pickup still says “clean and fully covered by origin” for a missing folder (`queue_cmd/work.rs:6732–6738`, `ownership/judge.rs:248`). Target and pin failures can still precede a removal success message (`seat_clone.rs:7093–7120`, `session_end.rs:1986–1997`). |
| 3. Published head | Open | PR 5647 and PR 5660 cover present clones | `session_end.rs:1229–1234,2154–2157` and `worktree_lifecycle_gc.rs:1364–1376,1398–1409` use fresh evidence for present clones. The merge-only fixture at `tests/task_2053_seat_clone_lifecycle_tests.rs:19` includes publication moving during end. A missing clone fails the earlier probe even if its recorded head is on origin (`seat_clone.rs:2327–2332`, `session_end.rs:1181–1208`). |
| 3. Salvage only | Open | None | `seat_clone.rs:3351–3402,3447–3544` writes a patch and a conditional bundle. The patch lacks an inventory of refs, a bundle-required marker and an end marker for captured files. The writer fixture at `tests/task_2053_seat_clone_lifecycle_tests.rs:229` calls complete salvage on a present clone. Ordinary end diagnoses an unreadable clone without checking salvage. |
| 4. Interrupted after folder removal | Open | None | The folder goes first (`seat_clone.rs:7074–7079`). End refuses at `session_end.rs:1200`. |
| 4. Interrupted after target removal | Open | None | Target removal comes next (`seat_clone.rs:7091–7108`). End still refuses at `session_end.rs:1200`. |
| 4. Interrupted after pin removal | Open | None | Pin removal precedes lease unlink (`seat_clone.rs:7109–7112`, `session_end.rs:2189`). End still refuses. The ordinary cleanup fixture at `tests/task_2053_seat_clone_lifecycle_tests.rs:857` exercises uninterrupted end. |

PR 5326 binds shared claim release to the ending lease. PR 5600 recognizes the
launch's own claim after a rejected push using one fetched store tip. The
respective tests are in `coordination.rs:3732–3742,5075–5096`. Both changes
address claim ownership. Neither lets ordinary end resume with a missing clone.

**a. Yes.** Start with a clean, published clone and a complete salvage copy.
Interrupt end after folder removal and before lease unlink. A dead owner with
valid ownership evidence and a resolved branch can pass the missing-tree
reclaim decision (`pr_lease_takeover.rs:149–199,235–255,460`,
`ownership/judge.rs:248`). Pickup then calls end, which refuses before
unlinking the lease (`queue_cmd/work.rs:6752–6769`, `session_end.rs:1200–1208`).
Every ordinary retry with those same facts is blocked until someone repairs
the lease or uses an explicit recovery path.

**b. Yes, by a code-derived interleaving.** PR 5960 at `6a78f3c2` took the
lock inside teardown to protect a same-name successor's target and pin.
Confirmed in main, forced reclaim
admits a lease before teardown (`queue_cmd/work.rs:4754–4777`). Teardown can
skip the probe once the folder is gone, then remove the target and pin by
name (`seat_clone.rs:6953–6959,7091–7112,833–839`).

Inferred sequence. Two forced reclaims admit the same dead, clean lease.
The first removes the folder. The second observes its absence at line 6955
and pauses before line 7091. The first finishes and releases the lease.
A launch then creates the same name, pins it and publishes its lease
(`seat_clone.rs:455–478`, `session_start.rs:3047,3839–3878`). Once the new
target exists, the second reclaim resumes and can remove it and the new pin.
An ordinary end that already passed its guards can supply the first removal.

Keep BUG-2868 open. The reported ordinary retry loop still exists, and the
successor race is a separate reason to coordinate teardown before adding
automatic missing-seat recovery.

## Design for a later release

The caller acquires the seat lock before checking holders and keeps it through
its last seat-affecting step, including lease, grant, claim and overlay cleanup.
`destroy_inner` never takes or waits for the seat lock. After acquiring it, the
caller reloads ownership and checks identity and holders against the original
selection. A wait grants no authority. Preserve existing confirmation and
mail-retention rules.

Use one permanent file per validated seat basename under
`<common Git directory>/aida-seat-mutation-locks/`. Resolve the common Git
directory through the verified host checkout. Primary and linked checkouts
must converge on the same file. Validate placement through the parent, which
survives a missing seat. Keep the lock inode after unlock. Open a regular file
without following links. Bound waits on contention and distinguish I/O errors.

| Caller | Holder check today | Lock goes | Meaning under lock | Busy |
| --- | --- | --- | --- | --- |
| `leases.rs:3589` force cleanup | Strict at 3621 | Before that check and mail retirement | Same lease, no peer, no live or unverifiable holder | Retryable keep. No retirement stamp or grant change. |
| `session_end.rs:1974` ordinary and discard end | Interactive at 1471, 1564 and 1713 | After selection, before the first authoritative holder check or mutation | Same lease and peers. Preserve caller exemption and `--include-in-use`. Judge again after prompts. | Retryable refusal before any ownership release. |
| `session_reap.rs:1603` reap | Scan and `KeepUnshipped` check at `seat_clone.rs:7046` | Before fresh reap proof and mail retirement | Same lease and scan tip, current PR evidence and strict holders | Report this seat for retry and continue the sweep. |
| `queue_cmd/work.rs:4754` force claim | Dead-owner admission at 4759, then `KeepUnshipped` at `seat_clone.rs:7046` | Before authoritative admission and through old lease release | Same admitted lease and directory. Repeat death and strict holder checks, even in retain mode. Refuse a vanished or replaced candidate. | Retryable branch refusal. |
| `worktree_dismiss.rs:374` dismiss | Strict at 383, then directory recheck | Before rechecking the judged selection and before the holder scan | Same directory or verified absence, scoped leases and expected pin. Check target holders for an absent clone. | Explicit retryable refusal, or skip the batch row. |
| `worktree_lifecycle_gc.rs:1355` GC | Fresh inspection at 1368 plus shared strict check at `seat_clone.rs:7046` | Before fresh identity and inspection for a clone | Same candidate, eligible now, no holders or ownership change. Keep Cargo targets report-only. | Report the row for retry. |
| `session_start.rs:1746` receipt rollback | Identity at 1752, strict scan at 1763 | Future receipt-owned guard before both checks, through pin release at 1800 | Same invocation's allocation and no conflicting holder or lease | Keep resources and report recovery. Deferred. |
| `seat_clone.rs:476,759` setup rollback | Unfinished-clone retirement. No explicit holder scan in these callers. | Reuse creation's guard across local cleanup | Same newly allocated path and pin. Check holders before removal. | Initial busy refuses before setup, so local cleanup already owns the guard. |
| `session_reap.rs:1686` orphan-pin release | Checks absence and no clone lease in `seat_clone.rs:7156–7168` | Before those checks through compare-delete. Creation's stale-pin cleanup reuses its guard. | Verified absence, no owner, same pin OID | Keep the pin for retry. |

Creation takes the same guard before stale-pin cleanup and directory allocation.
Keep it through atomic lease publication, including any local rollback.
An adoption that publishes a new lease for the name also participates. Audit
lock ordering with scope admission and mail retirement before wiring callers.

- **F1.** Exempt only the ending session's verified own MCP claim. A foreign claim or an independent lease remains a peer.
- **F2.** Scope candidates by exact lease identity, a decoded checkout field or a trusted seat-to-lease binding. Ignore unrelated bad records even if free text mentions the seat. Name the record when it could own this seat and cannot be verified. Legacy records without a proven association need a conservative migration path.
- **F3.** Return a distinct retryable lock timeout before mail retirement or cleanup. Preserve the exact lease, grant, claim and overlay.
- **F4.** Judge holders after the wait for every caller. PR 5960's retain-mode force cleanup skipped the post-wait checks. Forced reclaim must repeat both admission and live tree/target checks regardless of mode. Main's forced reclaim uses `KeepUnshipped`.
- **F5.** Resolve the same host root before dismiss classifies the path, reads the pin or lists leases. A missing clone with the expected pin can still be dismissed from a linked checkout.
- **F6.** Drive each wait through its production command or caller. Use a test seam to pause a real creator or remover and change holders or identity before the wait ends. A raw lock test alone cannot prove entry-point coverage.

The outer startup receipt can roll back after the creation guard drops. At
`session_start.rs:1791–1801` a same-base successor can reuse the pin OID
between directory removal and compare-delete. This remains deferred, as does
device/inode reuse in a directory-only identity check. The lock coordinates
participating commands. An outside process can still open files or alter paths.

Before adding missing-seat recovery, record a durable intent after checking
the exact lease, clean/captured state, HEAD, refs and pin OID at the removal
boundary. Bind it to the seat and lease. For the published route, re-prove
coverage from freshly advertised origin OIDs, including any pin that remains.
For salvage alone, verify the manifest, artifacts and all required objects
without depending on the pin being removed. Require definite absence from a
readable parent and the same lease under lock. Check holders and mount overlap
on the target before touching it. Compare-delete the pin and treat a verified
already-absent resource as done. Release the exact lease last among those
three resources, carry over claim and shell cleanup, and report each observed
outcome, including a failed step or evidence that is missing.

## Proposed slices

Each slice is capped at 300 changed lines including tests. Each keeps existing
refusals until its new proof is available. Split by caller if a cap is reached.

| Slice and files | Change and must-fail check | Left after landing |
| --- | --- | --- |
| 1. `seat_clone.rs`, `session_start.rs`, `session_reap.rs`, lifecycle tests | Add the common lock, creation/adoption and local rollback coverage, and orphan-pin participation. Moving the guard drop before lease publication must fail a second production start's busy assertion. Dropping pin-release locking must fail a reap-vs-create test. | Ordinary teardown and outer receipt rollback. |
| 2. `queue_cmd/work.rs`, `leases.rs`, force-claim tests | Lock production forced reclaim and verify exact admission and strict holders after waiting. Removing the lock must fail the two-force-claim sequence in b. Removing either recheck must fail its own successor or new-holder test. Removing seat scoping must fail the unrelated malformed record control with the basename in free text. Dropping refusal of a bad candidate must fail the exact-record retention and diagnostic test. | Other teardown callers can still supply the competing removal. |
| 3. `session_end.rs`, end tests | Hold the guard through release. Removing the guard or post-wait holder check must fail end-vs-reclaim or late-holder fixtures. Treating timeout as a normal keep must fail exact lease, grant, claim and overlay assertions. Removing the own-claim exemption must fail clean end with that claim. | Missing-folder end still refuses. Other teardown callers remain. |
| 4. One PR per caller, `worktree_dismiss.rs`, `worktree_lifecycle_gc.rs`, `session_reap.rs`, or `leases.rs` and matching tests | Lock each production path. Removing its guard must fail a busy no-mutation test. Removing its fresh identity or holder check must fail a successor or late-holder case. Removing host-root resolution must fail the linked-worktree test that dismisses a missing clone and releases its pin. | Recovery still needs durable proof. |
| 5. `session_end.rs`, `seat_clone.rs`, end and takeover tests | First write lease-bound evidence before folder removal, with no new deletion authority. Omitting the write must fail a production end checkpoint test. Then in a separate PR use it with fresh origin proof, definite absence, strict holder checks and mount/overlap checks. Missing any one proof must turn its refusal test red. Trip end after folder, target and pin; retry through pickup and explicit end. | Old interruptions without evidence and salvage-only recovery. |
| 6. `seat_clone.rs`, `session_end.rs`, salvage and takeover tests | First write a versioned, complete manifest for HEAD, refs, bundle and staged, unstaged and untracked data. Then, in a separate PR, verify self-contained recovery before authorizing cleanup. Omitting any inventory or completion check must fail its missing or truncated artifact test. | Legacy unprovable salvage still needs an operator. |

Slice 2 removes the two-forced-reclaim schedule once creation uses the guard.
Slices 3 and 4 are worth doing before recovery because each closes another
entry to the same target or pin. The recovery PR in slice 5 removes the
reported relaunch block for published seats with durable proof. No single
slice covers both proof routes. Slice 6 is needed for the written salvage-only
criterion. Leave its deletion path parked unless that scope is released.

## Not established

I did not reproduce either interleaving, run the cited behavioral tests, or
establish which process interrupted the original end. I found no landed
three-point interruption test for normal recovery. The slice caps are design
limits. Their implementation size and the legacy ownership migration still
need verification.
