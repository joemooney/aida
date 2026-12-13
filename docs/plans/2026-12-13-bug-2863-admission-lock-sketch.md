# BUG-2863 sketch: who holds review-watch's admission.lock, and for how long

Design sketch for advisor signoff; no code. Citations: main `cca6afac3ce`,
paths under `aida-cli-lib/src/`.

## Summary

- One helper takes the lock: `Directory::admission_lock` (`review_watch.rs:685`)
  → `lock()` (`:710`): 50 tries 20 ms apart (about 1 s), then `WouldBlock`.
  Auto-train's own `.aida/auto-train/admission.lock` uses the same helper via
  `include!` (`review_watch_train_service.rs:5`); its review steps are no-ops
  (`TRAIN` guards, `advisor_loop_service.rs:1438,1466,1491`).
- Verdict: **partly real**. The 2026-11-16 holders are not proven slow. But on
  main three proven paths wait on another lock or the network while holding
  admission.lock (W1-W3 below); W1 has no bound and runs during a drain.
- Smallest fix: run the completion receipt and the failure alert after the
  guard drops, then recheck under a short second hold. The lock, its order
  and the deputy's shared use stay.

## 1. Every place that takes review-watch's admission.lock

"Slow" means a wait on another lock, network, a child process, or a sleep.

| # | Site | Process | Work under the lock | Waits inside? |
|---|---|---|---|---|
| A | `Store::transaction`, `review_watch.rs:838` | worker (review-watch) | load, closure, write state. `advance` passes a closure that calls `finish_confirmed_review` (`review_watch.rs:2761`) | **Yes, PROVEN** (see W1) |
| B | `Store::settle`, `review_watch.rs:886` (`prune`, `reconcile`) | worker; deputy supervisor via `recover_closed_reviews` (`advisor_loop_service.rs:1421`) | `reconcile_lost_dispatchers` (`review_watch.rs:971`), which calls `finish_confirmed_review` at `review_watch.rs:1004`; `confirm` /proc scans | **Yes, PROVEN** (W1) |
| C | `tick_with`, `advisor_loop_service.rs:1161` ("supervising worker") | deputy shell supervisor, every second (`advisor_loop_service.rs:961-990`) | see the list below | **Yes, PROVEN** (W1, W2, W3) |
| D | `check_controller`, `advisor_loop_service.rs:815` | worker, each pass and each 1 s idle slice (`advisor_loop_service.rs:1120`) | `check_controller_locked` (`:832`): read service.json, grant check, binding validate, inode compare (`launch/control.rs:52`) | No wait seen. Grant reads are local files. SUSPECTED quick |
| E | `worker` startup, `advisor_loop_service.rs:899` | worker | read service.json; sleeps 50 ms **after** the guard drops (`:906-914`) | No |
| F | `rebind`, `advisor_loop_service.rs:168` | deputy (socket request) | binding validate, grant ancestry reads, write | No wait seen. SUSPECTED quick |
| G | `advisor loops status`, `advisor_loop_service.rs:223` | operator CLI | read, `pass_health`, `review_blockers`, `retry_blockers` (history files) | No network. Reads history per entry: SUSPECTED slow on a large state |
| H | `rebind_after_launch_with`, `advisor_loop_service.rs:1582` | launcher | read service.json only; the socket request runs after the guard drops (`:1594`) | No |
| I | `admission_quiescent`, `review_watch.rs:6131` | land/ship (via `admission_owner.rs:461`) | read state, `confirm` | No. This is the **waiter** in the bug |
| J | `select_train_members`, `review_watch.rs:6213` | auto-train worker, manual train | read state, per-member `lock()` (each up to about 1 s), `confirm` | Bounded: up to about 1 s per contended member. PROVEN, short |

What site C does while holding the lock (`advisor_loop_service.rs:1165-1376`):
read and write service.json; `try_wait` or a `WNOHANG` reap
(`deputy_shell/runner.rs:276`); an inode compare (`:1088`); on worker exit,
**`record_failure` (`:1246`)**; when grants are retired,
**`reviews_finished` → `reconcile_reviews` (`:1265`, `:1490`)** and
**`revoke_by_id` (`:1267`)**; the drain check (`:1280`, a read plus a
non-blocking try-lock, `admission_drain.rs:230-262`). Outside a drain it also
does `reconcile_reviews` (`:1308`), grant mint and `spawn` (`:1311`, `:1351`).

### The proven waits under the lock

- **W1. Review completion receipt.** `finish_confirmed_review`
  (`review_watch.rs:2833`) calls `ownership::reader::review_finished`
  (`ownership/reader.rs:550`). That takes the session lease-write lock with no
  deadline. After 5 s it falls back to a plain blocking `lock_exclusive`
  (`session/lease_lock.rs:63-71`). Inside, it takes the ownership-store lock
  for up to 10 s (`ownership/store.rs:30`, `:279`). So admission.lock is held
  for as long as any lease writer holds `.aida/sessions/.lease-write.lock`.
  There is no upper bound. Reached from sites A, B and C.
- **W2. Failure alert.** `record_failure` → `record_outcome_with_push`
  (`advisor_loop_service.rs:1627-1723`) takes `failures.lock` (about 1 s
  bound), writes mail, and past the escalation threshold (default 100,
  at most once per 10 min) calls `notify::send_direct_bounded` with a 10 s
  network timeout (`:1638-1645`). PROVEN path; rare.
- **W3. Grant revocation.** `revoke_by_id` → `update_grant` takes the grant
  record lock with a blocking `lock_exclusive` and no deadline
  (`gate/seat_authority.rs:3549`, `:196-205`). PROVEN wait. Its holders are
  short read-modify-writes, so a long hold is SUSPECTED unlikely.

No forge, `gh`, git or store pull runs under the lock: `recover_closed_reviews`
discovers first and locks only in `prune` (`advisor_loop_service.rs:1404-1422`).

## 2. Is the bug real on current main?

**Partly.**

- Not proven: that the 2026-11-16 holders (deputy 454 samples, train worker
  148, reviewers 11) were slow holds. That log had no durations, and drains
  did not exist yet (they came with `aa567732958`, #4363, 2026-11-20).
  `826fa69184a` (#4188) made guards unlock at scope exit
  (`review_watch.rs:773-783`), which removes the inherited-descriptor
  case for reviewers. The deputy shares the lock on purpose (sites C, B).
- Proven on current main: during a drain the worker yields but keeps
  settling. `settle_while_yielded` (`review_watch.rs:3727`) calls
  `store.reconcile()` (site B) and `advance` (site A) every pass. Both can run
  W1 under the lock. The supervisor's tick runs W1 too, once a worker has
  exited and its grant is retired (`:1250`, `:1265`). A waiter is
  `admission_quiescent` (site I) inside a land/ship `acquire_waiting`, bound
  default 180 s (`admission_owner.rs:839`, `:1096`). W1 has no bound, so a
  stalled lease writer makes that waiter miss its bound.
- So AC1 fails for W1, and in a weaker form W2/W3. Keep the bug open.

## 3. Smallest change

Rule: under admission.lock, local I/O and /proc probes only.

1. **Defer W1.** `reconcile_lost_dispatchers` and the `advance` closure stop
   calling `finish_confirmed_review` inline. Under the lock they make the
   same phase change as today and collect `(key, token, lease snapshot)` for
   each confirmed attempt. They keep `attempt.review_lease` set. After the
   guard drops, the caller runs `finish_confirmed_review` for each. Then it
   takes admission.lock again, briefly, and clears `review_lease` (or records
   the refusal diagnostic) only if the same key and token still hold the same
   lease snapshot and phase; otherwise it changes nothing. `review_finished`
   is idempotent: it skips an ended lease
   (`review_watch.rs:2838-2841`) and checks the generation
   (`ownership/reader.rs:586`). A crash in between leaves `review_lease`
   set, so the next pass retries.
2. **Defer W2.** `tick_with` returns the failure reason instead of calling
   `record_failure` at `:1246`. The supervisor loop records it after `tick`
   returns, as it already does for other outcomes (`settle`, `:978`).
   `failures.lock` is a separate file, so serialization of failures.json is
   unchanged.
3. **W3**: keep `revoke_by_id` under the lock, because revoking before the
   retired list is cleared must stay atomic with the service write
   (`:1266-1273`). Pass a deadline instead (`update_grant_until` exists,
   `gate/seat_authority.rs:179`), for example 1 s. A timeout fails the tick,
   keeps the retired grant, and retries next tick. Advisor: accept, or defer.

**Lock order.** Today: admission.lock → lease-write → ownership store. After:
admission.lock is never held while taking those. No new nesting is added.
`<key>.lock` stays inside admission.lock (`review_watch.rs:836-841`).

**Controller binding.** Unchanged. `check_controller_locked` still compares
the binding under admission.lock (sites D, and through `transaction`). The
second, short hold in step 1 touches only `state.json`, not `service.json`,
so it needs no binding recheck. It must recheck the attempt itself (token,
phase, lease snapshot), as said above.

**Deputy supervisor.** Its shared use stays (sites B and C). After steps 1-3
its hold has only local I/O, /proc reads, a WNOHANG reap, a non-blocking
drain try-lock and a bounded grant lock. Outside a drain it still spawns the
worker under the lock (`:1351`): fork/exec, not a wait.

## 4. Regression test

`bug2863_drained_settlement_does_not_hold_admission_across_lease_lock`, in
`tests/task_1993_review_watch_tests.rs` or the nearest review-watch module.

Setup:
1. Temp project. `Store::open`. Write a review-watch state with one entry
   `PR-1`. Its attempt is `Phase::Running`, with a recorded identity and
   dispatcher of an exited child (spawn `true`, reap it), no pgid, and a
   `review_lease` snapshot of a real reviewer lease written under
   `.aida/sessions` (use the existing TASK-3777 fixtures that make
   `finish_confirmed_review` reach `review_finished`).
2. `admission_drain::fixture_drain(root, ...)` (`admission_drain.rs:380`).
3. The test opens `.aida/sessions/.lease-write.lock` itself and holds a flock
   on it. This is the stalled read.
4. Thread S runs `settle_while_yielded(&store)`.
5. Wait until S is past the point of taking admission.lock (poll until the
   `admission.lock` record names "pruning state", or until the lease lock
   has a waiter in `/proc/locks`).
6. Main thread: `dir.admission_lock("bug2863 waiter")`, retried until a 2 s
   bound (each try is about 1 s inside `lock()`).

Asserts:
- The waiter gets admission.lock within 2 s while the lease lock is still
  held by the test.
- Then the test releases the lease lock. S finishes. The attempt is
  terminal, `review_lease` is `None`, and the ownership record is released.

A second case for site C: same fixture, plus a service.json with one retired
grant and no live worker; run `tick_with_launcher` in thread S instead.

Must-fail: run both on unmodified main first. There S holds admission.lock
inside `with_lease_write_lock`, so the waiter sees `WouldBlock` until the 2 s
bound and both fail ("waiter did not acquire within bound"). Paste that run
in the PR body.

## 5. Slices

- **Slice 1** (about 110 code + 80 test lines): step 1 in `review_watch.rs`
  (`reconcile_lost_dispatchers`, `advance`, `settle`) and its caller in
  `reconcile_reviews`/`tick_with`, plus the two W1 tests above. It changes the
  deputy supervisor's path, so it is supervised and Joe merges.
- **Slice 2** (about 80 lines): steps 2 and 3 in `advisor_loop_service.rs`;
  tests `bug2863_tick_failure_alert_runs_after_admission_release` (a blocking
  injected `push`; another thread takes admission.lock meanwhile) and
  `bug2863_revoke_deadline_keeps_retired_grant`. Deputy code: supervised.
  Neither slice changes `gate/` (slice 2 calls `update_grant_until`) or `pr_train`.

## 6. Rejected alternatives

- **A separate supervisor lock.** It removes the serialization that
  `reconcile_reviews` and `check_controller_locked` rely on
  (`docs/internal/testing/bug-2621-holder-investigation.md`, "Remaining
  decision"). Needs a full lock-order design for no gain over step 1.
- **A longer waiter bound.** No bound covers an unbounded wait.
- **A deadline on the lease-write lock only.** Still holds admission.lock
  for that deadline on every pass while a lease writer is busy.
- **Holder receipts (TASK-3809 finding 1).** Names holders; shortens nothing.

## Open questions for the advisor

1. Pickup needs a valid receipt before it retires a retained checkout
   (comment at `review_watch.rs:2757-2760`). Is a short window with a
   terminal phase and `review_lease` still set safe for pickup? Slice 1
   assumes pickup treats it as "not finished yet". Unverified.
2. W3: accept a 1 s grant-lock deadline under admission.lock, or move
   revocation out with a two-phase retired list?
3. Do findings 1 and 2 moved from TASK-3809 (holder receipts, abandoned-child
   recovery tests) stay on BUG-2863, or move to a new spec? This sketch does
   not cover them.
