# Design note: the default-branch linkage overlap is all-or-nothing (BUG-2402)

Spec: BUG-2402. Status: design note, waits for advisor signoff. No code until
it is signed. Background: #5999 and #6015 (S2) closed. The kept branch is
`bug-2402-s2-linkage-phase` at a89806c47c1.

## 1. The all-or-nothing rule

**What overlaps.** For each default-branch ref, only the `aida show` (TOON)
linkage scan overlaps two reads: the history read
`referencing_commits_on_ref` (`git log <rev> -F --grep`) and the trace read
`trace_files_on_ref` (`git grep -I -F -z`). Both are in
`aida-cli-lib/src/shipped_linkage.rs` and run through `git_out_until`, then
`command_output_with_timeout_detail` / `run_bounded` in
`aida-cli-lib/src/bounded_process.rs`. The caller chain is
`requirements_cli.rs` → `toon_show_linkage_line` →
`scan_default_branch_linkage_until` → `scan_refs_until`. The completion
warning (`scan_default_branch_linkage_within`) and
`has_shipped_commit_on_default_branch` stay serial and unchanged.

**Pin first.** Before either read, the ref is resolved once to a commit
(`rev-parse --verify --end-of-options <ref>^{commit}`). The overlap and any
fallback both read that SHA. Output still names the ref (`on=origin/main`).
If the pin times out, the scan is incomplete (as on main). If the pin fails
for another reason, the ref is scanned serially by name, exactly as on main.

**Side outcome.** Each side ends in exactly one of two states:

- `Clean(evidence)`: the child spawned, both pipe readers started, it exited
  before the deadline with an accepted status, and every output record
  parsed. Accepted statuses: `git log` exit 0; `git grep` exit 0 (hits) or 1
  (no hits).
- `Failed`: anything else. This covers a worker-thread spawn failure, a Git
  child or reader-thread spawn failure, a timeout, any other exit status
  (for example 128 when git cannot start its own threads), a killed child, a
  worker panic, and a grep hit line without the NUL or the `<sha>:` prefix.

Today `git_out_until` folds every non-zero exit into `Ok(None)` ("nothing
found"). The overlap needs a variant that keeps the status. Main's mapping
stays the same for every other caller.

**The single acceptance point.** One function,
`accept_overlap(history, trace) -> Result<RefEvidence, Rejected>`, is the
only place overlapped results can become linkage. It runs only after both
sides have returned and been joined. Every child has then been reaped:
`run_bounded` kills and reaps on timeout, and the kept branch's
`bounded_process.rs` change does the same on reader-spawn failure.

- Both sides `Clean`: return `RefEvidence { commits, trace_files }`. That is
  exactly what the serial body computes from the same two reads at the
  same SHA.
- Otherwise: return `Rejected { floor }`. Both outcomes move into the
  function and are dropped there. `Rejected` carries no counts and no commit
  list, only the never-downgrade floor (section 2). By construction, no other
  partial result can leave the function.

**Fallback.** When the overlap is rejected, the full serial body (history,
then trace) is rerun for this ref at the pinned SHA under the same scan
deadline. This is main's `scan_refs_until` loop body, extracted unchanged.
The rerun happens only after the overlap's children have exited, so the
two attempts never compete for task slots. The loop's per-ref break and
continue rules stay as on main.

## 2. Never downgrade

**Corroborated** is the doctor's rule (`DefaultBranchLinkage::corroborated`,
`found_on.is_some()`). It holds when a commit on the ref passes
`referenced_spec_ids_from_messages`, or when a tracked file at the ref carries
an exact `trace:<ID>` token. Either one is enough. Strength order:
`shipped=true` > `shipped=unknown` > `shipped=false`.

**Floor.** The floor is a `Clean` side, from a rejected overlap, that found
at least one match at the pinned SHA. It is a complete read and proves
`shipped=true` on its own, so it is not a partial result. The final result
for the ref is the stronger of the serial fallback's result and the floor
rendered alone:

- History floor: `shipped=true commit=<sha> commits=N files=unknown
  reason=scan-timeout`. This is main's own output when the log finishes and
  the grep times out.
- Trace floor: `shipped=true commits=unknown files=N reason=scan-timeout`.
  This needs a new `commits=unknown` token (Q2).

A fallback can confirm the floor or add to it, but never weaken it. After a
rejected overlap, `shipped=false` is allowed only when both serial reads
end `Clean` with no match. Otherwise the result is `unknown`.

## 3. The #6015 P1 scenarios, walked through

The r2 text is not on the spec or the PR. Only the close summary is
recorded, so P1-A and P1-B below are reconstructed from the code at
a89806c4 (Q5).

| # | Scenario | Under this design |
|---|---|---|
| r1-1 | Task-slot pressure: the second Git spawn gets EAGAIN and becomes empty evidence (`shipped=false`), or a reader `thread::spawn` panics | A spawn failure is `Failed`, and a reader-spawn failure is an `Err`, not a panic. The overlap is rejected, then serial runs alone after the joins, with main's slot demand. Closed. |
| r1-2 | A fetch moves `origin/main` between log and grep, so a stale trace plus new history gives `shipped=true` | Both sides and the fallback read one pinned SHA. Closed. |
| P1-A | A `git grep` worker startup failure: git exits 128 when it cannot create threads, `git_out_until` reads that as `Ok(None)`, the count is 0 files, and a trace-only spec shows `shipped=false` | Grep exit ∉ {0,1} is `Failed`, so the overlap is rejected and the serial rerun has the slots main has. If that rerun also fails, the rule in section 2 gives `unknown`, not `false`. Closed. |
| P1-B | The trace side fails, `read_parallel` returns `None`, and the serial rerun's log times out or fails, which discards the corroborated history (`shipped=true` becomes `unknown`) | The clean history side is the floor, and the final result is at least the history-floor rendering. Closed. |

## 4. Test matrix

Fixture: `shipped_repo_with_trace` from the kept branch. TASK-7 has a commit
and a trace; TASK-8 has a trace only. Failures are injected per side through
a fake `git` on `PATH` (call counter file, sleep, exit 128) and through the
kept `FAIL_STDERR_SPAWN` hook. The kept hook is thread-local and so reaches
only the calling thread. The slice makes it a process-wide one-shot static
matched on the git subcommand, so it can also fail the worker's trace side.
Assertions check evidence and the rendered
line, never elapsed time. **Must-fail** marks a test that must fail at
a89806c4 and pass after the slice, because it pins a P1.

| Case | Injection | Expected linkage | Expected line (core tokens) | Must-fail |
|---|---|---|---|---|
| Spawn failure | log reader spawn fails once (hook); TASK-8 | serial rerun, corroborated by trace | `shipped=true commits=0 files=1 on=origin/main` | no |
| Spawn failure + slow rerun | grep reader spawn fails once (hook); 2nd `log` sleeps past the deadline; TASK-7 | history floor | `shipped=true commit=… commits=1 files=unknown reason=scan-timeout` | **yes** (P1-B) |
| Trace side times out | grep sleeps; TASK-7 | history floor (= main) | `shipped=true commit=… commits=1 files=unknown reason=scan-timeout on=origin/main` | no |
| History side times out | log sleeps, grep finishes; TASK-7 | trace floor (Q2) | `shipped=true commits=unknown files=1 reason=scan-timeout` | no |
| Read error | first `grep` exits 128; TASK-8 | rejected, serial rerun is clean | `shipped=true commits=0 files=1 on=origin/main` | **yes** (P1-A) |
| Read error, persistent | every `grep` exits 128; TASK-8 | serial not clean, so not `false` | `shipped=unknown … reason=scan-timeout` | **yes** |
| Both succeed | FIFO forces overlap; the remote advances after the pin | accepted at the pin | `shipped=true commit=… commits=1 files=1 on=origin/main` | no (fails on main) |
| Both time out | both sleep | no floor; the rerun times out at once | `shipped=unknown commits=0 files=unknown reason=scan-timeout checked=origin/main` and no git spawn after the deadline | no |

## 5. The code slice that follows

Start fresh from `main`, not from the kept branch. Most of the kept branch's
`shipped_linkage.rs` change (`read_parallel`, with acceptance spread across
`?`, a `match` and `unwrap_or_else`) is the structure that caused both P1s.
Carry over two things only: the `bounded_process.rs` reader-spawn hunk
(stop and reap, no panic, `FAIL_STDERR_SPAWN`), verbatim, and the
fixture helpers. Estimated changed lines: `shipped_linkage.rs` ~130
(classification, pin, `accept_overlap`, floor, extracted serial body, one
renderer token); `bounded_process.rs` ~50; `tests/bug_1993_show_deadline_tests.rs`
~120. That is about 300 in total. No file under `aida-cli-lib/src/gate/`. The
slice is `Refs BUG-2402`; budgets, config and BUG-1801's no-wait rule stay
untouched.

## 6. Open questions for the advisor

1. Is the floor the one allowed exception to "no partial result carried
   over"? The two clauses of the ruling conflict without it. With a shared
   deadline, a trace-side timeout leaves the fallback no time, so pure discard
   would turn main's `shipped=true files=unknown` into `unknown`.
2. History timeout with a clean trace hit: this note gives `shipped=true
   commits=unknown` (a new token, which is an upgrade over main). Main gives
   `shipped=unknown`, as the r1 deferred finding expected. Which one?
3. Should the `unknown` (not `false`) rule after a rejected overlap also
   apply to the serial-only callers on main, the completion warning and the
   mandate check? This note recommends no: a separate slice.
4. When one side fails, should the slice kill the surviving side right away
   to save budget, or join it, as this note proposes (simpler, bounded by the
   deadline)?
5. Please confirm the P1-A and P1-B mechanisms reconstructed in section 3,
   or attach the r2 finding text.
6. Is "must-fail = fails at a89806c4" the meaning you intended?
