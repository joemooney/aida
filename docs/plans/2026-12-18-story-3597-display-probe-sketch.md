# A sketch for the display probe and the order of the paste checks

<!-- trace:STORY-3597 | ai:claude -->

Design for the operator's decision before any code. Read at `origin/main` `7f61f9ecb9b`. Line numbers are at that commit.

**Bottom line.** Claude Code 2.1.337 has no documented command that runs one shell command in its sandbox. The only way found to drive that sandbox without asking a model to run the command is a local stand-in for the API (point 2). The spike of 2026-12-18 ran a sandboxed command with the stand-in in print mode with hand-written settings. The network and credential conditions remain unresolved (see the last section). Until the later slices are signed, paste stays off by default (Joe's condition b) and production keeps passing a fixed `Unknown`.

## For the operator's decision

- A Yes would let people paste images in a contained seat. The seat's Claude process gets the display variables, while its sandboxed commands still cannot connect to the display.
- Each time, paste requires a current probe that a person started and that answered “blocked”. The facts that answer depends on must still match.
- Wayland, an interactive seat and settings made by the launcher are still untested.
- A No keeps paste off in contained seats. Uncontained seats keep what they have.
- The design has five more slices, estimated here at about 720 lines.

## 1. Is another order needed at all?

Main today: `build_generation_command` (`agent_launch.rs:8024`) calls `apply` only for posture "aida" with Claude's own sandbox (`:8041`). It passes a fixed `Probe::Unknown` (`:8049`). `apply` (`display_checks.rs:70`) returns at `:78` before any check or read.

- **(A) Keep main's order; the probe answer is cheap.** The probe never runs at launch. The launch reads one small cached answer (point 3). Only an answer of `Blocked` lets any other read run.
- **(B) Probe last, every earlier read bounded.** Every attended contained launch reads two settings files per root, the home `agents.toml`, and runs Git lookups under one shared five-second deadline, even when the answer is a miss.

**Recommendation: A.** S1b moved the probe last only because a live probe is expensive. With a cached answer that reason is gone. The reorder of S1b is dropped for good. One small change is allowed: the checks that read nothing (attended, `--settings` argv, edit deny, `DISPLAY`) may move before the cached read, so that headless lanes and `--bg` seats never touch the cache file. These checks are pure functions of argv and environment.

## 2. The probe

**What runs.** A hidden subcommand of aida, run as a sandboxed Bash command. It opens AF_UNIX stream sockets and tries:
- X11 by path: `/tmp/.X11-unix/X<n>` for the `:N` in `DISPLAY`;
- X11 by abstract name: `\0/tmp/.X11-unix/X<n>`;
- Wayland: `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`, or the absolute `WAYLAND_DISPLAY`.

It prints one JSON line: the errno of `socket()` and of each `connect()`.

**The answer.** `Blocked` only when `socket(AF_UNIX)` or every `connect()` fails with EPERM or EACCES, **and** the same probe run on the host, outside the sandbox, connects to at least the X11 target. That positive control shows the probe would have seen an open socket. Any connect that succeeds gives `Open`. Anything else (ENOENT, timeout, bad output, no display on the host) gives `Unknown`.

**How it reaches the sandbox without a model call.** aida starts the seat's own Claude binary with `-p --bare`, the exact `--settings` JSON and `--setting-sources project` that the seat gets. `ANTHROPIC_BASE_URL` points to a stand-in served by aida on loopback, with a dummy key. The stand-in answers the first request with one Bash tool call (the probe), reads the tool result from the second request and ends the turn. `--bare` skips hooks, so no project hook runs. The probe's output comes from the tool result, not from a model. If Claude Code changes its protocol, the probe fails and the answer is `Unknown`, so it fails closed. Q1 records where `--bare` was shown to keep the sandbox block.

**If this cannot be made to work.** The answer stays `Unknown`, paste stays off, and the story keeps only its other slices. The standalone sandbox runtime package is not used. It is a different copy from the one inside the Claude binary, so it would not show what the seat gets.

**Who starts it, and when.** Only a person starts the probe by running a host command (working name `aida agent display-probe`). It never runs inside a seat.

**Time limit.** 20 seconds for the whole probe, through `command_output_with_timeout_capped` (`bounded_process.rs:75`). The process group is killed at the limit, output is capped at 64 KiB, and the answer is `Unknown`.

**Showing it is the seat's sandbox.** The cache key (point 3) holds the binary's identity and the PROVISIONAL `sandbox` hash defined there. At launch, the check computes the same hash from the `--settings` document the seat really gets (`settings`, `display_checks.rs:139`). A cached answer counts only when both match. Both sides build the JSON with the same builder `contained_settings_json_with_boundary` (`session/containment.rs:1463`, sandbox object at `:1495`).

## 3. The cached answer

**Where.** One file under `~/.aida/state/display-probe/`, mode 0600, written by temp file and rename.

**Why a seat cannot write it.** Sandboxed Bash can write only its write roots. The Write and Edit tools are allowed only on the write roots (`write_allow_rules`, `contained_boundary.rs:95`). An attended person could still approve a write prompt. So the generated settings also deny the cache folder with `path_deny_rules` (`contained_boundary.rs:117`). The check then refuses unless (a) that deny is in the document and (b) the cache path is under no write root. Both are in-memory checks of the document, like `edit_deny_ok` (`display_checks.rs:224`). When the file is read, the open handle must be a regular file owned by this user and not writable by group or other. Hooks and the Claude process run on the host as the same user. They were outside this boundary from the start (design sketch of 2026-12-09).

**Key.** Resolved binary path plus device, inode, size and mtime from one `stat`. The `sandbox` hash below. `DISPLAY`, `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`. The kernel release (`uname`) and the boot id (`/proc/sys/kernel/random/boot_id`). The aida version.

**Sandbox hash (PROVISIONAL until the slice is signed).** Hash every field of `sandbox` except `filesystem.allowWrite`, `filesystem.denyWrite` and `network.allowedDomains`. An unknown field is a cache miss. The evidence is two hand-written settings in print mode with paths and domains changed together. Before signature, show the same answer with settings made by the launcher and in an attended seat.

**Expiry.** Any change of key, or 7 days after the probe ran. **Refresh.** Only when a person runs the host command. A launch never writes it.

## 4. Every read on the launch path

Rows 1-2 run after the in-memory checks. Rows 3-8 run only after a cached `Blocked`.

| # | Read | Time limit | Size limit | FIFO | Stalled filesystem | On expiry |
|---|---|---|---|---|---|---|
| 1 | cache file | helper thread, 250 ms | 64 KiB | not regular: `Unknown` at once | thread left blocked; launch goes on | `Unknown`, off |
| 2 | binary `stat`, `boot_id` | same thread | n/a | n/a | spawn execs the same binary anyway | `Unknown`, off |
| 3 | `<root>/.claude/settings{,.local}.json` (`display_checks.rs:208`) | helper thread, one 5 s budget for rows 3-8 | 1 MiB | O_NONBLOCK open, not regular: off | thread left blocked | off |
| 4 | `~/.aida/agents.toml` (`:264`) | same budget | 1 MiB | off at once | thread left blocked | off |
| 5 | `git symbolic-ref refs/remotes/origin/HEAD` (`trusted_config.rs:379`) | 5 s deadline, group kill | none today; 4 KiB | n/a | see below | off |
| 6 | `git show-ref` + `rev-parse` (`:399`, `:153`; up to 4 refs at `:389`) | same deadline | none today; 4 KiB | n/a | see below | off |
| 7 | `git show <sha>:.aida/config.toml` (`:449`) | same deadline | none today; 1 MiB | n/a | see below | off |
| 8 | `git ls-tree` fallback (`:480`) | same deadline | none today; 4 KiB | n/a | see below | off |

Files are read with `read_regular_file_result_with_limit` (`aida-core/src/seat_clone_detect.rs:40`): O_NOFOLLOW, O_NONBLOCK, a cap on the read.

**What the code can really enforce.** An ordinary `open` or `read` on a stalled filesystem cannot be cancelled from the same thread. The only limit the launch can enforce is to do the reads on a helper thread and stop waiting (`recv_timeout`). The helper thread then stays blocked. The process may also wait for it at exit. The Git deadline (`forge_lookup.rs:32`, `:110`) sends SIGKILL to the group. But `stop_child` then reaps the child (`bounded_process.rs:423`), and a child in uninterruptible sleep is not reaped until the filesystem answers. So the Git rows are also enforced only by the helper thread. The size limits are fully enforceable: `command_output_with_timeout_capped` stops reading at the cap and kills the group. Today the Git reads use `command_output_with_timeout_detail` with no cap (`bounded_process.rs:62`); they need a capped form of `deadline_output`.

## 5. Git environment

The existing builder is `repo_git` (`trusted_config.rs:122`). It sets `GIT_NO_REPLACE_OBJECTS` and removes `GIT_DIR`, `GIT_COMMON_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE`, `GIT_REPLACE_REF_BASE`, `GIT_GRAFT_FILE`. It keeps `GIT_CONFIG_GLOBAL` on purpose, for `safe.directory`. It is shared by every Git call in `trusted_config.rs` (lines 69, 83, 154, 320, 380, 400, 412, 455, 501). Through `local_trusted_default_branch_sha` and `read_trusted_config_toml_local` it serves landing policy, review gates, containment (`containment/mod.rs:401`, `launch/contained.rs:1068`), `claude_trust.rs:103` and more.

So `repo_git` does not change. A new `local_policy_git`, built on `repo_git` and used only by the paste setting read, adds:
- every name in `GIT_TRACES` (`trusted_config.rs:369`), plus `GIT_TRACE_PACKET`, `GIT_TRACE_PACKFILE`, `GIT_TRACE_CURL`, `GIT_TRACE_SHALLOW`, `GIT_TRACE_FSMONITOR`, set to `0`, as `probe_ref` does (`:322`). Setting `0` rather than removing also overrides a `trace2.*Target` in the user's Git config;
- removes `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT` and every `GIT_CONFIG_KEY_<n>` / `GIT_CONFIG_VALUE_<n>` present;
- sets `GIT_NO_LAZY_FETCH=1`, `GIT_ALLOW_PROTOCOL=` (empty), `GIT_TERMINAL_PROMPT=0`, `GIT_OPTIONAL_LOCKS=0`.

The ref lookup and the blob read both take it as an explicit argument. It replaces the inline `local_only` flag (`:449`). It does not use a thread-local switch as on the kept branch `story-3597-s1bpp`.

## 6. No new read before an existing refusal

Main refuses without reading in two places:
1. Not posture "aida", or not Claude's own sandbox (`agent_launch.rs:8041`). Unchanged; still first.
2. Any probe answer but `Blocked` (`display_checks.rs:78`). Until the last slice wires the cache, production still passes the fixed `Unknown`, so this stays first, unchanged. After that slice, the cache file is the probe. Its read is the only read before this refusal, and it comes after every check that reads nothing.

The checks that move ahead of it (attended, argv settings, edit deny, `DISPLAY`, cache-path deny) read nothing. `attended_contained_claude` and `attended_terminal` (`launch/context.rs:258`, `:279`) look only at argv and environment.

## Test matrix

ADR-76 strict-tier rows are marked **S**.

| # | Setup | Action | Expected | Mutation that must fail it | |
|---|---|---|---|---|---|
| T1 | contained attended, production wiring | `build_generation_command` | no display vars, no file or Git touched (injected reader counts 0) | read the cache before the in-memory checks | S |
| T2 | `--bg`, headless, lane, reviewer | same | cache reader never called | move the cache read first | S |
| T3 | cache missing, FIFO, symlink, oversized, other owner, mode 0664 | apply | `Unknown`, off, returns under 1 s | drop the fstat checks | S |
| T4 | cache reader blocks forever (injected) | apply | off within 250 ms + slack; command returned | wait without timeout | S |
| T5 | cache key: one field differs (binary, sandbox hash, display, boot) | apply | off | leave the field out of the key | S |
| T6 | cache path under a write root, or deny missing | apply | off | drop either check | S |
| T7 | cache says `Blocked`, all facts hold | apply | display vars on | none (positive control) | |
| T8 | `GIT_TRACE=/tmp/x`, `GIT_TRACE2_EVENT=/tmp/y`, `GIT_CONFIG_COUNT=1` with `core.fsmonitor` | paste read | no trace file; config ignored | use `repo_git` | S |
| T9 | config blob of 2 MiB | paste read | off | uncapped output | S |
| T10 | ref with a missing object, promisor remote that stalls | paste read | off, under budget | drop `GIT_NO_LAZY_FETCH` | S |
| T11 | probe: sandbox blocks AF_UNIX, host connects | `display-probe` | `Blocked` written | treat ENOENT as blocked | S |
| T12 | probe: host control cannot connect | same | `Unknown` | skip the control | S |
| T13 | probe: stand-in sees no tool result, or child exceeds 20 s | same | `Unknown`, group killed | no timeout | S |

## Slices (landing order)

Each slice keeps production on the fixed `Unknown` until slice 5, so none depends on a later one to be safe.

1. **Spike, docs only.** Try the stand-in on Joe's host and record what `--bare` does with `--settings`. Must-fail: none. If it fails, stop here.
2. **`local_policy_git` and capped Git output** (about 120 lines). T8-T10. Must-fail: swap back to `repo_git`; remove the cap.
3. **Helper-thread budget** for rows 3-8 inside `check` (about 150 lines). T4's pattern, with a blocked injected reader. Must-fail: wait unbounded.
4. **Probe command, stand-in and cache writer**, no launch change (about 250 lines). T11-T13. Must-fail: as listed.
5. **Cache reader and wiring**: in-memory checks, then the cache, then `check` (about 200 lines). T1-T7. Must-fail: as listed.
6. **The reason paste is off** goes to the launch record or a status command, never to stderr before the spawn. Separate brief.

## What Joe tests by hand (S2)

On the iMac (X11): run `aida agent display-probe`, then `aida agent new claude` in a terminal. Paste an image; it works. In the seat, ask for a Bash command that connects to `/tmp/.X11-unix/X1`; it is refused. Change the Claude binary (update) and launch again: paste is off until the probe is run again. Wayland stays untested unless a host has it.

## Questions for the advisor

1. Does `--bare` keep the `--settings` sandbox block and run Bash in the sandbox? Yes, on Claude Code 2.1.352 in print mode (`-p`) with hand-written settings.
2. Is a local API stand-in acceptable under Joe's condition b? Yes, a loopback stand-in is not a model call as long as nothing leaves the host. Use a dummy key and do not read or pass a real credential. The last section records what is still needed to show this condition holds.
3. 7 days as the maximum age, or less?
4. Who may start the probe? Only a person.
5. Is it acceptable that a stalled read leaves a blocked helper thread, which can delay the exit of aida after the seat ends?
6. Should `GIT_CONFIG_NOSYSTEM=1` and the removal of `GIT_EXEC_PATH` be added too? This sketch leaves them out to keep `safe.directory` and odd installs working.
7. Is `LaunchContext` `Send`, or must `check` copy what it needs onto the helper thread? Not checked.
8. Does the `sandbox` object carry per-seat paths? Yes, the launcher puts per-seat paths in `filesystem.denyWrite`. With Claude Code 2.1.352 in print mode (`-p`), two hand-written settings varied paths and domains together and gave the same answer. Point 3 states what the proposed key still needs before signature.

## Result of slice 1 (spike, 2026-12-18)

**The stand-in runs a sandboxed Bash command in print mode.** Claude Code 2.1.352 on the operator's Linux host (X11) ran with `-p`, `--setting-sources project`, hand-written settings, a dummy key and `ANTHROPIC_BASE_URL` pointing to a small server on loopback. The server answered the first request with one Bash tool call and ended the turn on the second. The probe's output came back in the tool result. Each run took about 1 second and two requests.

The probe tried four AF_UNIX targets: the X11 socket by path and by abstract name, and a test listener by path and by abstract name.

| Configuration | X11 path | X11 abstract | listener path | listener abstract |
|---|---|---|---|---|
| host, no Claude | connected | connected | connected | connected |
| four fixed fields | socket EPERM | socket EPERM | socket EPERM | socket EPERM |
| plus paths A, one domain | socket EPERM | socket EPERM | socket EPERM | socket EPERM |
| plus paths B, two domains | socket EPERM | socket EPERM | socket EPERM | socket EPERM |
| plus `network.allowAllUnixSockets: true` | connected | connect ECONNREFUSED | connected | connect ECONNREFUSED |
| `enabled: false` | connected | connected | connected | connected |

- The table names the failing call, `socket()` or `connect()`. Claude rows gave the same answers with and without `--bare`. The host row ran without Claude, so `--bare` does not apply there.
- `socket(AF_INET)` worked in every row, so the probe itself ran.
- The controls show that the probe sees an open socket when there is one.
- One run with paths A and without `--bare` under `strace -f` (`connect` and `sendto`) showed only the stand-in at 127.0.0.1. The inherited environment variable names and credential sources were not recorded. The condition that nothing leaves the host and no real credential is read remains **UNRESOLVED**. Repeat the trace and record the inherited variable names, the empty home and the file opens to settle it.

**Evidence for the provisional hash (Q8).** The controls changed the outcome when `enabled` was false or `network.allowAllUnixSockets` was true. In an earlier run with 2.1.351, a `network.allowUnixSockets` list had no effect on Linux. Paths A and B varied the filesystem paths and allowed domains together in two hand-written settings in print mode and gave the same answer. This is the basis for the proposal and the evidence still required in point 3.

**Limits.** The settings were written by hand in the shape that aida generates, not taken from the launcher. Only `-p` was run, not an interactive seat. Wayland was not tested. The probe cannot run inside another sandbox. The stand-in speaks a wire format that can change with any Claude Code version, so every answer but the exact expected one must stay `Unknown`.

Slices 2 to 6 are still not signed. Paste stays off for contained seats until they are.
