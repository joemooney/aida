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
  and the deputy's shared use stay. **Amended:** the first hold now persists
  a settling claim before it releases the lock (see the amendment at the end).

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
   calling `finish_confirmed_review` inline. Under the lock they leave the
   phase active, persist a settling claim (amendment, item 1) and collect
   `(key, token, claim)` for each confirmed attempt. They keep
   `attempt.review_lease` set. After the guard drops, the caller runs `finish_confirmed_review` for each. Then it
   takes admission.lock again, briefly, and settles only if the same key and
   token still hold its claim (amendment, item 3). `review_finished`
   is idempotent: it skips an ended lease
   (`review_watch.rs:2838-2841`) and checks the generation
   (`ownership/reader.rs:586`). A crash in between leaves the claim, which a
   later worker pass reclaims (amendment, item 4).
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

**Replaced by the amendment's slices A and B.** The old slice 2 (W2, W3) is
not part of the amendment; see its question 4.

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
   assumes pickup treats it as "not finished yet". Unverified. **Moot after
   the amendment:** the phase stays active until the receipt is settled.
2. W3: accept a 1 s grant-lock deadline under admission.lock, or move
   revocation out with a two-phase retired list?
3. Do findings 1 and 2 moved from TASK-3809 (holder receipts, abandoned-child
   recovery tests) stay on BUG-2863, or move to a new spec? This sketch does
   not cover them.

## Amendment 2026-12-13: durable settling claim

Required by the advisor ruling of 19:52 MST. Citations: main `34c61ea0e75`;
`@3113dd95` marks the closed #5988 head. The gap: S1b released admission
(`review_watch.rs:2776-2778@3113dd95`) with nothing persisted about the
receipt it still owed.

**1. The claim.** A new field `settling: Option<Settling>` on `Attempt`
(`review_watch.rs:348`), stored in `.aida/review-watch/state.json`:
`attempt` (the token, checked against the enclosing attempt), `lease` (the
SHA-256 of the exact `review_lease` TOML: the lease binding), `claim` (a
random nonce for each claim), `owner` (the settling process's `Identity`:
pid, start and boot), `started_at`, `deadline` (`started_at` + 120 s),
`target` (`Superseded`; slice B adds `Exited`) and `reclaims` (u8). The
first hold writes it inside `Store::transaction` (`:834`), under
admission.lock and the `<key>.lock`. That write goes through
`Directory::write` (`:672`: temp file, fsync, rename, directory fsync).
The phase stays `Superseding`, and `review_lease` stays set. The lock is
released only after that write returns. `validate_state` (`:1555`) refuses a
claim on an attempt with no `review_lease`, with a different token, or with
a lease hash that does not match. A claim therefore always means "a receipt
is still owed".

**2. Each admission holder treats a settled attempt as non-terminal.** The
claim does not change the phase. `active()` (`:1892`) also returns true when
`settling` is set, so a stray phase write still holds the slot.
- `review_blockers` (`advisor_loop_service.rs:1445-1460`), through
  `active()`, reports the attempt as a blocker. The retired grant stays,
  and `reviews_finished` (`:1429-1431`, called at `:1265`) returns false.
- The Superseded marker in `reconcile_reviews`
  (`advisor_loop_service.rs:1520-1523`): **the one edit in this file**. The
  marker also requires `attempt.review_lease.is_none()`, so it never sets
  Superseded on an attempt that still owes a receipt. That covers a claimed
  attempt (by item 1) and an unclaimed one. The supervisor makes no receipt
  I/O and never reclaims.
- `admission_quiescent` (`review_watch.rs:6151`) returns a typed busy
  error, and the land/ship wait retries. A new match arm says "settling its
  completion receipt (owner PID n, deadline t)".
- Through `active()`: `select_train_members` (`:6239`) rejects or ejects
  the member, the pickup refusal (`:2396`) applies, and capacity (`:2064`,
  `:2535`, `:6078`) stays held.
- The retain predicate in `Store::settle` (`:893-905`) also keeps an entry
  with any claim, so a closed-change prune never drops a pending receipt.
- `reconcile_lost_dispatchers` (`:971`), `mark_unclaimed_exit` (`:4237`) and
  `mark_spawn_failed` (`:4264`) do not change the phase of a claimed attempt.
  `mark_unclaimed_exit` still stores its exit diagnostic; settlement adds to
  it and never overwrites it.
- `advance` (`:2747`) in another watcher, or in the same one: it returns
  `hold_cause` and makes no receipt I/O, unless the claim can be reclaimed
  (item 4).
- `release` (`--release KEY`, `:944`) refuses while a claim cannot yet be
  reclaimed. After that, it releases and prints the owed-receipt diagnostic
  keyed by PR.

**3. Settlement.** After the lock drops, the owner calls
`finish_confirmed_review`. It then takes the second hold through
`Store::transaction`. If the attempt (key and token) still holds a claim
with the owner's nonce and lease hash, one state write does all of this:
records the refusal diagnostic if there was one, sets
`review_lease = None` and `phase = target`, and clears `settling`. If the
nonce differs (someone reclaimed it) or the attempt is gone, the owner writes
nothing. If the second hold cannot get the lock, the owner retries until the
deadline and then leaves the claim for recovery. In every case the owner
also prints the PR-keyed result ("completion receipt refused; retained
checkout requires recovery: ..." or "settlement taken over"). So whoever
finalizes the attempt persists the diagnostic, and the log always has it. A
refusal never skips the diagnostic (the gap at `:2817-2819@3113dd95` and
`:2831@3113dd95`).

**4. Crash recovery.** A crash leaves the claim, a `Superseding` phase and
the lease on disk, and every holder in item 2 still treats the attempt as
non-terminal. Every worker pass reaches `advance` for the attempt again:
the normal pass through `supersede` (`:2685`, open changes) and `:3625`
(closed ones), and the yielded pass at `:3733`. The first hold of `advance` reclaims the claim once the `owner` identity is no
longer alive, or once `deadline` has passed. It writes a new nonce, owner and
deadline and increments `reclaims`, then settles as in item 3. A live owner
that has been overtaken loses at the nonce compare. A receipt published twice
for the same lease binding succeeds through the #5988 r1 same-binding
acceptance (`ownership/reader.rs`, carried into slice A). When
`reclaims` reaches 3, the reclaimer makes no more receipt I/O and settles
straight to `target` with the diagnostic "completion receipt unsettled after
3 claims; retained checkout requires recovery". Only workers reclaim; the
deputy only blocks. Every end state is terminal with the receipt published or
with a recovery diagnostic; none is silently Superseded with a receipt owed.

**5. The two races, rerun.**
- *#5980 r2 (stale finisher).* Finisher A captures a lease snapshot. The
  stored snapshot then changes during A's wait, with the same key, token
  and phase. A must not clear the new snapshot. Now any replacement
  either reclaims, which writes a new nonce, or fails the lease-hash
  compare, or replaces the token. In each case A's second hold writes
  nothing and prints its result. The claim stays for its rightful settler,
  and when it expires a reclaimer settles the current snapshot. The
  supervisor stall (finding 1) cannot return: the supervisor makes no
  receipt I/O.
- *#5988 r2 (deputy marker).* Worker W confirms the attempt and releases
  admission. The deputy tick (`:1265` → `:1520-1523`) then marked the attempt
  Superseded with its receipt still pending. W's second hold failed its
  phase filter and dropped the refusal. Now W's claim and lease are on disk
  before the release. The marker skips the attempt (`review_lease` is set),
  and `review_blockers` keeps the retired grant. W's second hold finds its
  nonce and records the result, with its diagnostic, in one write. The next
  tick sees a terminal attempt with no lease and revokes. (#5988 r1's two
  finishers: the second sees a live claim and does no I/O.)

**6. Slices** (both supervised; Joe merges; nothing under `gate/`).
- **A (about 300 lines with tests; if it runs over, the reclaim cap and its
  test move to B):** `Settling`, its validation, `active()`, the
  two-hold `advance` with reclaim and the reclaim cap, the holder guards in
  item 2, the single check in `advisor_loop_service.rs`, and the
  same-binding receipt acceptance. Each must-fail test fails when its guard
  is removed:
  `bug2863_deputy_marker_skips_receipt_owed_attempt`,
  `bug2863_refused_receipt_persists_diagnostic_and_clears_claim`,
  `bug2863_raw_waiter_acquires_admission_during_receipt`,
  `bug2863_live_claim_blocks_second_finisher`,
  `bug2863_stale_finisher_writes_nothing_after_reclaim`,
  `bug2863_dead_owner_claim_is_reclaimed_and_settled`,
  `bug2863_reclaim_cap_settles_with_recovery_diagnostic`,
  `bug2863_quiescent_train_and_prune_hold_settling_attempt`.
- **B (about 200 lines):** the worker's lost-dispatcher path
  (`reconcile_lost_dispatchers` called from `Store::settle`) claims with
  target `Exited` and settles after release. The supervisor's call keeps
  main's inline behavior for an unclaimed attempt and skips a claimed one.
  The edit goes in `review_watch.rs`; `advisor_loop_service.rs` is not
  touched. Tests: `bug2863_lost_dispatcher_receipt_runs_outside_admission`,
  `bug2863_closed_change_prune_keeps_claimed_running_attempt`,
  `bug2863_supervisor_reconcile_skips_claimed_running_attempt`.

**7. Open questions for the advisor.**
1. Is a 120 s claim deadline right? The receipt path's own waits are 5 s
   for the lease lock, then unbounded, and up to 10 s for each ownership
   read.
2. A drain whose yielded worker dies leaves an orphan claim that nobody
   reclaims. The land/ship wait then refuses at its bound and names the
   claim. Is that acceptable, or should the supervisor start a settle-only
   worker during a drain?
3. An older binary ignores `settling`, because `Attempt` does not deny
   unknown fields. Is that acceptable on a single-live-binary substrate
   (rollback clears state by hand, as the BUG-2425 note says)?
4. The supervisor-side W1 (inline receipts in `reconcile_reviews`) and the
   old W2/W3 slice: should they get a follow-up spec, or stay on BUG-2863?

## Amendment 2026-12-14: A2 output after commit and receipt adoption

Required by the advisor ruling of 01:42 MST, which closed #6006. Citations:
`@e4f94cb8` is the closed branch `bug-2863-a-settling-claim`.
`als` means `advisor_loop_service.rs`. Every other path is `review_watch.rs`.

**1. Output after commit.** I searched for `eprintln!`, `println!` and
`writeln!` at `@e4f94cb8`. I checked every `transaction` closure (23 sites),
the lock scope of `settle` (`:947-990`), `admission_quiescent` (`:6363`),
`select_train_members` (`:6452`), and every function they call. Two sites
write to stderr while a lock is held. No site writes to stdout.
- **S1.** `Store::release`, at `:1033` inside the closure at `:1010-1039`,
  prints the owed-receipt line. Admission and `<key>.lock` (`:894-897`) are
  both held. This is the line the ruling names.
- **S2.** `RuntimeLock::drop` (`:836`) prints when `unlock` fails. In
  `transaction`, `_change` is dropped before `_global`, so the change lock's
  failure is printed while admission is still held.

The mechanism is a per-thread buffer of pending stderr lines,
`DEFERRED: RefCell<Vec<String>>`, with one function to fill it,
`defer_stderr(line)`. Its owner is a `Deferred` guard. `transaction`,
`settle`, `admission_quiescent` and `select_train_members` each declare that
guard *before* their first lock guard. Rust drops locals in reverse order, so
the guard drops after both locks are released. That holds on success, on
every `?` error path and on unwind. Its `Drop` takes the buffer and writes it
to stderr, so the lines appear only after the state write has committed or
been abandoned. S1 and S2 call `defer_stderr`. Outside any guard,
`defer_stderr` writes at once, because no Store lock is held there. Nesting is
counted, so only the outermost guard flushes. The only change to the closures
is that S1's `eprintln!` becomes `defer_stderr`. `settle_receipt` and the
`Capped` arm already print after release.

**2. Receipt adoption.** Queue teardown (`queue_cmd/work.rs:8071`,
`end_finished_review`) publishes `review_finished` for the reviewer's lease
when the reviewer exits. It can then reap the lease. Pre-A main marked the
attempt Superseded at `als:1520-1523`, without receipt I/O. Slice A added
`review_lease.is_none()` to that marker (`als:1527`).
- *Same binding.* The ownership record for the snapshot's review key
  (`WorkKey::Review{change, head}`, derived from the snapshot through
  `dual::key_for_lease`, with no spec-store lookup) has `holder == None` and
  `phase == Closed{why}`, where `why == review_finished_reason(snapshot)`.
  The snapshot is `attempt.review_lease`, not the current lease file, which
  teardown may have removed. This is exactly the predicate behind the #5988
  same-binding acceptance in `review_finished_until`
  (`ownership/reader.rs:584-590`). A2 factors it into one function,
  `receipt_published(record, why)`, used by both, so the two places cannot
  disagree.
- *The check.* A new reader, `review_receipt_published(root, snapshot)`, runs
  under `within_wait_budget(Instant::now())`. That is a zero budget: one
  try-lock with no sleep. It also refuses a non-review lease before it
  derives a key. A busy lock, an unreadable record or a missing record
  returns false, so the attempt is not adopted on this pass.
- *Where.* `adopt_published_receipt(root, attempt)` in `review_watch.rs`
  runs only on a `Superseding` attempt with `settling == None`,
  `review_lease` set and `confirm` Ok. If the receipt is published, it sets
  `review_lease = None` and `phase = Superseded` in the caller's write, with
  no diagnostic. It has two callers:
  1. The deputy marker (`als:1526`), as the marker's alternative to
     `review_lease.is_none()`.
  2. The worker's first hold in `advance_within`, before the claim at
     `:2893`. The worker then neither claims nor opens a released window.

  A claimed attempt is never adopted. Its owner's I/O meets the same-binding
  acceptance and settles normally.
- *A different binding.* If the record is `Closed` with another `why`,
  `Reviewing` under another session, or missing, the check returns false.
  The attempt keeps the slice A path: the deputy skips it, and a worker
  claims it, and its receipt I/O refuses with the recovery diagnostic. Only
  the exact receipt that the snapshot owes counts as settled.

**3. The two #6006 r1 scenarios, rerun.**
- *Stalled stderr.* `aida review watch --release PR-1` has stderr on a pipe
  whose reader has stopped, and the pipe buffer is full. At `@e4f94cb8` the
  closure blocks at `:1033`, so a land waiter in `admission_quiescent` misses
  its bound. Now the closure only buffers. `transaction` writes the state,
  `_change` and `_global` unlock, and then `Deferred` blocks on the pipe with
  no lock held. The waiter gets admission. An S2 failure is deferred the same
  way.
- *Teardown first.* PR-1's attempt is `Superseding` with lease L, and its
  reviewer exits. Teardown publishes `Closed{why(L)}` and reaps L. The worker
  exits before its next `advance`, and its grant is retired. Then a drain
  begins, so no worker respawns (`als:1280`). At `@e4f94cb8` the marker skips
  the attempt, `review_blockers` holds the grant, and `admission_quiescent`
  stays busy. The drain is stranded. Now the marker's check finds
  `Closed{why(L)}` with no holder, so the attempt is adopted as Superseded
  with its lease cleared. The blockers empty, the grant is revoked and the
  land proceeds. If a yielded worker is still alive, its first hold adopts
  the receipt instead, with no claim.

**4. Slice A2** (operator mode; Joe merges). A2 starts from `@e4f94cb8`,
rebased onto main. Its delta on top of that branch is at most about 300
changed lines, including tests. The branch's own +905/-46 is the slice A
mechanism that the 23:14 MST ruling accepted, and A2 adds nothing else. A2
edits `review_watch.rs` (S1, S2, `Deferred`, adoption),
`ownership/reader.rs` (the shared predicate and the reader) and the
`als:1526` marker. It touches no file under `gate/`. Each of these tests
must fail on `@e4f94cb8` and when its guard is removed:
- `bug2863_release_output_waits_for_admission_release`. A test-only stderr
  sink tries `admission_lock` from inside `write`. It fails at `@e4f94cb8`
  and passes with the buffer.
- `bug2863_deputy_adopts_teardown_receipt_during_drain`. The fixture
  publishes the receipt through `review_finished`, holds a fixture drain and
  has no worker. Assert that `reconcile_reviews` leaves the attempt
  Superseded with no lease and no diagnostic, and that `admission_quiescent`
  returns Ok.
- `bug2863_watcher_adopts_receipt_without_claim`. Same fixture, and the test
  holds the lease-write lock. Assert that `advance` returns promptly, that no
  `settling` was ever persisted, and that the attempt is Superseded.
- `bug2863_different_binding_receipt_is_not_adopted`. Publish a receipt for
  a changed snapshot. Assert that the attempt stays Superseding with its lease
  set.

The five deferred follow-ups stay deferred.

**5. Open questions for the advisor.**
1. Is the size reading right: about 300 lines on top of the closed branch,
   rather than about 300 against main?
2. S2 prints only when `unlock(2)` fails. Should it be deferred as above, or
   left as it is to keep the delta small?
3. The zero-budget read can still replay a `.pending.json` ownership journal
   under admission (`ownership/store.rs:480-492`). That is local I/O. Is that
   acceptable, or should the reader return false while recovery is pending?
4. Under a drain with no worker, a *different-binding* or *unpublished*
   receipt still holds the attempt until the land bound. That is the orphan
   case accepted in Q2 of the 2026-12-13 amendment. Does it stay accepted?

## Amendment 2026-12-18: receipt and ownership work outside admission.lock

The 23:58 MST ruling replaces the receipt and ownership steps in the
earlier amendments. Citations below use origin/main `7f61f9ecb9b3` and
are relative to `aida-cli-lib/src/`. Code slices start after advisor signoff.

### 1. I/O leaves admission.lock entirely

The common failure across #5988, #6006, #6269 and #6278 was receipt and
ownership I/O inside admission transactions. #5988 moved the watcher
write but left the supervisor inline. #6006 added a claim and proposed
locked receipt adoption for teardown. #6269 bounded the lease flock
and stranded drained attempts. #6278 restored supervisor settlement
under admission, including the ownership read and receipt write.

On main, `Store::transaction` (`review_watch.rs:834`) holds admission
and the change lock when `advance` (`review_watch.rs:2747`) calls
`finish_confirmed_review` (`review_watch.rs:2833`). `Store::settle`
(`review_watch.rs:884`) calls `reconcile_lost_dispatchers`
(`review_watch.rs:971`) under admission. `tick_with`
(`advisor_loop_service.rs:1152`) reaches that same reconciler through
`reviews_finished` (`advisor_loop_service.rs:1431`) and
`reconcile_reviews` (`advisor_loop_service.rs:1492`). Its supersession
marker can also promote on process proof alone. `review_finished`
(`ownership/reader.rs:550`) takes the lease writer before ownership.
`with_lease_write_lock_until` (`session/lease_lock.rs:37`) accepts a
deadline. Its default caller can fall back to a blocking flock.
`OwnershipStore::read_lock` (`ownership/store.rs:458`) has a 10 s
shared-lock bound (`ownership/store.rs:30`). It can then wait another
10 s for an exclusive lock and replay the pending journal.

**Record.** Under admission, confirm the attempt with the existing
process and group proof in `confirm` (`review_watch.rs:2858`). For a
captured lease, persist an intent on the attempt before releasing the
guard. The enclosing change key and attempt token identify it. The
intent holds the hash of the exact retained `review_lease` snapshot,
the expected phase, the target (`Superseded` or `Exited`), a nonce,
and the settler's exact process identity, claim time and 90 s expiry.
Keep the snapshot, phase and prior diagnostic. Validate on load and
commit through `Directory::write` (`review_watch.rs:672`).
Attempts without a captured lease keep their existing process-proof path.

**Settle.** Both authorized host ticks run the same settlement logic
after their admission scopes return. The watcher runs it on normal
passes and from `settle_while_yielded` (`review_watch.rs:3727`). The
review supervisor runs it during drains, even with no watcher or retired
grant. Auto-train skips it. `reviews_finished` reads persisted blockers.
Each tick claims at most one intent, least recently tried first. Reclaim
with a new nonce after proven owner death or expiry. Recheck process proof
before receipt work. Preserve host, controller and review-lease checks.

Outside admission, first check for an exact receipt or ended lease
(section 2). If publication is still needed, a recent supersession gets
one lease-flock try. At 90 s from its recorded request, it gets up to
200 ms. Persist the first confirmed-exit time for lost dispatchers
and use it for age. Clip all flock waits to the remaining claim budget.
Ownership read, recovery and update flocks each keep their 10 s cap. Check the
claim deadline after acquiring locks and at the redo commit boundary
of `OwnershipStore::update_all_checked` (`ownership/store.rs:303`).
These are flock and write-start bounds. A stalled filesystem can delay
unlocked I/O, including committed redo recovery.

Publish under lease-write, then ownership. Recheck the exact lease
binding and holder and use the existing ownership generation compare.
Use the same bound-receipt predicate before lease-write and again inside
it. A second settler, including an overtaken owner, can observe the
same already-published receipt as success. A different binding or
generation stays protected. Retrying a committed redo batch recovers
the same publication. A late finisher cannot publish a second receipt
for that generation.

**Record the result.** Drop all lease and ownership handles first.
Take a short admission hold for `state.json` only. Compare the key,
token, expected phase, current snapshot hash and nonce. On a match,
record published or ended, clear the lease snapshot and intent, and
set the target in one write. For a definitive write refusal on a verified
binding, record the recovery diagnostic and free the slot as on main.
Unknown teardown proof, contention and uncertain commits keep the slot.
Clear only the owner and keep the last claim time for retry ordering.
Use a typed flock outcome. An I/O `TimedOut` alone is insufficient.
A mismatched finisher cannot change state. Emit receipt diagnostics
after releasing admission.

**While pending.** `active` (`review_watch.rs:1892`) counts the slot.
`claim_pickup_in` (`review_watch.rs:2380`) refuses competing pickup.
`Store::settle` keeps the attempt and log even when discovery omits the
change. `Store::release` (`review_watch.rs:944`) and supervisor or
late dispatcher phase updates preserve the intent.
`select_train_members` (`review_watch.rs:6213`) refuses or ejects the
member. `admission_quiescent` (`review_watch.rs:6123`) returns typed
busy naming the pending change and attempt. Retired grants stay held.
These decisions use watcher state and existing process checks.

**Crash and locks.** Before intent commit, a later scan starts again.
After commit but before publish, a later tick reclaims the intent.
After publish or partial redo, retry by recovering and adopting the
exact receipt. A missed result hold leaves the intent for the same
replay. After result commit, a stale retry fails the state compare.
Admission may nest the change lock on the first hold. Release both
before lease lookup, ownership read, journal recovery or writes. The second
hold uses admission alone and never calls service reconciliation.
`Directory::lock` (`review_watch.rs:710`) keeps its roughly 1 s flock
retry window. No receipt retry or report extends that hold.

### 2. Ended leases count as settled

Require complete attempt death proof and the recorded lease worker veto
in `finished_review_worker_is_gone` (`ownership/reader.rs:522`).
Outside admission, use the canonical exact lease read rules
(`leases.rs:342`) against a pinned host sessions directory. A genuine
missing entry for the captured lease ID proves it ended. Read errors,
untrusted paths and changed or malformed leases leave the outcome
unknown. Ordinary `session end` unlinks the lease before calling
`lease_released` (`session_end.rs:2189,2229`). Reap has the same
ordering (`session_reap.rs:1765`). Unlink can therefore settle watch
state even while the ownership release is delayed.

With a lease file still present, accept ordinary release only with
host-recorded evidence bound to that exact lease generation and review
key, with its holder released. Main's `lease_released`
(`ownership/dual.rs:328`) records a free-form reason. A holderless
record or a different `Closed` reason alone cannot prove that binding.
Use the same snapshot-derived binding as `review_finished_reason`
(`ownership/reader.rs:495`) in the ordinary review release transition
where teardown can verify it. Read that evidence under the ownership
lock outside admission. The `Ended` result frees the slot without
minting a completion receipt. A same-binding completion receipt takes
the existing worker veto in `review_completion_matches`
(`ownership/reader.rs:514`). Neither route bypasses retained-checkout
guards. After the short result hold, quiescence applies its usual
terminal-attempt process proof and can pass during the same drain.

### 3. Test matrix

Use barriers at the commit and flock seams, injected time at 90 s,
and bounded watchdogs. ADR-76 rows exercise real gate or authority seams.

| Test | Setup | Action | Expected result | Bound asserted | ADR-76 |
|---|---|---|---|---|---|
| Waiter under ownership flock | Confirmed-dead running review, captured lease, active drain. Hold ownership exclusive. Run separately for watcher and supervisor. | Park settlement at the ownership read. Try admission, probe quiescence and run a land waiter. | Admission acquired with the flock still held. Quiescence reports typed busy for the intent and land refuses at its deadline. | Admission and busy probe each within 2 s. Land respects its fixture deadline with the flock still held. | Yes |
| Ordinary teardown during drain | Dead supersession, no watcher, captured lease, no receipt. Cover unlink before ownership release and exact bound release with file retained. | Run the supervisor while drained. Check pickup, prune and train before result commit. | Pending intent blocks all three and retains the grant. After commit, terminal and quiescent, with zero receipt writes. | One eligible supervisor tick and one short result hold after evidence is readable. | Yes |
| Receipt with busy lease writer | Matching holderless receipt and dead worker. Hold lease-write flock. Use wrong-binding and live-worker controls. | Run supervisor settlement and query quiescence. | Exact receipt adopted without entering lease-write. Controls remain blocked. | One tick with the flock held, zero lease-write attempts on the matching path. | Yes |
| Aged versus recent | Confirmed-dead supersessions just below and at 90 s. Busy lease writer, no receipt. Include a live or unobservable process control. | Run each tick, then release the flock and rerun. | Recent defers after one try. Aged takes the bounded path. Neither clears on contention. The control never sets an intent. | Zero wait for recent, at most 200 ms of lease-flock wait for aged, neither under admission. | Yes |
| Crash before publish | Durable intent, writer killed before receipt. | Next eligible tick reclaims it. | Pending still blocks until one receipt and one terminal state commit. | Next eligible tick after proven death, within one fresh claim budget for lock waits. | Yes |
| Crash after publish | Kill after redo commit and before state result. Also run after completed replay. | Next eligible tick recovers or adopts. | Single receipt journal entry and one terminal result. | One eligible tick with free locks, no lease-write wait for adoption. | Yes |
| Two settlers | Pause A after intent commit. Start B before expiry, then allow reclaim at expiry and release A. | Interleave through receipt and result CAS. | One receipt for the generation and one winning result. No stale diagnostic. | No second claim before expiry while A is live. No new write start by A after expiry. | Yes |
| Unknown teardown evidence | Bad lease read, different generation, or holderless unbound release. Include a contained caller. | Run settlement during a drain. | No ended outcome or completion receipt. Unknown remains busy. A contained caller cannot write. | Quiescence probe within 2 s without an ownership wait. | Yes |
| Supervisor deferral report | Confirmed-dead captured review, lease-write busy. Inject a sink that tries admission. | Run one supervisor tick. | One report containing change, attempt and waited ms. Sink can acquire admission. | One report per actual deferral, after guard drop. | Yes |

The waiter row must fail on main for both callers. Main reaches
`review_lease_ended` (`ownership/reader.rs:477`) under admission and
waits on the held ownership flock beyond the test's 2 s bound. The
teardown row's final phase alone can pass on main via the supervisor's
process-only marker. Assert the pending and ended outcomes too.

### 4. Carried P2 deferrals

- `7261de3a` goes in slice D. Return the supervisor deferral to its caller.
  Emit one report after admission drops, including on a drained tick.
- `02ee96a5` goes in slice D with the new route. Use an explicit
  `crate::ownership::reader::` path at the receipt writer call.
  Inventory the supervisor route in `scripts/store-writers.toml` and
  check the scanner sees it.

### Slices

Each code PR caps its delta at 300 changed hand-written lines including
tests. Joe merges in operator mode after review.

1. **A.** Bound and make the ownership receipt operation idempotent.
   Share the exact receipt predicate and keep host checks. Must fail
   with duplicate publication or with the exact-binding or host guard
   removed. Cover the busy-writer receipt probe here.
2. **B.** Add the durable intent and result compare in watcher
   supersession, plus pickup, prune, train and quiescence retention.
   Must fail if a pending attempt can be pruned or a stale result
   clears it. Exercise both crash points and the settler race.
3. **C.** Implement ended evidence and the typed retry policy. Must
   fail if unlink leaves the intent pending, a mismatched release
   clears it, or aging skips proof. Exercise recent and aged bounds.
4. **D.** Switch shared lost-dispatcher recovery and supervisor
   supersession to intent-only reconciliation. Run the supervisor
   settler during a drain. Land both P2 items here. The two waiter
   variants, drained teardown, report ordering and writer inventory
   must fail with their respective guards removed. Re-run the receipt
   and age rows through the supervisor entry point.

### Open questions for the advisor

- Confirm the proposed treatment of a still-present lease. Main lacks
  generation-bound ordinary release evidence. A legacy unbound record
  stays pending while the exact lease file remains.
- Confirm the 200 ms aged flock allowance and the one-intent tick limit.
- Confirm deployment fencing for older binaries that ignore the intent
  field. Mixed-version writers can otherwise clear a pending attempt.
