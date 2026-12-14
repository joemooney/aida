# STORY-3537 sketch: a store-backed host halt every launcher checks before each launch

Status: design sketch for advisor signoff. No code. Cited against main at
`63204bdfbe1`. Earlier attempt: PR #5234 (closed), branch
`story-home-909-s1-host-halt` at `f70625e1607`. Its review findings are inputs here.

## 0. The one idea

Put the check where every agent process is born, not in each launcher.
`launch::spawn_agent` (`aida-cli-lib/src/launch/spawn.rs:32`) is "the constructor
for agent child processes". An existing ratchet already fails a new vendor child
built outside it (`tests/story_2326_launch_ratchet_tests.rs:381`, ledger at `:36`).
So one call in `spawn_agent`, plus the few ledgered legacy sites, covers every
in-process launch. Every external launcher (autoland, the filler, lane-run.sh,
review-watch, dispatch, `aida land run`) ends in an `aida` child that reaches the
same constructor. The incident's lane would have been refused there.

Launchers of `aida queue work` children also check early, for a clean refusal
that consumes no claim or round. The constructor check is the guarantee.

## 1. The halt record

**Where.** In the shared store, under `coordination/`, next to the drain and solo
locks (`aida-cli-lib/src/coordination.rs:2206-2239`):

- `coordination/host-halts/<host>.toml`: one file per halted host.
- `coordination/host-halt-fleet.toml`: the fleet (`--all`) halt. It is a fixed
  name outside the per-host directory, so a host named `all` cannot collide
  (round-1 finding 12).

Why `coordination/`: it is the existing shared, committed and pushed area for
"who may run", and its leases are already TOML. The loops drain's
`.aida/admission-owner` (`admission_drain.rs:90`) is host-local. A new top-level
area costs more: the store transport sanitizer lists every allowed path
(`aida-core/src/transport_sanitization.rs:94-133`). The earlier branch never
registered its path there; this sketch does.

**Fields** (TOML, `deny_unknown_fields`, at most 4 KiB):

| field | meaning |
|---|---|
| `version` | `1` |
| `scope` | `"host"` or `"fleet"` |
| `host` | lowercased hostname; must equal the file stem; absent for fleet |
| `actor` | the validated principal from `control_actor` (section 4) |
| `reason` | non-empty, at most 512 bytes, no control characters |
| `started_at` | RFC 3339 UTC |
| `review_by` | optional RFC 3339 UTC, after `started_at` (the `--for` value) |

**Read path.** `host_halt::refuse_launch(project_root)` does two bounded file
reads in the store worktree: no Git, lock or network, so it is cheap per launch.

1. Resolve the store with `locate_distributed_store_from`
   (`aida-core/src/store_locate.rs:351`). A project with no configured store has
   no halt gate. A configured store that is missing or not a directory: halted.
2. Take this host's name from the OS (`sysinfo`), lowercased and validated, never
   from the `AIDA_HOST_OVERRIDE` test hook (`coordination.rs:1164`, round-1
   finding 5). Tests use a `cfg(test)` seam. An empty or invalid name: halted.
3. Open both directories by handle without following links, then read each
   record relative to its handle (`O_NOFOLLOW | O_NONBLOCK`, regular file only).
   No directory can be swapped between check and open (round-3 finding 5).
4. Only `ENOENT` for the record itself, inside a verified directory, means
   clear. Anything else is halted: a link, FIFO, oversize file, bad TOML, an
   unknown field, or a `host` that differs from the file stem.

The error is a typed `HostHalted` with the message
`host dell1 halted by <actor> since <started_at>: <reason>; resume with
'aida host resume dell1'` (or `--all`). An unreadable record says
`host halt state unreadable at <path>: <error>; launches refused`.

## 2. Every launch entry point

One shared function: `aida_cli_lib::host_halt::refuse_launch(root: &Path) -> Result<()>`.
Every row below calls it.

| # | entry point | where the check goes (main) |
|---|---|---|
| A | **the constructor** `launch::spawn_agent` | first statement of `spawn.rs:32`, before any containment or mailbox side effect. `LaunchContext::host_main()` gives the root. This covers every converted queue-work arm (`queue_cmd/work.rs:7404-7900`; row B covers the rest), the standalone reviewer (`work.rs:8476`, `:8631` → `session/headless.rs:518`, `:1910`), `aida agent new` (`agent_launch.rs:7178`, `:8026`), dispatch's implementer lane (`dispatch.rs:2672`), interactive launches (`session/interactive.rs:773` ff.), compete (`compete_cmd.rs:1167`), zen drive (`zen_drive_root.rs:670`) and the phase driver (`phase_driver.rs:2594`, `phase_driver_trait.rs:4598`). |
| B | legacy vendor sites still in the 2326 ledger | inside each constructing function, right before its `spawn`/`exec`: `session/headless.rs` Codex exec/resume (ledger row, 14 markers), `agent_codex_background.rs:1188`, the `phase_driver*.rs` control children, the `agent_launch.rs` Codex finalize path. The ratchet (section 3) makes the list exact. |
| C | `aida queue work` early check | beside the existing vendor-outage refusal (`work.rs:5475`), before any lease, worktree or claim. Exits with a new halt exit code and leaves no lease, like the disk deferral (`lane_disk_deferral.rs:20`, exit 36). |
| D | `aida queue work` standalone reviewer recheck | beside `vendor_outage::refuse_launch` at `work.rs:8436`, before the verdict is cleared, so a refusal keeps the prior verdict. |
| E | `scripts/lane-run.sh` | after the freshness block (`lane-run.sh:22`), before both `exec` lines (`:28`, `:30`): `aida host status --check`. Exit 0 continues. Every other exit refuses, including exit 2 from a binary that predates the command (round-1 finding 3). |
| F | the autoland script | not in this repo (`~/bin/aida-autoland.sh` on dell1). It launches through lane-run.sh or `aida queue work`, so E or A refuses it. The script's own loop should call `aida host status --check` before each launch. That is an operator change, listed in the PR body, not code here. |
| G | review-watch dispatch | inside the pre-spawn preflight closure, beside `pause::check_launch(&store)` (`review_watch.rs:3073`). A refusal cancels the hub admission there (`:3075-3086`) before the `queue work` child at `:3108`. The launch-reservation dispatcher spawn at `:5315` gets the same check. |
| H | the advisor loops worker | the supervisor's respawn gate, beside the drain check at `advisor_loop_service.rs:1280`: a halted host does not respawn controllers. An unreadable record refuses the respawn, like the drain. |
| I | the filler | not in this repo. It runs `aida queue work` (`docs/cli/06-roles-sessions.md:256`), so C and A refuse it. |
| J | other reviewer launchers | `aida dispatch` review verb, before `Command::new(aida_bin)` at `dispatch.rs:2393`; dispatch worker spawn, before `dispatch.rs:1184`; Codex lane, before `dispatch.rs:3054`. A refusal records the request as skipped with the halt text. |
| K | `aida land run` | `Live::start` (`land_run.rs:799`), before `.spawn()` at `:826`. It starts reviewers (`:1108`) and rework lanes (`:1155`) and says autoland should be stopped while it runs (`:1375`). |

"Immediately before" means after the last fallible preparation and with no
blocking wait between the check and the spawn. Row A meets that for every
in-process arm. It is also inside each caller's rollback scope: a refused launch
looks like a failed spawn, so `launch_refused_before_agent` (`work.rs:8119`) and
the BUG-2428 rollback still run. That answers round-3 findings 3 and 4. The
check now re-resolves nothing after a `chdir`. It reads the root from the launch
context that the spawn itself uses.

Child exit handling: rows G, J and K must treat the halt exit code as "halted,
not failed". It must not count a review round, shelve a spec or mark a red head.
Today any non-zero exit is a failure (`review_watch.rs:3130-3137`).

## 3. The ratchet (AC4)

New test file `tests/story_3537_host_halt_ratchet_tests.rs`, token scanning in
the style of the 2326 ratchet. It reuses that file's scanner (`markers`,
`production`).

1. **Constructor.** `spawn_agent`'s body must call `host_halt::refuse_launch`
   before any other statement. Mutant tests cover a removed call, a call after a
   return and a call in a comment.
2. **Legacy vendor sites.** For each 2326 `LEDGER` row whose reason is not
   "not a vendor child", a `HALT_SITES` table names the functions in that file
   that construct a vendor child. Each named function must call
   `refuse_launch`. A file's marker count rising without a new `HALT_SITES` row
   fails. As the 2326 ledger shrinks, rows move into the constructor and drop
   out.
3. **`aida` re-launchers.** Scan production Rust for argv spellings that start
   another launcher: `"queue", "work"` and `"queue".into(), "work".into()`,
   `"dispatch", "run"`, `"agent", "new"`, `"review", "watch"` with
   `--launch-reservation`. Each enclosing function must be listed in
   `RELAUNCH_SITES` with its check. A new spelling outside the table fails.
4. **Scripts.** Scan `scripts/**/*.sh` and `aida-core/templates/**/*.sh` for
   `aida queue work`. Each must be preceded in the same file by
   `aida host status --check` with a refusal on non-zero.

Out-of-repo launchers (F, I) cannot be ratcheted. They are covered by A and C.

## 4. Expiry and authority (AC5)

**Expiry, per the brief.** `review_by` is a reminder, not a resume. After it
passes, launches stay refused. Every refusal, `aida host status`, whoami, doctor
and the status line add `EXPIRED <time> ago; still halted until 'aida host resume
<host>'`. Only an explicit resume clears it. This reverses the advisor's
2026-12-05 sketch note (comment 0: "an expired halt resumes launches"). The brief
says it wins, so this sketch follows it. Question Q1 asks the advisor to confirm.

**Who.** Halt and resume both call the existing `control_actor`
(`review_watch_pause.rs:266`), under the store write lock, as the loops drain does
(`admission_drain.rs:291`, `:301`): an advisor grant, or a human operator at an
interactive terminal outside any agent session. Any other managed seat is
refused and writes nothing. No new grant kind; `actor` is its returned string.

**Write path** (S2). All steps run under `with_store_write_lock`
(`aida-core/src/db/store_lock.rs:671`). The store must be a Git root; a failed
`probe_git_repo` is an error, not "local only" (round-3 finding 1). Staging uses
`git_ops::add` and `commit_paths` (`git_ops.rs:1537`, `:1650`). The push uses a
CAS retry like `acquire_lock_claim` (`coordination.rs:2301`).
- Halt writes the file atomically (temporary file, then rename), then commits
  and pushes. If the commit or push fails, the file stays, so this host stays
  halted, and the command exits non-zero saying peers have not seen it.
- Resume commits the index removal first and unlinks the file only after that
  succeeds. A failed commit restores the index and leaves the host halted
  (round-3 finding 2). A failed unlink after the commit also stays halted; a
  retry finishes it.

## 5. Surfaces (AC3)

All three call one reader, `host_halt::status(root) -> HaltView`. It is the same
read as `refuse_launch`, so they cannot disagree with admission (round-3 finding 8).

- `aida whoami`: one line `HALTED: <message>` in `whoami_view::collect_with`
  (`whoami_view.rs:193`), next to the goal line (`:259`).
- `aida doctor`: a `host-halt` category registered beside disk headroom
  (`doctor_cmd.rs:911`). It fails while halted or unreadable and names resume.
  It adds the expiry warning.
- Seat status line: a `halt_statusline_segment` beside
  `primary_checkout_drift_statusline_segment` (`statusline_cmd.rs:614`, used at
  `:439`), for example `HALT dell1`. It is two small file reads and no Git.
- `aida host status` lists both records, and `--check` exits 0 only when clear.

## 6. Must-fail tests, per entry point

Each uses a temporary store with a real record and a fake vendor or `aida` stub.

| entry | test | red when the check is removed because |
|---|---|---|
| A | `host_halt_spawn_agent_refuses_when_halted` | `spawn_agent` returns a `Command`; the test expects `HostHalted` |
| A via C | `host_halt_queue_work_spawns_no_vendor_while_halted` (pickup fixture, fake vendor exits 47) | the vendor runs and exits 47; the lease is left |
| A | `host_halt_written_after_setup_still_refuses` (record written by the setup hook after C passed) | same: only A stops it |
| B | ratchet rule 2, plus one behavioral Codex resume test | the ratchet names the function; the stub records a spawn |
| C/D | `host_halt_reviewer_keeps_prior_verdict` | the verdict file is cleared |
| E | `tests/test_lane_run.py::test_halted_host_refuses` and `::test_old_binary_refuses` | the stub logs a `queue work` call |
| G | `host_halt_review_watch_cancels_admission` (program `/nonexistent`, as `review_watch_service.rs:458`) | the admission goes to Running, and the spawn error replaces the halt error |
| G | `host_halt_child_exit_is_not_a_failed_round` | the round counter rises |
| H | `host_halt_loops_supervisor_does_not_respawn` | the supervisor returns a spawned child |
| J | `host_halt_dispatch_review_is_skipped` | the outcome is a failed run, not a skip |
| K | `host_halt_land_run_starts_no_lane` | `Live::start` returns a child |
| AC5 | `host_halt_unreadable_record_refuses` (link, FIFO, directory, bad TOML, wrong host, linked parent) and `host_halt_expired_still_refuses` | the gate returns clear |
| auth | `host_halt_cli_dispatch_refuses_managed_caller` through the real `run` handler | the record is written |

## 7. Slices

At most 3, each about 300 changed lines or fewer, Refs-only until S3. No file
under `aida-cli-lib/src/gate/` changes in any slice. `control_actor` lives in
`review_watch_pause.rs` and only reads `gate::seat_authority`.

**S1, the gate (about 290).** `host_halt.rs`: record type, the fail-closed reader,
`refuse_launch`, `status`. Calls at rows A, B, C and D. Register the two paths in
`transport_sanitization.rs`. Ratchet rules 1 and 2. Tests: the A, B, C/D and AC5
rows. With no writer, tests use fixture records. An absent record is clear, so
S1 changes nothing for anyone until S2 ships.

**S2, the control (about 300 hand-written lines, plus the generated help golden).**
`host_halt_args.rs` and the module-registered `aida host halt|resume|status
[--check]`. Authority, the locked write path and push. `lane-run.sh` row E.
`scripts/store-writers.toml` rows, the JSON audit rows
(`docs/internal/cli-format-json-audit.md`) and the command-registry identity
fixture (`story_1728_command_registry_tests.rs:750-798`, round-3 finding 7). Tests:
auth, E, and the resume-ordering failure test.

**S3, launchers and surfaces (about 300).** Rows G, H, J and K, and halt-exit
handling in G, J and K. Ratchet rules 3 and 4. whoami, doctor and the status
line. Tests: the G, H, J and K rows, plus a surface test that the three views
and `--check` agree on clear, halted, expired and unreadable states.

**Env and config.** No new env read, so no 2326 disposition; the gate does not
read `AIDA_HOST_OVERRIDE`. No new config key; the store comes from the existing
`store_path` location read (`scripts/config-trust.toml:562`). New exit code: 38
(unused on main).

## 8. Rejected alternatives

- **A check in each launcher only** (PR #5234). It needed rechecks after `chdir`
  and after preparation, and still missed arms. The constructor is already guarded.
- **A host-local file.** It cannot halt a host from elsewhere and is not shared (AC1).
- **Extending the loops drain.** Host-local, expires by design
  (`admission_drain.rs:27`), and only withholds loop claims.
- **A network fetch on every launch.** Launches would depend on the network. See Q3.
- **Stopping timers.** The incident shows an in-flight run outlives its timer.

## 9. Open questions for the advisor

- **Q1. Expiry.** The brief says an expired halt stays halted until resume.
  Comment 0 says it resumes with a notice. This sketch follows the brief. Please
  confirm, since the two rulings conflict.
- **Q2. Authority.** Should fleet resume (`--all`) be human-operator only, with
  advisors limited to host halts and fleet halt? This sketch allows both via
  `control_actor`.
- **Q3. Cross-host freshness.** The check reads the local store worktree, so a
  halt issued on the iMac binds dell1 only after dell1's store updates. I did not
  establish each launcher's store refresh rate. Recommend: accept sync latency
  (halt from the target host in an incident); later, G, H and K pull each tick.
- **Q4. Directory handles.** Are Linux-only `openat` reads acceptable, refusing
  (fail closed) on other platforms?
- **Q7. Seats.** Contained seats and private clones must resolve the same store
  as the primary, or every launch from them refuses. S1 tests must cover both.
- **Q5. Size.** Does the generated help golden count toward S2's 300-line cap?
  PR #5234's golden alone was 249 lines.
- **Q6. Out-of-repo launchers.** Should autoland and the filler move into the
  repo (for example under `scripts/`) so ratchet rule 4 covers them?
