# A sketch for one owner of a caught hangup in rotating launches
<!-- trace:TASK-4361 | ai:codex -->

Read at origin/main `21cc2282ce0c91d79b521f33a6b2746150397bfd`.

Start with the native rotating Codex child wait. Reuse the existing Refs commit path to save work when a terminal closes during that wait.
Keep TASK-4361 open for the gaps around the wait. The files survive today. Saving them during an active session is worth a small slice with a bounded signal path.

## 1. What happens today

This table covers foreground native Codex implementers with a spec. Rows marked both run in each generation.
Default means SIGHUP ends the launcher there, before the pending commit, and the launcher does no SIGHUP forwarding to the child.
The terminal may independently signal its foreground group. The version and seat probes start separate groups.
Inherited SIG_IGN survives. Without rotation, the guard already covers launch through the exit step (`aida-cli-lib/src/agent_launch.rs:7574`).
Limits below apply to the named wait. Surrounding I/O can run beyond a lock or polling budget.

| Generation | Step in order | Limit | SIGHUP today |
| --- | --- | --- | --- |
| 1 | `run_tracked_agent_after_spawn` skips the guard and enters `run_rotating_agent` (`aida-cli-lib/src/agent_launch.rs:7559`, `aida-cli-lib/src/agent_launch.rs:7730`). | none | Default. |
| 1 | `RotationRun::bind_for_role` maintains allocation records, writes and locks the run file, releases its unbound reservation, and binds the relay (`aida-cli-lib/src/agent_rotation.rs:1016`). | none end to end. New run-file flock has no deadline. Namespace attempts have a 250 ms lock budget (`aida-cli-lib/src/agent_handle.rs:262`). | Default, including on contention or refusal. |
| 1, leased | `stamp_lease_active_pid_at` captures the holder. `fold::may_end` reads ownership before the lock. Worktree root discovery can run and wait for Git (`aida-cli-lib/src/session/lease_lock.rs:162`, `aida-cli-lib/src/queue_cmd/fold.rs:163`, `aida-cli-lib/src/queue_cmd/fold.rs:113`, `aida-cli-lib/src/worktree_gc.rs:1076`). | none on this path | Default. |
| 1, leased | `stamp_lease_holder_at` waits on the lease writer lock, validates and atomically stamps PID and holder data. It can end a fold and record ownership and authorship (`aida-cli-lib/src/session/lease_lock.rs:37`, `aida-cli-lib/src/session/lease_lock.rs:172`, `aida-cli-lib/src/session/lease_lock.rs:245`). | none. Polling can turn into blocking flock. | Default. |
| Both | `RotationRun::bind_child` maintains allocation records and writes the relay's generation binding. A refusal can write a blocked terminal record (`aida-cli-lib/src/agent_rotation.rs:1060`, `aida-cli-lib/src/agent_rotation.rs:1079`, `aida-cli-lib/src/agent_launch.rs:7787`). | 250 ms per namespace lock attempt. No end-to-end limit, including allocation retry. | Default, on successful and refused binds. |
| Both | `run_agent_generation_with_io` builds the command and invokes the vendor version probe (`aida-cli-lib/src/agent_launch.rs:8058`, `aida-cli-lib/src/agent_launch.rs:8151`, `aida-cli-lib/src/agent_launch.rs:7038`). | 2 s probe budget. Spawn retries and final reap have no whole-operation deadline. | Default. A started probe can outlive the launcher. |
| 1 | `prepare_generation` clears the old declaration and writes a new lease-bound publication stamp when applicable (`aida-cli-lib/src/native_publication.rs:123`, `aida-cli-lib/src/native_publication.rs:148`). Later generations keep that binding. | none | Default. |
| Both | `issue_launch_child_with_delegation` validates the parent and requested delegation. `issue_child_from_with_delegation` installs the key if available and writes the child grant (`aida-cli-lib/src/agent_launch.rs:8245`, `aida-cli-lib/src/gate/seat_authority.rs:2988`, `aida-cli-lib/src/gate/seat_authority.rs:3323`, `aida-cli-lib/src/gate/seat_authority.rs:3351`, `aida-cli-lib/src/gate/seat_authority.rs:3394`). | none end to end | Default. A key write can precede termination without a grant record. |
| Both | `finalize_codex` calls the requested-seat preflight for the granted launch. `bounded_status` starts and waits for the probe (`aida-cli-lib/src/agent_launch.rs:8296`, `aida-cli-lib/src/vendors/profile.rs:222`, `aida-cli-lib/src/codex_tool_env.rs:389`, `aida-cli-lib/src/codex_tool_env.rs:530`). Ordinary preparation or spawn failure can revoke through `IssuedLaunchGrant::drop` (`aida-cli-lib/src/agent_launch.rs:4581`). | 10 s preflight poll after spawn. No deadline for spawn, final reap, or whole rollback. | Default. No unwind-driven rollback on default termination. A probe can outlive the launcher. |
| Both | Start the interactive vendor with `spawn_retrying_etxtbsy`. Disarm grant rollback, run the first-spawn receipt callback once, and record the worker as a lease author (`aida-cli-lib/src/agent_launch.rs:8343`, `aida-cli-lib/src/agent_launch.rs:8371`, `aida-cli-lib/src/agent_launch.rs:3736`, `aida-cli-lib/src/gate/review_authority.rs:1270`). | At most five 50 ms retry sleeps (`aida-term/src/process_retry.rs:25`). No spawn or bookkeeping deadline. | Default. |
| Both | Start the INT/TERM forwarder and turn monitor. Register the child and optionally stamp mail wake before waiting (`aida-cli-lib/src/agent_registry_root.rs:1114`, `aida-cli-lib/src/agent_rotation.rs:718`, `aida-cli-lib/src/agent_launch.rs:8436`, `aida-cli-lib/src/agent_launch.rs:8621`). | 10 s per registry and mail-wake lock (`aida-cli-lib/src/agent_registry.rs:1513`, `aida-cli-lib/src/agent_registry.rs:243`). No whole-operation deadline. | Default. The forwarder does not handle SIGHUP. |
| Both | Optionally start the mail-wake watcher. `hangup::wait` polls the owned child. The guard is absent so the 10 s escalation intervals never start on SIGHUP (`aida-cli-lib/src/agent_launch.rs:8510`, `aida-cli-lib/src/agent_launch.rs:8531`, `aida-cli-lib/src/hangup.rs:92`). | none | Default. |
| Both | Stop the monitor and join it. Stop forwarding, restore the terminal, mark the registry row ended, and remove the first generation's context file if present (`aida-cli-lib/src/agent_rotation.rs:849`, `aida-cli-lib/src/agent_launch.rs:8535`, `aida-cli-lib/src/agent_launch.rs:8544`, `aida-cli-lib/src/agent_launch.rs:8568`, `aida-cli-lib/src/agent_launch.rs:8589`). | none end to end. Registry retirement has a 10 s namespace-lock budget (`aida-cli-lib/src/agent_registry.rs:2082`, `aida-cli-lib/src/agent_handle.rs:273`). | Default. |
| After either | Read the handoff and decide whether to relaunch. If stopping, write the relay end and remove its run lock on drop (`aida-cli-lib/src/agent_launch.rs:7870`, `aida-cli-lib/src/agent_launch.rs:7900`, `aida-cli-lib/src/agent_rotation.rs:1092`, `aida-cli-lib/src/agent_rotation.rs:1106`). | none end to end. Terminal write has a 250 ms namespace-lock budget. | Default. |
| Between | `relaunch_gate` waits for a usable parent, counts down, then rechecks the grant. Hold polls may send mail and write delivery markers. A later issuance refusal for parent expiry can enter this gate again (`aida-cli-lib/src/agent_launch.rs:7941`, `aida-cli-lib/src/relay_grant.rs:252`, `aida-cli-lib/src/relay_grant.rs:515`, `aida-cli-lib/src/relay_grant.rs:293`, `aida-cli-lib/src/agent_launch.rs:7838`). | none for the hold. Five 1 s ticks between held checks. Countdown defaults to 5 s (`aida-cli-lib/src/agent_rotation.rs:106`, `aida-cli-lib/src/agent_rotation.rs:943`). | Default. The stop flag handles INT/TERM only (`aida-cli-lib/src/agent_rotation.rs:974`). |
| Between | On proceed, recheck the lease owner, update the handoff data and seed the next generation, then loop back to child bind. An operator stop instead ends the relay and releases lease files before exit 130 (`aida-cli-lib/src/agent_launch.rs:7903`, `aida-cli-lib/src/ownership/reader.rs:648`, `aida-cli-lib/src/agent_launch.rs:7971`, `aida-cli-lib/src/agent_launch.rs:7602`). | none end to end | Default. |
| Final exit | `exit_step::run` installs forwarding and starts its watcher. `post_exit_commit_reported` can start the seat's sandboxed Git preflight and commit after veto and declaration checks. The launcher waits for watcher startup and joins it at the end, restores signal handling and re-raises the selected signal (`aida-cli-lib/src/agent_launch.rs:7625`, `aida-cli-lib/src/exit_step.rs:12`, `aida-cli-lib/src/exit_step.rs:108`, `aida-cli-lib/src/ship_from_seat.rs:504`, `aida-cli-lib/src/ship_from_seat.rs:680`). | none without a signal. After a caught signal, 300 s to start killing new descendants and another 10 s before re-raise, subject to watcher setup and cleanup. | Default before forwarding is installed. Then the watcher gives the commit a grace period from the signal and ends the launcher by signal. Inherited SIG_IGN stays ignored. |

## 2. Can the guard be installed later?

Yes for generation 1. Keep the inherited action through relay bind, the lease stamp, the version probe, publication preparation, grant issuance, preflight and vendor spawn.
In the first slice, arm at the entry to `hangup::wait` in the native child branch (`aida-cli-lib/src/agent_launch.rs:8524`).
At this point the launcher owns the child and registration has returned. A hangup between spawn and wait still behaves as on main.
To cover that interval later, arm immediately after successful native spawn and receipt disarm, before worker authorship and registration (`aida-cli-lib/src/agent_launch.rs:8371`).
That move needs a bounded path through bookkeeping or supervision that can act while it waits.

Between generations, the default action leaves the last child's changes uncommitted. The countdown is after the child ends and the one commit step is after rotation returns.
For gap coverage, extend the same guard out of the wait and keep it through teardown, the gate, the next generation's preparation and the final handoff to the exit step.
Dropping it during later setup would reintroduce the missed commit there. The first slice deliberately retains main's behavior in that gap.

## 3. One owner of the state

Use `hangup::Guard` (`aida-cli-lib/src/hangup.rs:39`) as the sole owner and interpreter of the signal latch for this launch.
The existing signal handler records SIGHUP and redirects terminal output. The owner distinguishes hangup from the operator's INT/TERM outcome and ordinary errors.
A caught hangup is terminal for launch. Send it only to the owned, unreaped child, reap it, and enter the existing commit step with a non-clean outcome.
The exit step consumes the guard. It uses the existing publication rules and re-raises SIGHUP.

In the wait-only slice the owner has only child wait and return to arbitrate. When expanding coverage, put effectful rotation steps behind its private execution boundary.
Have the owner execute a closed set of operations. Only their adapters can spawn, bind, stamp or issue. Give planning code data and give typed results back.
Require an explicit operation and a bounded or cancellable adapter for each new guarded effect. Keep raw spawn and write APIs out of the guarded driver and audit the adapters.
Admission checks run inside retry and lock paths at the effect boundary. Every result, including refusal, returns to the owner for the same terminal decision.
Cancellation wins before admission. A write already admitted may finish within its bound. It grants no permission to take another step.
One helper called at each current site still lets a new site forget it. That is how the three closed rounds missed effects. Prefer the owner with a closed execution boundary.

## 4. The steps without a time limit

- **Relay bind.** First run and child binds precede the guard. With later gap coverage, keep the namespace polling budget and make later child binds cancellable through allocation maintenance and lock acquisition. Recheck after acquiring the lock and before writing. Apply the terminal decision whether a contended bind succeeds or refuses. The new run-file flock is only in first setup.
- **Lease stamp.** The supervisor stamp is once, after the first relay bind and before the guard. Leave the atomic update and normal error path alone. If startup salvage is ever proposed, the owner must reject a caught signal after the bind, before starting the stamp, and again before the locked write. An admitted atomic update may finish.
- **Git from `fold::may_end`.** It goes through `ownership` to `main_worktree_root_from`. The fallback Git call has no deadline here (`aida-cli-lib/src/worktree_gc.rs:1103`, `aida-cli-lib/src/forge_lookup.rs:96`). It precedes the guard. For any future guarded use, pass an explicit deadline to a runner that can kill and reap its child. Treat cancellation as a terminal outcome, never as an ownership fallback.
- **Startup lease wait.** Before the guard, default SIGHUP ends the launcher even with the real lease lock held. Under a future early guard, `SA_RESTART` (`aida-cli-lib/src/hangup.rs:61`) makes blocking flock unsuitable for cancellation. Use nonblocking polls with the owner's cancellation and a deadline, including a check on successful acquisition. Preserve the existing unstopped behavior.

## 5. Grant issuance

The first slice catches no hangup during issuance. Both generations issue before that slice arms the guard. It needs no authority code changes.
With continuous gap coverage, later issuance does meet caught hangups. Put admission in `issue_child_from_with_delegation`, after parent, roster, delegation and process binding validation, just before key installation at the line in §1.
A hangup before admission writes neither key nor grant. If it arrives after admission, finish the existing issuance attempt, including its refusal behavior, and forbid preflight or vendor spawn.
A key and a grant are separate writes. Admission gives no atomicity across them. Keep the permitted issuance finish bounded before extending coverage there.
On cancellation after issuance, let the grant expire with its existing binding. Route that outcome past the launch rollback destructor. Ordinary failure keeps today's cleanup.
Any authority patch needs clean independent review.

## 6. The two deferred items

**d5224139.** Keep this residual for later generations. A child between fork and exec holds its own copy of the latch.
A later signal in the parent cannot change that copy. Admission in the parent can stop an observed hangup before spawn. It cannot guarantee no exec after fork.
Once a child exists, the parent supervises and reaps it. Stronger guarantees need a separate parent-child handshake.

**c76b3a53.** Keep this residual for early startup salvage. The design arms after generation-1 publication preparation, so the retained declaration from a previous launch is cleared first.
The slice gives no early startup commit guarantee for a reused seat. Keep the production veto and stale-binding refusal (`aida-cli-lib/src/native_publication.rs:377`, `aida-cli-lib/src/ship_from_seat.rs:521`).

## Test matrix

Use an explicit rendezvous at each signal site and an outer watchdog. Check exact generation and probe counts, seat contents, commit trailers and signal exit.
Exercise the existing non-rotating path as a control. Use a recorded clone for a production post-exit check because the kept fixture substitutes a direct Git commit.

| Setup | When SIGHUP comes | Expected result | Mutation that must fail |
| --- | --- | --- | --- |
| Rotating native child, dirty seat, PTY | Close terminal during the child wait | First slice. Reap child, save work through post-exit with Refs even if child exits zero, end launcher by SIGHUP. No next generation. | Skip arming in the wait or pass a clean outcome to the commit. |
| Child reaps as the wait scope ends | At guard restoration, with delivery forced while still armed | A caught SIGHUP enters the Refs exit step even though the child has already exited. | Read the latch only before restoring the disposition. |
| Child ignores initial signals | While waiting with the guard armed | First slice. Escalate on the existing intervals and reap only the owned child. | Remove SIGKILL escalation or bypass the owned-child check. |
| Inherited SIG_IGN (nohup) | While rotating child runs | Both keep running until released. Normal completion. | Override SIG_IGN. |
| Generation 1, real lease writer lock held, then a separate run paused in the version probe | Before the vendor starts | Default SIGHUP exit. Dirty files remain. A held startup lock is never stamped, and a paused version probe never leads to preflight, grant or vendor launch. Reap test helpers in the harness. | Arm the guard at rotation entry. |
| Fresh handoff, dirty seat | During generation-2 countdown | First slice keeps the default exit and dirty work. With gap coverage, exit by SIGHUP with a Refs commit and one generation. | First slice, leave the wait guard armed on a clean return. Gap slice, ignore hangup in countdown. |
| Fresh handoff, expired parent | During a grant hold | With gap coverage, exit without renewal, save Refs and start no second generation. | Remove hangup from hold polling. |
| Contended later bind, then separate runs at issuance and preflight | At bind success or refusal, before key install, and after admitted issuance during preflight | With gap coverage, save Refs. No version probe after cancelled bind, no key or grant before admitted issuance, and no vendor after cancelled preflight. An admitted grant can expire without rollback. | Bypass admission at each seam or turn a caught hangup into an ordinary bind error. |

## Smallest first slice

Cap implementation and fixtures at 200 changed hand-written lines. Arm only when waiting on an owned rotating native Codex implementer child.
A catch uses existing child escalation, then the same exit step with Refs. Include any caught-path teardown in the existing post-signal budget so a monitor join cannot strand the launcher.
On a clean wait restore the prior disposition before normal teardown. Treat a signal racing with restoration as either caught and committed or delivered under the restored action.
Prove the transition with a signal at reaping and at restoration. A latch read before dropping the guard is insufficient. Reuse the process-lifetime output sink across waits.
This covers AC1 and AC2 during the supervised wait and preserves AC3. Spawn-to-wait, startup, and inter-generation behavior stay as on main.
Reuse the rotating nohup fixture from `424a3e4bb54`. Reuse its countdown and expired-grant setups for later gap tests.
Use the held-lock case from `2328a9742e9` to prove default startup cancellation now. Reuse its cancellable lease wait only if a later startup slice earns early arming.
Keep INT/TERM, grant issuance, ordinary launch failures, vetoes and other launch paths as on main.

## Later slices

1. Prepare the private, typed execution boundary with main's signal disposition. Bound or cancel guarded-path bookkeeping, relay bind, notification, probes and writes. Preserve normal wait semantics. Review the issuance seam independently before using it.
2. Extend arming to immediately after the first successful spawn and carry it continuously through later preparation and the final exit step. Enable this only when the entire guarded path can stop, including error and retry paths. Add the gap mutations as part of that change.
3. Consider stronger fork-to-exec cancellation or startup salvage separately only if evidence warrants it. Neither is a safety dependency for the preceding slices.

## Open questions for the advisor

- Is wait-only coverage worth landing on its own? Sign a Refs slice if the PTY test reproduces the missed commit and the caught teardown fits the existing budget and line cap.
- Can the wait owner restore the inherited action without losing a signal already in flight on another thread? Require a synchronized signal handoff and a race fixture before landing.
- Where does a later generation count as started? Use admission to the fork attempt as the boundary. Keep d5224139 deferred and state the limit in the PR.
- Should startup salvage cover a reused dirty seat? Keep the default action there. Require a production recorded-clone test and preserve veto and binding checks before widening.
- Can later issuance and cleanup finish within a bound without changing authority semantics? Require contention evidence before arming the gap. Leave the wait-only slice in place if this remains unsettled.
