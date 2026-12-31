# Chapter 6 — Roles & sessions

This chapter is about **who is working, and on what** — the machinery that lets AIDA keep a single human, a fleet of agents, and a pile of concurrent worktrees from stepping on each other. It's the least "spec-shaped" chapter in the manual and the most *operational*: roles, sessions, leases, the supervised launcher, and the channels agents use to talk to each other.

> Manual contract reminder: rationale, not flag tables. `aida <cmd> --help` is the source of truth for exact flags and defaults — this manual owns *when and why*.

---

## Mental model for the whole chapter

AIDA has a **seat model**. At any moment a working context is wearing one of a small set of *hats* — **advisor** (the persistent strategic + tactical partner: routes work, captures friction, grooms the queue, signs off architecture), **implementer** (writes the code for one spec on one branch), **reviewer** (reads the *diff* against acceptance criteria and votes merge/rework), and the human **product** owner who disposes drafts and sets direction. These aren't job titles bolted on for flavour — they're *authority boundaries*. Approval and queueing are advisor-gated; review verdicts come from the reviewer seat; the implementer's job is to satisfy a spec's contract, not to re-litigate it. `aida role enter` is how a human at a terminal *takes a seat*: it issues a session-bound **grant** for a roster-allowed seat, and that grant is what the rest of the CLI (queue/approve gating) and the MCP server validate before an authority-gated action proceeds. The role name also shapes what you *see* (scope filters, role-context injection) — but seeing and being allowed are two different things, and only the grant decides the second.

A **session** is a unit of work with a *lease* on a *scope*. When an implementer picks up `<spec-id>`, `aida session start` spins a sibling git worktree on a fresh branch and writes a **lease** — a small file that says "this session owns `<spec-id>`, on this branch, in this worktree, held by this owner." The lease is the collision-avoidance substrate: before two agents both grab the same spec, `aida session leases` answers "who holds what right now?" so the second one routes around it. v1 leases are *advisory* (not yet hard-enforced by `edit`/pickup), but in a multi-agent drain they are the coordination contract that keeps the fan-out from double-driving a spec. Note the deliberate split between `aida session leases` (active *scoped work* — the "what's running" view) and `aida session conversations` (historical *Claude Code conversations* — a different, JSONL-backed concept; once `session list`, now a deprecated alias); reach for `leases` when you mean "who's working."

Around that core sit the **launchers** and the **comms**. `aida agent new` and `aida session new`/`start --launch` spawn an actual Claude/Codex process with the right cwd, env, role, and a startup context snapshot — the supervised way to put an agent on a spec rather than copy-pasting a prompt. And because a fleet of agents needs to coordinate without sharing scrollback, two file-backed channels carry the traffic: **briefs** (`aida brief` — one-directional "here's your next pickup," operator → agent) and the **mailbox** (`aida mailbox` — peer↔peer messaging between agents). The `aida advisor` family is the seam where the *live* advisor session registers itself so any headless advisor pass — the away **watch loop** *and* the in-drain escalation tier — forks its full context when registered (cold-booting only as fallback; see `aida advisor` below). Keep the three substrates distinct as you read: **leases** coordinate *work*, **briefs** route *assignments*, the **mailbox** carries *conversation*.

---

### `aida role`

**One line** — declare which hat this shell is wearing, persistently across sessions.

**Mental model.** A role is a *named, resumable context* — a persona (advisor / implementer / reviewer / …) stored under `.aida/roles/` that survives shell restarts. Entering a role does four load-bearing things: at an interactive TTY it **issues a session grant** for that seat (checked against your team roster — the roster caps which seats you may take, it is not itself the active seat), it exports `$AIDA_SESSION_ROLE` as a **display/routing hint** (statusline, pickers, queue routing — never authority), it applies that role's **scope filter** to your views, and it injects that role's **system-prompt addendum** into a launched Claude's context. Everything authority-gated (approving, queueing, review verdicts, advisor-gated MCP tools) keys off the *grant*, which is re-validated on every gated call. The documented exceptions:
- a live orchestrated drain's own queueing and headless phases carry advisor authority by corroboration with the running drain rather than by grant;
- holds (the emergency brake) stay reachable by a human at an interactive terminal even without a grant;
- `aida edit --force` on a protected spec skips the protected-spec check, and `aida queue integrate --force` and `aida integrate --force` skip the team-role check;
- clearing an advisor's escalation to a human requires an interactive terminal, and no grant can stand in for it.

`$AIDA_SESSION_ROLE` is a label the grant happens to match. See [Entering seats and delegating child seats](#entering-seats-and-delegating-child-seats) below for the grant model. Because entering/ending a role must mutate the *calling* shell's environment, those subcommands emit shell code — run them through `eval "$(aida role enter advisor)"` on a raw binary, or just `aida role enter advisor` once the `aida dev shell-init` helper is installed (it auto-evals).

**Reach for it when** — at the start of any working shell: declare your seat so gating and views are correct. `aida role enter` to resume an existing persona, `aida role add <name>` to define a new one. `aida role list` to see what's defined; `aida role active` / `current` are the pure, store-free reads scripts and statuslines use.

**Don't reach for it when** — you expect an environment variable to stand in for it. Prefixing a command with `AIDA_SESSION_ROLE=<role>` changes only the label: gated commands resolve the validated grant, find none for that seat, and refuse (or fall back to least-privilege `implementer`). For a one-off advisor-gated command from a shell wearing another hat, enter the seat at your terminal — `eval "$(aida role enter advisor)"`, run the command, `eval "$(aida role end)"` — the grant is cheap and the `end` revokes it. A headless or AIDA-managed agent context cannot mint a grant at all; it works under whatever its launcher gave it, which differs by launcher (see [How each launcher sets the agent's grant](#how-each-launcher-sets-the-agents-grant) below).

**Key options (rationale only).**
- `enter` / `end` — the env-mutating pair; both *output shell code* and must be `eval`'d (or run bare under the shell helper). This is why they feel different from every other subcommand — they can't change your shell from a child process, so they hand you the code to do it. `enter` mints a direct grant (interactive TTY, seat in your roster), and so does `add` when it can; [the launcher table](#how-each-launcher-sets-the-agents-grant) lists both. `end` revokes the grant.
- `enter --delegate-seat <seat>` (repeatable) / `enter --no-delegate` — declare which child seats *this* session may hand to agents it launches. When neither flag is passed, `aida role enter` uses `[seat.default_delegations]` intersected with your team roster: by default `advisor` delegates `advisor`, `implementer`, `integrator`, and `reviewer`, and `product`, `implementer`, `reviewer` and `integrator` each delegate only themselves (use `--no-delegate` for an empty set). Global `~/.aida/config.toml` sets or overrides `[seat.default_delegations]`; a project `.aida/config.toml` may only narrow (intersect) that set and never widen it. Passing `--delegate-seat` replaces the default set with the seats you name; passing `--no-delegate` issues a grant with no delegated seats. <!-- trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity -->
- `enter --bind-pid <pid>` — mint the grant for *another* running session instead of this terminal: name that session's agent harness (claude, codex, agy) or shell by pid. It must be a live process of yours, and not pid 1 or anything above your own terminal session (a session manager, terminal emulator or multiplexer would bind far too much). Your shell's role is left unchanged; the output names the grant id that session exports as `AIDA_SESSION_GRANT`. A grant id copied into a session from `~/.aida/session-grants/` or a log is refused, so hand-carrying a grant id into a background session no longer works. `--bind-pid` binds the process only: that session's hooks and MCP server can present the grant, but its sandboxed tool calls cannot (they run in their own process namespace). A background or relay session that needs its seat in tool calls must be started from the role shell. <!-- trace:BUG-1934 | ai:claude -->
- `status` (`--json`) — this session's grant: seat, expiry, the processes it is bound to, whether and how this process may present it (`via`: `key`, `proc` or `none`, plus the refusal reason when not), and this session's informational agent harness pid. It does not offer `--bind-pid` as renewal: that grant retains the invoking user's subject and cannot replace a managed agent's child grant. Save a handoff, re-enter the parent role at the operator's terminal with the required `--delegate-seat` options, then relaunch through the agent's launcher; in-place renewal for managed agents is unsupported. <!-- trace:BUG-2503 | ai:codex --> A command run from an agent's tool shell never offers that transient shell's pid; when no stable harness pid can be seen (a sandboxed tool call), it says so. Read-only. <!-- trace:BUG-1934 | ai:claude --> <!-- trace:TASK-2159 | ai:claude -->
- `add` (with `--global`) — define a new role; `--global` stores it under `~/.aida/roles/` for personas you carry across projects (triage, code-review) rather than per-project.
- `scope` (`set` / `show` / `clear`) — attach a standing filter to a role so `aida list` and `aida queue list/next` auto-narrow while you wear that hat (the canonical example: a `triage` role scoped to `--tags inbox --status draft`). Override per-command with explicit `--tags`/`--status` or `--no-scope`. This is *why* a role is more than a label — it reshapes what you see.
- `prompt` (`set` / `show` / `clear`) — the per-role system-prompt addendum injected into Claude at session start via the role-context hook. The seam where a role carries *instructions*, not just identity.
- `scaffold` — install the starter `implementer` / `advisor` / `reviewer` set globally; idempotent, safe to re-run. The one-time "give me the standard taxonomy."
- `active` vs `current` — both print the active role, but with different exit-code contracts (`active` exits 1 with empty stdout when none; `current` exits 0 either way, `--check` flips it to 1). Pick by whether your script wants "fail if no role" or "tell me, never fail."
- `current --probe-seat --expect <seat>` — model-free launcher preflight: validate the current delegated grant and seat label without printing a selector or secret. `--expect-role-instance driver|companion` also checks that launch restriction. Success prints `seat_grant_valid=true expected_seat=true`; a mismatch or unusable grant exits nonzero with its cause. Managed Codex launches use this under their actual tool-shell environment policy before model work. <!-- trace:BUG-2398 | ai:codex -->
- `expiry` — how close this session's seat grant is to its 24h expiry. By default it prints one warning line when the grant expires within `--warn-within` (2h), naming the expiry time and the `eval "$(aida role enter <seat>)"` that renews it, and prints nothing otherwise. The SessionStart hook shows that line, and the statusline tags a held seat `(expires in 42m)` inside the same window. With `--refuse-within 1h` it instead prints a refusal on stderr and exits 3 when less than that is left: a relay runs it before each launch so a session never loses its seat halfway through. With `--refuse-within`, every exported grant is validated through the authority gate, including subject, roster, parent and handle checks. A rejected grant prints its rejection reason and renewal command on stderr and exits 3. Every valid exported grant, including an implementer grant, supplies expiry metadata, bounded by its parent's expiry. With no grant it is silent and exits 0. Warning-only callers and the statusline preserve informational expired-record timestamps, stay quiet for unreadable or revoked records, and suppress baseline implementer metadata. <!-- trace:TASK-1736 | ai:claude --> <!-- trace:BUG-2011 | ai:codex -->
- `repair` — quarantine unparseable activity-log lines and rewrite a corrupted role file cleanly. The recovery hatch for a role whose log got mangled.

**Gotchas.** `advisor` is the canonical role name everywhere (config, `$AIDA_SESSION_ROLE`, queue routing, statusline); `dialog` is a deprecated, silently-accepted alias normalized to `advisor` — so an un-migrated machine keeps working, but write `advisor` in anything new. Setting `AIDA_SESSION_ROLE` by hand never confers authority — if a gated command refuses while your prompt says `(role:advisor)`, the grant is missing, expired, revoked, or was minted in another shell; re-enter the seat at your terminal. And remember the whole reason `enter`/`end` emit shell code: forgetting the `eval` (on a raw binary) means the role *looks* like it switched but your shell never received the grant.

**Chains with** — enter your seat first thing in a shell; the queue ([Chapter 3](03-work-autonomy.md)) and approval/queue gating validate its grant, and launchers such as `aida agent new` and `aida queue work` issue a launched agent a *child* grant for the seat it runs in, which works only if your session was entered with that seat in `--delegate-seat`. What each launcher does with and without a requested seat is in [How each launcher sets the agent's grant](#how-each-launcher-sets-the-agents-grant).

---

### Entering seats and delegating child seats

**One line** — authority is a grant minted at an interactive terminal and scoped to one session; launchers that issue child grants hand it down one explicitly named child seat at a time.

**Mental model.** Use `eval "$(aida role enter <seat> [--delegate-seat <child-seat> ...] [--ttl <dur>])"` at an interactive human TTY to establish a session seat. The requested seat must be in your **team roster**; add or remove roster seats with `aida team allow-seat <user> <seat>` and `aida team disallow-seat <user> <seat>`, which themselves require an interactive TTY (a terminal check, not proof that a human is typing). The roster is a *ceiling* (which seats you may ever take), the grant is the *active seat* (which one this session holds). When `--delegate-seat` and `--no-delegate` are omitted, direct shell grants use `[seat.default_delegations]` intersected with your roster (`advisor` defaults to `advisor`, `implementer`, `integrator`, `reviewer`; `product`, `implementer`, `reviewer` and `integrator` each default to only themselves). Global `~/.aida/config.toml` sets or overrides those defaults; project `.aida/config.toml` may only narrow them. Passing `--delegate-seat` replaces the default set; `--no-delegate` forces an empty set. A **child grant** is a distinct grant for one seat: one per launched session, bound to the parent and limited to the parent's delegation set. Advisor and integrator children can delegate onward within the validated parent's set; `agent new --delegate-seat` narrows that set. Implementer and reviewer children cannot delegate onward. Which launchers issue one, and when, is in the table below. `AIDA_SESSION_ROLE` is only a display/routing hint and cannot grant authority. An **MCP server captures the grant it starts with** and re-validates it on every gated call (so revoking the grant takes effect immediately), but it cannot acquire a *different* one while running: to change a server's authority, enter the seat at a TTY and restart/reconnect the server. Grant lifetime defaults to 24 hours. The operator can pass `--ttl <dur>` (e.g. `72h` or `90m`) to set a custom duration, capped by `[seat] max_grant_hours` (default 24h, hard ceiling 168h; bare numbers without a unit are refused). Effective cap is `min(global, project)` when both are configured; project configuration alone can only lower the default 24h ceiling. All grants are subject to an unconfigurable hard ceiling of 168 hours. A cap below 24 does not shorten the default 24h grant when `--ttl` is omitted. Managed agent sessions cannot mint direct grants. <!-- trace:TASK-1787 | ai:antigravity -->
<!-- trace:BUG-2467 | ai:codex -->

**Grants are bound to a process tree.** A grant id is not a bearer token. `aida role enter` binds the grant to the shell that ran it and that shell's terminal session: any process in this terminal session can use this grant (an agent you start there, its tool calls and hooks), and no process outside it can, even with the id exported. A child grant is bound to the launcher that minted it, so a worker it execs or spawns holds it. `aida role enter <seat> --bind-pid <pid>` binds a grant to a named running session's process **for the invoking user**, which serves only that session's unsandboxed hooks and MCP server. Matching uses each process's kernel start identity, so a recycled pid never matches. Every refusal (`aida doctor --category seat-grant`, `aida role status`) names the fix. A grant minted before binding existed is refused outright: after upgrading, re-enter each seat with `eval "$(aida role enter <seat>)"`, and start background and relay seats from that role shell or an aida launcher (not with `--bind-pid`, whose grant their sandboxed tool calls cannot present). A review approval records which bound process presented its grant, and `aida pr ship` re-checks that against the grant. <!-- trace:BUG-1934 | ai:claude -->

**Sandboxed tool calls hold the grant's session key.** An agent harness's sandbox (Claude Code's bubblewrap sandbox, for one) runs each tool call in its own process namespace, where the bound shell is invisible. So `aida role enter` also puts a one-time secret into the entering shell's Linux session keyring, as a key only that shell and its descendants can read. The grant record holds only the secret's digest. Session keyrings are inherited into sandboxes, so a tool call of an agent started from that shell (foreground, or a background/relay agent launched there with `aida agent new` without `--bg` or `nohup`) presents the grant by holding the key. A session the agent daemon (`--bg`) or a tmux server starts does not descend from the role shell. It holds no key and is refused with a sentence naming the fix. A launcher puts each child grant's key into its own keyring before starting the worker. `aida role end`, re-entering, or revoking a grant invalidates its key, and the key also expires with the grant. Where the kernel refuses keyrings (some containers), a grant falls back to its process binding only, and a sandboxed caller is refused with that reason, never allowed. The secret never appears in argv, the environment, a file or shell history: the eval text turns xtrace off and passes it to `aida role adopt-key` in a quoted heredoc. <!-- trace:BUG-1934 | ai:claude -->

#### How each launcher sets the agent's grant

`aida role enter` and `aida role add` set the grant of the shell you run them in. The other rows set the grant of the agent they launch.

| Launcher | With a seat requested | With no seat requested |
|---|---|---|
| `aida role enter` | Mints a direct grant for this shell (interactive TTY, seat in your roster) with the `--delegate-seat` set you list, and revokes the shell's previous grant. The grant lifetime defaults to 24h; pass `--ttl <dur>` (e.g. `72h` or `90m`) to set a custom duration, capped by `[seat] max_grant_hours`. | At a terminal, opens a role picker and mints a direct grant for the chosen seat. Without a terminal it refuses. |
| `aida role add` | Mints a direct grant for the new role (interactive TTY, seat in your roster) with no delegation set, and revokes the previous grant. If it cannot mint one, it creates the role as a label only and unsets the shell's grant variable. | Not applicable: the role name is required. |
| `aida session new` | Issues no grant: `--role` only labels the session. The agent inherits the parent's grant from the environment. | Issues no grant. The agent inherits the parent's grant from the environment. |
| `aida session resume` | Not applicable: there is no seat option. | Issues no grant. The resumed agent inherits the parent's grant from the environment. |
| `aida agent new` | Removes the parent's grant from the agent's environment and issues a child grant for the `--role` seat. With native `claude --bg`, the session runs under the agent's background daemon, outside the launcher's process tree, so no grant can be bound to it: an implementer seat runs ungranted (it needs none) and any other seat is refused before launch. `codex --bg` instead binds its own child grant to the detached worker through the gate. | No grant: the parent's grant is removed from the environment. With `--spec`, the session records a default seat (implementer, or reviewer for a PR) and the agent gets a child grant for it. When a seated launch finds no grant at all and you are at an interactive terminal (not headless, not inside an agent session or a contained seat), it asks whether to launch that seat under a one-time grant from you; see below. |
| `aida queue work` (drain phases also launch through it) | Issues a child grant for the seat. Two paths issue none and leave the parent's grant in the environment: a fresh `--no-human` launch that is not a PR review, and a resumed interactive PR review. | There is no seatless launch: it picks a seat from the queued items' routing, else implementer (reviewer for a PR), then behaves as in the previous column. |

**Reach for it when**
- Starting an advisor shell that will launch reviewers and implementers: `eval "$(aida role enter advisor --delegate-seat implementer --delegate-seat reviewer)"`. Without those flags, `aida agent new --role` and `aida queue work` refuse the launch and name the `--delegate-seat` to add.
- An agent reports "needs advisor authority" from a headless context: do not reach for an env prefix — the parent session either lacks the seat or didn't delegate it. Re-enter at your terminal with the seat in the delegation set and relaunch.
- Advisor-gated MCP tools refuse although you entered advisor: the server was started before the grant existed. Restart the server and reconnect the client.

**Don't reach for it when** — you want to grant yourself a seat your roster doesn't allow; that is a roster change, made at an interactive TTY with `aida team allow-seat`, not something a session can mint. And don't try to mint a direct grant from inside an AIDA-managed agent session (one launched with an agent name/type): those sessions hold whatever their launcher gave them (see the table above).

**Gotchas.** Grants expire after 24 hours by default (`--ttl` up to `[seat] max_grant_hours`, never more than 168h); a child grant shares its parent's expiry and becomes invalid when the parent is revoked (`aida role end`) or the roster no longer allows the seat. Entering a seat revokes the grant the shell held before, so one shell holds one seat at a time. The model separates *sessions*, not OS users: it does not claim protection against another process running as the same user that copies a grant handle — that residual same-user limit is recorded in the accepted decision on TTY-established, session-bound seats (see the [decisions index](../aida/05-decisions/README.md)) and is deliberately out of scope here. <!-- trace:ADR-66 -->

**Chains with** — `aida team` (roster ceiling, TTY-only writes), `aida agent new` / `aida queue work` (child issuance; see the launcher table), the MCP server authority line in `aida status` ([Chapter 8](08-reporting.md)), and the role-gated verbs in [Chapter 3](03-work-autonomy.md). <!-- trace:DOC-6 | ai:claude -->

---

### `aida session`

**One line** — work sessions and the worktree *leases* that stop two agents colliding on one spec.

**Mental model.** This command spans two genuinely different concepts that share a name — internalize the split or it confuses. (1) **Scoped sessions + leases** (`start` / `end` / `leases` / `show` / `manifest`): a *lease* is a claim on a logical or physical scope (an EPIC, a SPEC-ID, a path glob), backed by a sibling git worktree on a fresh branch. `aida session leases` is the canonical "who holds what scoped work right now" view. (2) **Historical Claude Code conversations** (`conversations` / `resume` / `new` / `prune`): a wrapper over `claude --resume`, enriched with the role + spec each.jsonl session was about. The first concept is *work coordination*; the second is *conversation management*. When you want "what's running?", reach for `leases`, **not** `conversations`. (`conversations` was once called `session list`; the old name is kept as a deprecated alias, so muscle-memory `session list` still works.)

**Reach for it when**
- `aida session start --owns <scope>` — beginning isolated work on a spec/epic/path: it creates the worktree, symlinks AIDA state, and writes the lease in one step. `--launch` collapses the usual "start → cd → session new" into a single command.
- `aida session leases` — the standing "is anyone already on this?" check before you (or an agent) claim a spec; the multi-agent drain's collision guard.
- Without a selector, `aida session end` selects only the session whose folder is the current Git worktree root. You can run it from any subdirectory of that worktree. A nested Git worktree needs its own session. Outside Git, the innermost session folder containing the current directory wins. If this folder has no session, the command refuses and lists active sessions, even with `--yes` or `--force`. The environment, creator process and a sole active session can suggest a command. From elsewhere, use `aida session end <id>`, `--spec <spec>` or `--branch <branch>`. Blank selectors are errors. With no active sessions, a bare call reports that and succeeds. <!-- trace:BUG-3090 | ai:codex -->
- `aida session end` — finishing isolated work: removes the worktree and lease, *leaves the branch alone* (merge/discard is your call), and as a safety net files a reviewer item if the branch has an open PR. It refuses to remove a worktree that another live process is still using (its working directory, an open or memory-mapped file, or a program running from inside it, such as a cargo build), names each pid and command, and changes nothing until you stop them or pass `--include-in-use` (`--force` does not override it). It checks again after you confirm and once more just before the worktree is removed; if a process started in the meantime, the worktree is kept. The same check applies when the worktree would be reset and returned to the warm pool (the default), since that rewrites its files. Your own shell, its parents and background jobs, and the helpers of the agent you are ending from (its MCP server, for example) never count, so you can end your session from inside its worktree; a process in another terminal or tmux pane still counts, even one started in that worktree. `aida session reap`, `aida session gc`, `aida worktree dismiss`, doctor's lease and worktree heals, automatic stale-lease release, and the warm pool's reclaim of an expired reservation keep a tree that is in use, so a scripted bulk sweep can't delete live work. So do `aida worktree pool destroy` and `aida worktree pool return`, unless you pass `--include-in-use`; `pool return` also keeps a dirty tree as it is, without resetting it, when it cannot save its uncommitted changes first. They also keep it when the process list can't be read in full (for example inside a pid namespace). In that case `session end` only warns, and only when no process in the tree is visible: inside a container, a process the check can see still makes `session end` refuse. In a container that owns its worktrees, set `AIDA_TRUST_PID_NAMESPACE=1` to trust the check there.
  For linked reviewer leases (`review_verb=true`, `claim_verb=false`) on `pr-N`
  or `mr-N`, commit coverage also counts the freshly fetched forge head ref
  (`refs/pull/N/head` or `refs/merge-requests/N/head`). Review-local commits
  absent from that head and all remote branches still block session end.
  Default reviewer pickup can retire a clean, unused, unlocked `aida-pr-N`
  (or `aida-mr-N`) worktree with one provably dead reviewer lease when its
  recorded review head is an ancestor of the current forge head and its actual
  commits are covered too. Missing head metadata, failed fetches, ambiguous or
  unknown owners, and rewritten heads retain the old tree and lease. Existing
  merge holds are preserved before retirement.
  <!-- trace:BUG-2469 | ai:codex -->
- `aida session conversations` / `resume` — finding and re-entering a *past conversation* by its role+spec context instead of grepping Claude's auto-generated subjects. (`conversations` is the renamed `session list`; the old verb is a deprecated alias.) Each row also names the **process behind it** when one can be found — a PID and TTY column (`pts/3`) so a forgotten tab is findable — and the liveness glyph is three-state: `●` means a process was resolved and is alive (the AGE cell is then the process's elapsed time), `◐` means the transcript was written in the last five minutes but no process could be resolved, blank means neither. Resolution is best-effort and never invented: a session lease's recorded pid first, else a live claude/codex process whose cwd matches the transcript and whose start time falls inside the transcript's launch/resume window; two candidates render `?` and `--format json` lists both (`pids`), alongside `liveness` (`alive|file-touched|none`), `resolution` (`lease|proc-scan|none`) and the covering lease's `lease_role` when it differs from the transcript's hook role — the same role rule `aida ps` uses.
- `aida session reap` — clearing up after sessions that already finished: a headless agent exits the moment its work lands, and because a session can't tear down its own worktree (it *is* the live cwd), every spec boundary otherwise needs a human to end the session, remove the worktree, and delete the branch. This pass does all three in one go for the sessions it can prove are done. It never reaps a lease held on the main checkout (or the store tree, or a protected branch such as `main`), but it can **release** one: it deletes only the lease file and never touches a file of the checkout. It does this when the agent process the lease recorded is provably gone, meaning no process has that pid or the pid now belongs to a different process (its start time differs). If the start time can't be read, the process does not count as gone. A lease that records no agent process, or only the short-lived shell that ran `aida session start`, has an **unknown owner**: it is neither live nor dead. Reap lists it and keeps it unless you pass `--release-unknown-owner`. A lease whose recorded process is still running is always kept, as is a lease taken on another host. Releasing follows the same `--dry-run` / `--yes` / confirmation rules as reaping, and the reap that runs after `aida pr ship` merges never releases a lease. `aida session leases` marks such leases "unknown owner" (`owner_unknown` in `--json`), and `aida session handoff --check` doesn't count them as a reason to compact. A lease with an unknown owner is never credited to the process that is looking at it. <!-- trace:BUG-2197 | ai:claude -->
- `aida session hygiene` — the unattended cleanup pass, built to run hourly as a scheduled job (`session-hygiene` in `.aida/config.toml`). It reaps finished sessions exactly as `aida session reap --yes` does, except that it never releases a main-checkout lease. It also prunes dead agent-registry rows as `aida agent gc` does, and deletes worktree build caches idle for at least `--idle-hours` (24 by default) as `aida worktree reclaim --apply` does. The reap rules below govern which sessions it can remove, and agent scratch is left alone. It exits 0 unless it had to keep something a person must act on: salvageable work untouched for `--idle-hours`, a reap refused because mail retention is not activated, or a step that failed. In that case it exits non-zero, and its last error line names each item and what to do about it. The paired `session-hygiene-route` job routes that line to the advisor. `--dry-run` reports what the pass would do and changes nothing. <!-- trace:STORY-2351 | ai:claude -->
  An applying run checks unshipped work first, then visits sessions in ID order, including MCP claims. The 70-second visit and forge budget starts when the scanner is ready, or at the first session when no scanner is needed. The session phase stops admitting further checks at 170 seconds and checks at least one session if any are listed. It saves `.aida/hygiene-reap-cursor` before giving orphan clone pins their own 30-second budget. The next run resumes there or starts at the first session after reaching the end. The report lists sessions visited and any pins left. Build caches are removed only after a pass from the first session through the last with successful cursor writes and a readable fresh lease list. <!-- trace:BUG-2860 | ai:codex -->

  Hygiene and `aida ps` inspect private seat clones through the read-only Git
  sandbox, including older MCP claims without a recorded branch or tree kind.
  A failed inspection reports unknown state with its diagnostic; it does not
  count as uncommitted work. Clean published clones still require the ordinary
  completion, merge and process-exit evidence before cleanup. Session-end remote
  coverage refusals include the underlying error so recovery does not require
  guessing or discarding unpushed work. <!-- trace:BUG-2473 | ai:codex -->

PID liveness is relative to the reader's namespace. New session leases and
review-watch process records stamp the namespace where their PIDs were recorded.
From a different namespace, `aida ps` shows `unknown (foreign pidns)`, retains
the row, and prints a `liveness: partial` header with the reader namespace and
counts by recorded namespace. JSON reports `live: null` and a
`liveness_warning`; these sessions are neither stale-hidden nor orphaned.
Unstamped legacy records are also unknown when the reader is in a sandbox,
even one that reports the initial namespace. Running outside the sandbox
resolves records stamped in the host namespace. A foreign namespace only means
the PID can't be checked. It is not evidence that the process exited, so every
other signal still applies:
- A claim whose heartbeat is older than its TTL is reclaimed.
- A session lease is stale once its worktree is gone or its heartbeat is
  older than 24 hours,
  so session reap, stale-lease recovery and worktree GC can then clear it.
- A dormant lease is auto-released once its lease file is older than the
  stale-lease threshold.
- A review-watch process is treated as gone after a reboot, or 4 hours after
  it was recorded.

Claude Code and Codex hooks record the last observed tool completion or
session event in the worktree's local `.aida/events.jsonl`. The hook writes at
most once every 15 seconds per lease. It records the tool name and an explicit
worktree-relative file path when available. The summary comes from the hook
event, and prompts, shell arguments and tool results are excluded. The hooks
use the project's vendor scaffolding and run when that wiring is installed and
enabled in the session's checkout.

For live sessions on this host, `aida ps` shows the latest observed activity
and its heartbeat age. It marks the heartbeat stale after ten minutes, counting
from the current session's start when there is no recorded heartbeat. JSON
exposes this as `hook_activity` with `summary`, `age_secs` and `stale`.
Heartbeat age is informational and does not determine process liveness.
`aida ps` scans the last MiB of the worktree's current and rotated logs.
<!-- trace:STORY-2748 | ai:codex -->

Sessions on other hosts come from the shared claims in the local store copy and
are as fresh as its last sync. A claim is written when the session starts and is
not refreshed, so after 30 minutes its row reads `no sign of life for <age>` and
the age only says how long ago the session started there. Such a claim still
holds its spec, which is not listed as orphaned. A long age on a spec without
news is the sign of an abandoned claim; look further with `aida session leases`.
<!-- trace:BUG-2937 | ai:claude -->

Until then those commands keep the record. Review-watch never signals a PID or
process group recorded in another namespace. The TUI shows `?` for an unknown
spec liveness reading. <!-- trace:BUG-2425 | ai:codex -->

**Don't reach for it when** — you want the "who's working" view but typed `conversations` (that's historical conversations — use `leases`). And don't `start` a scoped worktree for trivial in-place work; the worktree-per-scope model pays off for *parallel* or *long-running* work, not a two-line fix on your current branch.

**Key options (rationale only).**
- `start --owns <scope>` (alias `--spec`) — the scope is the lease's identity: an EPIC, any SPEC-ID, a `path/**` glob, or a free-form `feature:auth` tag. Path globs are *stored, not validated* — they're advisory coordination hints.
- `start --reuse-branch` — check out an existing branch instead of forking fresh: the fixup-on-an-existing-PR-branch flow. An explicitly named existing `--branch` is reused automatically. For a spec with an open PR, pickup always uses that PR’s head branch, regardless of status or `--force-claim`; a different `--branch` refuses. A held head refuses with its holder’s path. Without an open PR, auto naming refuses collisions unless the forge confirms the old branch merged and has no open PR; that normal retained-branch case automatically uses a dated name, including queue-work and lane pickups. For an unleased, PR-less single spec, `queue work` resumes its existing canonical branch by default and reports the branch. Occupied, dirty and foreign seats still refuse; no suffixed replacement branch is allocated. Other collisions require `--branch <name>`; direct session starts also accept `--branch-style date`. Auto-complete resumes a recorded lease. Broad EPIC, feature and path scopes do not scan for a spec PR. Unknown forge state refuses single-spec pickup and publication. Rework hold records remain positive association evidence for currently open PRs. Pickup of a spec with multiple open PRs requires `--branch <head>` to select exactly one change; the refusal lists a rework command for each PR. Publication still refuses ambiguous specs with multiple open PRs. AIDA publication reuses the matching open PR and refuses a second PR from a different branch. A merge train may publish while its listed rider PRs remain open; unrelated open changes still refuse. `queue work --list-sessions` skips forge lookup and works offline. <!-- trace:BUG-2451 | ai:codex -->
- `start --launch` (+ `--title` / `--name` / `--role` / `--permission-mode` / `--sandbox`) — create the worktree *and* exec Claude inside it. The role is **derived from the scope** by default (`PR-N`/`MR-N` → reviewer, everything else → implementer); `--role` overrides, but when it disagrees with the scope the scope wins with a warning — because the scope is the more reliable signal of what the work *is*.
- `start --force-claim` — claim a spec in an *ambiguous* state (In-Progress with no local lease, or NeedsAttention awaiting triage). It deliberately does **not** override Done/Completed/Rejected/Draft — those always refuse. The escape hatch for "yes, I'm taking over this stuck claim."
- Same-scope `queue work` recovery reads the ownership record, journals a reclaim attempt with positive owner-death evidence, and ends the old session through the ordinary safeguards. Reclaim of a proven-dead owner is automatic. Missing, unreadable or live ownership retains the lane; dirty work, uncovered commits, tree holders and mail-retention refusals still protect the old seat. Agent re-entry and lane-role changes also retain unknown ownership. Rotation checks its exact ownership holder again after the countdown and stops after ownership transfers. <!-- trace:STORY-2325 | ai:codex -->
- Fresh single-spec implementer pickups include matching pending briefs from the selected vendor's `.aida/agent-briefs/<vendor>/` directory in the main checkout. `aida queue work SPEC --brief FILE` selects one file in place of discovery. A successful launch archives delivered mailbox briefs with the `.acked` suffix. Files supplied from outside that mailbox stay in place. <!-- trace:BUG-2699 | ai:codex -->
  When exactly one brief is delivered, Git confirms that the path is ignored and the copy succeeds, the prompt names the byte-for-byte copy in the seat, `.aida/pickup-brief-<hash>.md`. An existing file is never replaced. Several briefs arrive as text only. <!-- trace:BUG-3019 | ai:codex -->
- `queue work PR-N` / `MR-N` selects review work. An explicit non-reviewer `--role` refuses before starting a lane. For implementer rework, use `aida queue work SPEC --role implementer --branch <head-branch> --force-claim`. Standalone implementer outcome lines include `role=implementer`. <!-- trace:BUG-2656 | ai:codex -->

- `queue work SPEC --force-claim --branch <PR-branch>` — if a private seat clone holds the branch, automatically retire it and its lease only when the owner is verifiably gone, the clone is clean, and every local commit is pushed. Dirty or unpushed clones stay in place; the refusal names the exact path, pending changes and tracked diff stat. Live or unprovable owners stay protected. Ordinary pickups still refuse occupied branches, and `--resume` keeps the clone it adopts. <!-- trace:BUG-2455 | ai:codex -->
- PR-less lane exits record the retained branch and head on the spec. Recovery returns In Progress work to Approved once no lease or open PR holds it. Session cleanup repeats the check after releasing the lease. A Refs-PR merge also returns unfinished, unheld work to Approved, including merges discovered during pull. Unknown forge observations and unreadable leases retain the claim; punt/hold signals and manual or terminal statuses are preserved. <!-- trace:BUG-2549 | ai:codex -->
- `end --force` — skip confirmation and permit ending a dirty session. For private seat clones, unpublished work, the clone's cargo target and base pin are retained; the cleanup reports `retained: dirty`. Use `end --force --discard-unpushed` or `aida worktree dismiss <path>` for explicit salvage and removal. Ordinary worktrees retain their existing discard behavior. The flag does not override the live-process check. Punted headless lanes keep their drafts and report retained work on the lane result line. <!-- trace:BUG-2606 | ai:codex -->
- `end --discard-unpushed` — explicitly permit discarding commits reachable from the seat’s HEAD or recorded lease branch that no remote has (private clones check every local branch). Without it, even `--force` refuses before teardown and keeps the lease and seat. The check uses commit reachability, including branches with no upstream and detached HEAD, and runs again before removal or pool reset. Clone checks run inside the existing read-only sandbox; host-only copies and base pins do not count as remote coverage. Use `--force` as well when discarding uncommitted files. <!-- trace:BUG-2450 | ai:codex -->
- If a seat clone probe fails or times out, the refusal names its failing step. `end --force --discard-unpushed` can release that lease while retaining the unreadable clone, cargo target and base pin for recovery; it skips salvage and further clone probes. Inspect the retained clone and run `aida worktree dismiss <path>` once it is readable. Neither flag alone bypasses the unreadable-state refusal. Git in the clone stays sandboxed. <!-- trace:BUG-2454 | ai:codex -->

A reviewer launch automatically ends an exited holder's lease when its seat is clean and its HEAD and recorded lease-branch commits are on remotes (private clones check all their local branches). Already-pushed staged index changes use the same exception as session end. A dirty or unpushed seat stays intact and sends the advisor a notice naming the lease and reason. The review watcher retries a setup failure once when no reviewer was started and the queue child is confirmed gone. A second setup refusal stays terminal with its diagnostic and can be retried using `aida review watch --release PR-N`; a started or ambiguously spawned reviewer still prevents another attempt on that head. <!-- trace:BUG-2450 | ai:codex -->

- `end --include-in-use` — the one override for the live-process check: remove (or return) the worktree even while processes use it, and terminate live `claude` processes inside it. Without it, `session end` refuses, which guards against killing a running build or agent and against an orphaned claude with a deleted working directory.
- `end --wait-ci` vs `--watch-ci` — both block until the PR's CI is terminal before releasing the lease; `--wait-ci` is the *silent* poll (overnight builds), `--watch-ci` is the *live* stream (interactive). Same decision tree once CI resolves; pick by how much screen noise you want.
- `new --permission-mode` — the faithful-launcher knob: omit it and Claude uses its native posture (prompts); pass `bypassPermissions`/`acceptEdits`/`auto`/etc. to opt in. Fleet-wide bypass is `[agents] bypass = true` in `agents.toml`, not a baked-in default.
- Supervised launches that resolve to bypass ask for confirmation by default. The setting is `[agents] confirm_bypass = true` in `.aida/config.toml`; only `~/.aida/config.toml` may set it to `false`. Project config can require confirmation but cannot disable it. A non-TTY configured bypass is downgraded to native; an explicit bypass request and detached agent launch require a terminal confirmation. This guard does not stop edits by an agent already running in bypass, a fake TTY, or direct edits to the user config with an editor that already has write authority.
  When the config at the trusted project commit cannot be read or is not valid TOML, bypass launches require confirmation even if the user setting is `false`. The launch reports the project config error. In a valid file, a `confirm_bypass` value that is not `true` or `false` counts as no setting.
- `[agents] vendor = "codex"` (agents.toml/config.toml; precedence: project `.aida/agents.toml` per-clone > project `.aida/config.toml` TRACKED & worktree-inherited > user-global `~/.aida/agents.toml`) — the set-once default-vendor knob for codex-first/codex-mandated machines: every launch surface (interactive `queue work` host, orchestrator headless phases, TUI tabs, and queue-work launch chains) falls back to it when no per-surface flag/env/config picks a vendor. Per-surface knobs keep priority.
- `reap --release-unknown-owner` — also release main-checkout leases with an unknown owner. It is opt-in because the lease may belong to a live session that never recorded its process; any recorded process that is still running keeps the lease even with this flag. <!-- trace:BUG-2197 | ai:claude -->
- `leases --verbose` / `--all` — `-v` probes live claude PIDs (and flags `(deleted)`-cwd zombies); every view has a state column. The default view includes every spec-scoped lease that can block dispatch, even when stale, and hides only stale harness leases; `--all` adds those stale harness leases back. <!-- trace:BUG-2002 | ai:codex --> <!-- trace:TASK-1367 | ai:claude -->
- `manifest` — record which specs a session *intends* to work, so other commands can surface "planned by another session" cues. Coordination *before* the lease, for a planned cluster.
- `prune` — bulk disk-cleanup of old session.jsonl files by age (and skips dirs with active leases, defensively). It only touches conversation metadata; worktree cleanup is a separate concern — `gc` removes stale agent isolation worktrees, `reap` tears down finished scoped sessions (see below).
- `reap --dry-run` / `--yes` / `--json` — reap uses recorded process, spec, Git, and forge state. It keeps live sessions and checkouts with uncommitted work. Ordinary implementer worktrees need a Done or Completed spec and evidence that the branch landed without losing unique work. A private seat clone needs a Done or Completed spec, a merged PR on its branch, and commit coverage. A closed-unmerged PR at the clone's exact tip or unverified PR history keeps the clone. If existing Git objects and origin’s advertised heads cannot prove commit coverage, the scan keeps the clone. An attested reviewer worktree can qualify when the reviewed change is merged or closed and its branch is covered by the recorded review head or origin. Each result reports the reason. <!-- trace:TASK-3902 | ai:codex -->
- **The same pass notifies a live-but-finished session.** An interactive session sits idle at its prompt after its spec merges — alive, so never reaped. Rather than leave it guessing, the pass sends it a one-time mailbox FYI (surface-only, no action): *"spec merged, you are free to exit; the worktree reaps once your process exits."* It arrives on the session's next turn via the per-turn `aida awaiting` notice, is deduped per session, and — like the reap — never scrapes the terminal and never closes the agent. `--json` reports these under a `notifiable` array; `--dry-run` previews them.

**Gotchas.** The `leases` ≠ `conversations` split is the one that bites: `aida session conversations` (formerly `session list`) will *not* show the scoped leases that `aida session start` created — they're different substrates. `aida session show` defaults to the lease covering your cwd (or matched by ancestor PID), so running it from inside a worktree "just works." And `end` leaves the branch untouched by design — ending a session is *not* merging or discarding the work. `reap` may delete an eligible worktree branch after checking its commits are covered.

A direct `aida session start --role reviewer` keeps ordinary source-branch
conflict handling: a live implementer lease refuses headless callers and retains
the conflict prompt at a terminal. Automatic coexistence requires an explicit
reviewer pickup through `aida queue work PR-N --role reviewer` (or `MR-N`),
with the backing spec verified against the change's title trailer or branch.
An inherited reviewer route, an unrelated anchor, or unavailable change metadata
does not authorize coexistence.
<!-- trace:TASK-1801 | ai:codex -->

<!-- trace:TASK-1222 | ai:codex -->
`aida worktree gc` previews lifecycle cleanup across linked worktrees and private
`aida-seat-*` clones in the configured worktree parent. `--json` reports per-item
reasons, candidate/retained counts, and estimated logical bytes reclaimable or
freed. A linked worktree on a detached HEAD is a candidate when it is clean, no
session holds it, and its commit is on the default branch or reachable from a
branch or pull-request head the remote advertises; otherwise it is kept with
the reason `detached HEAD: no branch to prove merged`. The same scan lists
per-seat build output under the main checkout's `target/lane-overlay/<session>`
and `target/worktrees/<name>` whose session or worktree no longer exists.
`aida worktree gc --apply` and the scheduled disk-headroom guard can remove
an overlay of any age when its session lease is absent and host checks find
no mount, bind mount of its contents or process holder. A process of yours that
cannot be inspected, or whose open files cannot be listed, keeps the overlay
unless AIDA can show that no mounted overlay layer overlaps it; a process whose
open files can be read only in part always keeps it. Cleanup repeats these checks and
verifies the directory identity before removal. A directory whose name is not
a session ID has no owner to check, so it is kept until it has been unchanged
for six hours. The former `overlay_grace_minutes` setting has no effect.
Live or retained salvage leases keep their overlays. An unleased
clone has no persisted overlay binding and can rebuild its cache on resume.
Session end and lease reap can also remove an ended lease's overlay immediately
when no unleased clone is present, including kernel-created mode-zero
`work/work` directories. Seat target directories under `target/worktrees` remain
report-only, including the target directory of a clone GC removes.
<!-- trace:BUG-2651 | ai:codex -->
<!-- trace:BUG-2681 | ai:codex -->
<!-- trace:BUG-2684 | ai:codex -->
<!-- trace:BUG-2684 | ai:claude -->
Standalone and drain implementer launches check free space on the project,
build-target and temporary filesystems before spawning. They refuse below
`[doctor.disk_headroom] min_free_gib` (default 60 GiB), or if measurement fails.
The refusal names the GC preview and apply commands. This is an admission check;
it does not reserve disk space against growth by already-running lanes.
A launch refused below the floor starts no agent, so the pickup rolls back
its worktree, lease and claim and the spec keeps its earlier status. Its queue
rows stay in place with the note `deferred: disk below floor at <time>`, and
the pickup exits 36. A drain stops its batch on that exit without parking the
spec. Nothing relaunches it: the scheduled disk guard only frees space, and the
next ordinary pickup (a filler, a drain wave or `aida queue work <ID>`) admits
the spec once the floor holds. The guard's report and
`.aida/disk-reclaim-ledger.jsonl` keep what its floor reclaim freed, even when
the reclaim restored the floor.

The disk guard checks each additional filesystem holding your home directory,
`~/.aida`, Claude, Codex or Antigravity data, or the temporary directory.
It reports free space below 100 GiB or 15% of capacity, whichever is smaller,
and leaves those disks alone. Set `[doctor.disk_headroom] other_min_free_gib`
to a fixed floor in GiB or use 0 to skip these additional checks.
<!-- trace:BUG-3148 | ai:codex -->

The guard measures 24-hour growth on each filesystem, accounting for space
the guard reclaimed there. One warning lists the disks above
`[doctor.disk_headroom] growth_warn_gib_per_day` (default 30 GiB per day),
fastest first, with their folders. Set it to 0 to disable the warning.
Two disks growing by 20 GiB per day each do not trigger the default warning.

Each filesystem row shows its rate (`growth_gib_per_day` in JSON). A missing
sample for that disk, a capacity change or overlapping reclaims on it can
make its rate unknown (`null`). The separate overall rate still combines
the project and build cache, counting a shared disk once. While no disk has
a rate, the warning uses that combined rate so older history still works
during the first day after an upgrade.
<!-- trace:BUG-3148 | ai:codex -->

Fast-gate failures with explicit ENOSPC diagnostics are reported as
`skipped(disk-full)` without consuming a source repair. Old failure receipts with
those diagnostics receive the same classification; ordinary and unknown failures
remain refusals. An unreadable or dangling sessions directory makes
this inventory partial, marks byte accounting incomplete, and fails
`aida worktree gc --fail-on-findings`.
<!-- trace:BUG-2587 | ai:claude -->
It does not delete by default. After reviewing the preview, an operator
can run `aida worktree gc --apply` at an interactive host terminal; scheduled
and unattended contexts refuse removal. The legacy `--yes --force` combination
also requests removal through the same gate. Unattended scans have a soft budget
and report partial counts plus the number of deferred entries; a partial scheduled
scan routes to the advisor. A runtime cursor resumes after the last inspected path
on the next scheduled scan, so each weekly report advances by its inspected count.
Ad-hoc previews (including piped `--json` runs) start at the sorted inventory
head and leave the weekly cursor unchanged.
Interactive host scans inspect the full inventory.
Byte walks are bounded; incomplete estimates are flagged and do not affect eligibility. Byte totals are lower bounds when estimates are incomplete.
The weekly report replaces the former monthly guard.

A candidate must have no remaining session lease (even a dead-process lease
must first be ended/reaped), no operator or Git worktree lock, no uncommitted
or untracked work. Linked worktrees also retain ignored local state, except
regenerable target output, Python `.pyc` files under `__pycache__`, AIDA runtime
links/caches, notice/onboarding markers and empty sandbox placeholders.
Ignored `.aida/brief.md` and `.aida/events.jsonl` remain protected as work context
and audit evidence, along with notes, holds and review verdicts.
Seat clone probes do not inspect ignored files. All candidates require
no live filesystem holders. The invoking checkout, pool reservations and live pool
owners are retained. Main, default/store branches,
detached checkouts, submodules, and unreadable evidence stay protected. Linked
worktrees qualify when their HEAD is an ancestor of the default branch or an
exact same-repository merged/closed PR head. Seat clones additionally require a
matching host base pin and object-store binding, an exact merged/closed PR head,
and **all local branches, seat-created or moved tags, HEAD and stash entries
covered by host-verified origin evidence**. Tags with the exact same name and
object ID on the host are inherited host history and excluded from seat work;
a secondary remote, a seat-written tracking ref or a host-only branch cannot
excuse unpushed commits. Origin-advertised PR/MR head refs can
cover a published head after a squash merge deletes its source branch. An open
PR on a reused branch prevents the PR-based cleanup proof. Missing forge evidence
retains the tree. GC also conservatively includes every clone tracking ref as
local history to preserve. A stale tracking ref whose commits are no longer
advertised by origin can therefore retain an otherwise eligible clone; the
operator must review and prune stale tracking refs before retrying. GC never
prunes them automatically. <!-- trace:TASK-1222 | ai:codex -->
Reviewer checkouts named `pr-N` resolve GitHub PR N directly;
the response must still match that number, repository and exact checkout HEAD.

Before removal, GC rechecks identity, HEAD, branch, ownership and eligibility,
then uses the existing mailbox-retention and process-holder teardown guards.
Linked local branch refs are compare-deleted only if unchanged and no longer
checked out. The weekly `worktree-lifecycle-gc` scheduled job runs only the
preview (`aida worktree gc --fail-on-findings`), routing counts and byte estimates to the advisor
when candidates need operator review; it never applies cleanup.

**Chains with** — `aida queue work` ([Chapter 3](03-work-autonomy.md)) leases under the hood; `aida session start --launch` is the manual equivalent. After review + merge, `aida session end` tears the worktree down. Cross-reference `aida agent new` for the multi-process launcher.

---

### `aida agent`

**One line** — launch and track real agent processes (Claude / Codex / Antigravity) on a spec.

AGY headless launches request `stream-json` so AIDA can distinguish process
exit from execution evidence. Exit 0 with denied actions, an unresolved tool
error, or missing/malformed terminal evidence reports `AGY outcome: incomplete`
and returns 65. Explicit terminal failure and nonzero process exits remain
failures. A later successful retry of the same tool clears its error; historical
errors remain visible as diagnostics, including with headless tee disabled.
The existing trusted PR/verdict handshake may establish phase completion despite
incomplete execution evidence. A tool's `DONE` state or response prose does not
establish phase completion. Direct/coordinator launches have no such handshake
and fail closed. Quiet coordinators still print the final response; streaming
coordinators retain JSONL output. This evidence grants no sandbox conformance.
<!-- trace:TASK-2838 | ai:codex -->

**Mental model.** `aida agent new <tool>` spawns a *one-shot* agent with project-correct cwd/env, a role, registry tracking, and a startup **context snapshot** — the supervised way to put an agent on work instead of opening a terminal and pasting a prompt. The critical framing in its own help: this lane *does its work, ships a PR, and exits* — it is **not** the orchestrated pipeline. It does not run CI, the reviewer phase, or the merge. For a supervised end-to-end drain (implementer → CI → reviewer → merge → pull), that's `aida queue work <SPEC> --auto-complete` ([Chapter 3](03-work-autonomy.md)), not this.

**Reach for it when** — you want to *dispatch* a bounded agent run: `aida agent new claude --role implementer --spec <spec-id>` spins the worktree+lease and launches Claude already pointed at the work. `aida agent list` (aliases `ls` and `status`) to see what's running; `pause` / `resume` to mark an agent budget-exhausted/rate-limited so brief-time dispatch and `aida status` flag it (without stopping the process).

**Bare `aida` is a shortcut.** Typing `aida` with no arguments at an interactive terminal inside an initialized AIDA project (one with `.aida/config.toml`, a legacy `requirements.db`, or a `.aida-store` worktree) opens the same agent picker as `aida agent new`. When output goes to an agent or a pipe, bare `aida` prints the `aida status` snapshot instead; outside a project, or when stdin is not a terminal, it shows the getting-started menu. `aida status`, `aida help`, and `aida agent new` themselves are unchanged. <!-- trace:TASK-1472 | ai:claude -->

A direct `claude --resume` can restore a conversation without restoring its AIDA
seat. When SessionStart can identify the unheld seat, it warns with the
`aida agent new claude --role <role>` relaunch command and the `--seat <name>`
option that binds the mail seat. `aida agent list` shows the registry seat
binding separately from the role label.
<!-- trace:BUG-2625 | ai:codex -->

**Restoring a crashed seat.** `aida agent new <claude|codex> --rotate --resume
<handle|latest>` restores a seat whose process died. AIDA first proves the old
process gone, then resumes its conversation in the seat's own directory under
its handle and role; later generations start fresh from the handoff. Run `aida
role enter <role>` first: the restored seat takes its permissions from that
grant, not the old one, and its delegated seats from its row (a typed
`--delegate-seat` is not used). A row with none gets what a launch without
`--delegate-seat` gets, every seat your grant delegates, which can be more than
the old seat had: the row cannot tell an empty list from one never recorded.
Restoring a contained claude seat has not been tried yet.
Background tasks of the old process do not come
back. Unread mail to its handle is kept; mail to its role or seat is not handed
over yet. `--no-exec` runs the checks and starts nothing. A conversation opened
by hand outside AIDA is not seen.
<!-- trace:STORY-HOME-1158 | ai:claude -->

Use `aida agent list --mail` for local live agents' `aida mailbox send --to`
addresses. Add `--format json` for the same rows as JSON.

**Scaffolded launch policy.** `aida scaffold` generates
`.aida/launch-profile.toml`, a portable recipe containing symbolic roots rather
than local absolute paths. This is per-clone configuration: the default
deny-by-default `.aida/*` Git ignore rule excludes it, so a fresh clone needs
`aida scaffold` before it has a recipe. When the file is absent, launch previews
omit the root declaration; they still report the verbose seat Git policy.
<!-- trace:STORY-1486 | ai:codex -->

`aida agent new <vendor> --no-exec --verbose` resolves
the recipe into separate writable and read-only root lists. Project source,
Git administrative directories (including the common directory shared by linked
worktrees), project state, store, cache and build output are listed separately.
The project root in this declaration is the Git worktree containing the launch
directory, including an explicit linked-worktree `--cwd` or a subdirectory.
When Git is unavailable, it falls back to the launch directory.
Unavailable Git metadata is reported without
preventing a preview; it never establishes a writable AIDA checkout identity.
An AIDA source checkout is read-only for consumer repositories; it is writable
for AIDA development only when the resolved Git common-directory identities
match. Promoted dev builds resolve their source checkout from the existing
`.promoted` receipt beside the executable and verify repository identity.
Standalone installations without source evidence infer no source checkout. Both
`target/debug/aida` and `target/release/aida` locations are covered without
regenerating the recipe; ordinary approval rules still apply to execution.

Development seats declare Git-write policy; guest and requester seats declare
read-only. A stakeholder parent label can only downgrade the declaration,
including when the child requests a development seat. Explicit-vendor
`--no-exec` previews are reads available to stakeholder seats; actual agent
launches retain the existing stakeholder write gate.
`aida agent new <vendor> --git-read-only` explicitly downgrades the declaration.
With `--verbose` or explicit `--git-read-only`, launches print the mode and reason to stderr; `--no-exec`
previews print them to stdout. `--show-prompt` and `--show-context` omit these
diagnostics. These are declarations, **not enforced Git or filesystem restrictions** on current
adapters, and they grant no seat, delegation or publication authority. This
recipe adds no approval exemptions or bypass flags and does not alter existing
vendor permission settings. Enforcement requires a future backend. Unsupported
recipe versions or malformed recipes refuse. Supported version-1 recipes tolerate
template skew; the binary supplies the declaration semantics.
<!-- trace:STORY-1486 | ai:codex -->

**Native Codex finish.** Git metadata is read-only in a native seat. The
implementer leaves tested edits uncommitted and exits with a handoff listing
changed files, test results and blockers. For standalone `queue work`, the host
publication step runs after the child and test runner exit, while the seat lease
still exists. It commits pending work, merges an updated remote PR head inside
the Git sandbox, and pushes and opens the PR. Conflicts abort the merge and
refuse publication; a concurrent remote update can still make the ordinary
non-force push refuse. A Refs PR retains non-completing commit trailers; unknown
title evidence also uses Refs. Punts and manual holds veto publication. Native
`queue done` reports the branch recorded in the seat lease and defers completion
to the host before committed-only checks. The host must publish before running
queue completion. Operator recovery, after the lane exits, remains
`aida ship <SPEC> --from-seat <clone> --commit-pending '<message> (Refs <SPEC>)'`;
the live-owner check still refuses a competing process.
<!-- trace:TASK-2879 | ai:codex -->

**Don't reach for it when** — you want the full lifecycle driven for you (CI, review, merge) — that's `aida queue work --auto-complete`, not `agent new`. And `pause` does **not** stop a process — it's a *status marker* for dispatch logic; use `aida agent stop` to actually terminate one.

**Cwd and failed setup.** An explicit `--cwd` is used for the child and the
preview. With `--spec`, an inactive lease for that exact directory and role is
re-entered; `--force` does not authorize taking over live work. A fresh explicit
path bypasses pooling. Worktree errors name the requested path, underlying
cause and recovery commands. A refused launch rolls back this attempt's
allocations; existing leases and directories are preserved, and cleanup refuses
a tree with live users. A failed spawn revokes only its newly issued grant.

Advisor and integrator children inherit the validated parent's delegable seats.
For example, a shell entered with `--delegate-seat advisor --delegate-seat
reviewer --delegate-seat implementer` can launch `aida agent new claude --role
advisor --permission-mode auto`; that advisor can then dispatch reviewers and
implementers. Repeat `--delegate-seat` on `agent new` to select a narrower set,
for example `--delegate-seat reviewer`. Requests outside the parent's set refuse
with a role-entry recovery command. Implementer and reviewer children always
have no delegable seats and reject explicit delegation flags. Rotation retains
the selection for every generation. Ended-session resume restores the recorded
explicit selection and validates it against the current parent; legacy records
without a selection inherit the current parent set. Detached Codex launches
honour the same narrowing. Descendant authority expires with its grant
chain and refuses if any ancestor is revoked or no longer authorized.
<!-- trace:BUG-2467 | ai:codex -->

For AIDA delegation, keep the advisor shell's validated parent grant and clear
`AIDA_SESSION_PURPOSE`; the launcher issues the child's own grant. If the grant
was scrubbed, enter the advisor role in a human terminal by evaluating the
output of `aida role enter advisor --delegate-seat implementer` (wrap it in
`eval "$(...)"`), then retry the original launch in that shell. Direct vendor/relay launches still scrub the
advisor grant. An ambient `AIDA_SESSION_ROLE=implementer` alone does not authorize
a delegated launch.
<!-- trace:BUG-2188 BUG-2168 | ai:codex -->

**No grant at a human terminal.** When `aida agent new --role <seat>` (or a
`--spec` launch) runs at an interactive terminal with no seat grant at all, it
first prints what a yes would issue (the launched seat; the parent `advisor`
seat, delegating only that seat; when it expires; that it is one-time, bound to
this launcher and never exported to your shell), then asks: *No parent grant in
this shell. Launch the `<seat>` under a one-time grant from you (operator)?
[Y/n/?]*. Pressing Enter or typing `y` at an interactive terminal with no agent
environment issues the grant and is the proof a person is present. Answering `n`
or ending input (Ctrl-D) issues nothing. Use `?` to see the details again. On yes,
AIDA issues an `advisor` grant
the same way `aida role enter advisor --delegate-seat <seat>` does (your
roster must allow both seats), marked `origin: agent-new-inline` in its grant
record. That grant lasts at most 8 hours (less if `[seat] max_grant_hours` is
lower), is bound to this one `agent new` process, and is never exported to your
shell. The agent gets its own child grant from it as usual. Launching another
agent asks again. On no, the launch is refused with the recovery command above.
The question is never asked when the terminal is not interactive, under
`AIDA_HEADLESS`, inside an agent session (`CLAUDECODE`, `CODEX_*`,
`AIDA_AGENT_*`), inside a contained seat, with `--bg` (a background seat either
cannot carry a grant or needs none), when rotation is active (`--rotate` or
`[agents.<vendor>] rotate = true` on a TTY — a rotating relay must start under
an explicit `aida role enter` grant so a one-time grant stays single-session),
when your roster does not allow `advisor`
or the requested seat (a yes could not launch), or when the shell has a grant
that is invalid, expired, or does not delegate the seat; those cases refuse as
before.
Scripts that want only the refusal pass `--grant-inline no`.
<!-- trace:STORY-2215 | ai:claude -->
<!-- trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity -->

Interactive Codex launches expand portable `/aida-*` invocation lines into
their embedded workflow bodies, including queue pickup, planning, review and
de-risking. Launch previews show the same rendered prompt. If an invocation
has no portable embedded body, AIDA uses Codex's `$aida-*` installed-skill
syntax and instructs the agent to stop and report an unavailable skill rather
than reconstruct its workflow. Ordinary prose and Claude prompts are preserved.
<!-- trace:BUG-2387 | ai:codex -->

**Key options (rationale only).**
- `new <claude|codex|antigravity>` — use `aida agent new agy` as an alias for `aida agent new antigravity`. All vendor subcommands accept the same named launch flags. Codex also accepts a positional spec with `--bg`. `list-roles` enumerates the supported role taxonomy.
- Pass `--effort <LEVEL>` to select a reasoning level supported by Claude, Codex, or Antigravity.
- At a terminal, `aida agent new` without a vendor or level asks for them. Set `ask = false` in the `[agents]` table of `.aida/config.toml` or `.aida/agents.toml` to always take the defaults instead. <!-- trace:STORY-3801 | ai:claude -->
- Unsupported options produce a diagnostic naming the vendor and flag. Codex warns and ignores `--permission-mode`. Antigravity warns and ignores `--permission-mode` and `--model` and refuses `--bg` and `--rotate`. The launcher also refuses `--sandbox` outside Claude, `--bypass-sandbox` on Claude, and `--no-mail-wake`, `--branch`, and `--base` outside Codex. <!-- trace:BUG-2838 | ai:codex -->
- Only rotation defaults the seat to the role. An Antigravity agent waits for mail as the product seat only with `--seat product`. Start it with `aida agent new antigravity --role product --seat product`. Antigravity refuses the advisor seat and cannot rotate yet. The seat runs `aida watch --until-wake --seat product` in the background and starts it again after each wake. If a turn ends fully idle without a wait, the Stop hook reminds the seat once. `aida agent ls` shows the wait in `WAKE` or names the handle below a narrow table when the wait is missing. <!-- trace:STORY-4551 | ai:codex -->
- `new claude --spec <ID>` — creates a scoped worktree + lease *before* launch, so the agent starts already isolated on its spec. An ownership conflict is checked before bypass/resume prompts. To re-enter an inactive same-role lease, pass `--cwd` with its exact owning worktree; the existing session identity is retained. Live or unknown owners, branch/role mismatches, reasoned holds, and an unverified tree-holder scan refuse independent re-entry. Only dispatch immediately following successful fresh setup may warn and proceed when a scan is unverified and finds no holder; visible holders always refuse. Inspect with `aida session leases --all`; do not end the session just to redispatch it. <!-- trace:BUG-2002 | ai:codex -->
- `new <tool> --grant-inline no` — never offer the one-time grant at a terminal that has no seat grant; refuse with the recovery command instead (the default, `auto`, offers it to a person at an interactive terminal). <!-- trace:STORY-2215 | ai:claude -->
- For non-interactive background rework, first set `[agents] confirm_bypass = false` in `~/.aida/config.toml` (trusted project config can still require confirmation). Then run: `aida agent new claude --bg --role implementer --spec <ID> --cwd <WORKTREE> --prompt-file <FILE> --no-resume --permission-mode bypassPermissions`. <!-- trace:BUG-2002 | ai:codex -->
- `new claude --show-context` / `--no-context` — print, or suppress, the launch-context snapshot. The snapshot is a *startup* picture only; a launched agent must keep polling briefs/MCP for work filed after launch.
- `new claude --no-exec` (aliases `--noexec`, `--print-command`) — print the **complete resolved launch contract** (argv, active role, prompt source, the launch-context snapshot path it *would* write, the `AIDA_*` environment the child would see, and which repository guidance files — `CLAUDE.md`/`AGENTS.md` — are present) and exit. A pure dry preview: no process, worktree, lease, status transition, or network sync. Pairs with `--show-context` (the full snapshot *body*, still a preview) and the narrower `--show-prompt` (just the initial message). <!-- trace:TASK-1467 | ai:claude -->
- `new claude --show-prompt` — print only the exact initial prompt that would be sent, labeled `explicit (--prompt/--prompt-file)`, `generated (role launch prompt)` or `none (--no-prompt)`, and exit; same no-side-effects contract as `--no-exec`. <!-- trace:TASK-1467 | ai:claude -->
- `new claude --verbose` — for a launch that actually executes (unlike `--no-exec`, which previews and exits), print launch-time diagnostics before/around spawn: the resolved contract shared with `--no-exec` (agent/client, role, spec/session/name, working directory, prompt source, whether context was injected, guidance files discovered, generated child argv), plus process registration and child exit/result information once the process is running. The initial prompt text and any secret-shaped argv value are always redacted — never printed, with or without `--verbose`. Diagnostics go to stderr; normal (non-verbose) output is unchanged. <!-- trace:TASK-1498 | ai:claude -->
- `new` initial prompt — every launch gets a short **role-aware** first message: with `--spec`, that role's contract for the spec (implementer builds, reviewer evaluates and records a verdict, advisor judges and gates, product grooms and orders, integrator lands the PR mechanically); without `--spec`, an orientation naming the role, its boundary and where to find work. A role file can replace the embedded body with `launch_prompt` / `launch_prompt_spec` (placeholders `{role}`, `{agent}`, `{spec}`). `--prompt` still wins; `--no-prompt` suppresses only this automatic message — `AIDA_SESSION_ROLE` and the launch-context snapshot are unaffected. <!-- trace:STORY-1471 | ai:claude -->
- `new <vendor> --prompt-file <PATH>` — read the initial message from a file instead of the command line, mutually exclusive with `--prompt` and `--no-prompt`. This is the flag an orchestrator should use: a brief passed as `--prompt "$(cat brief.txt)"` through a nested `bash -lc` can lose its quoting, and the launcher would then spawn an interactive agent that sits idle at an empty prompt while the caller blocks on it. An empty or whitespace-only prompt — from either source — now refuses the launch rather than producing that silent idle seat. <!-- trace:BUG-1696 | ai:claude -->
- `new codex --no-mail-wake` — do not wake this session's thread when its own inbox has mail. By default `aida agent new codex` arms the [mail wake](../advanced/codex-mail-wake.md) once the session's SessionStart hook records its thread. `[agents.codex] mail_wake = false` in `agents.toml` makes off the default, and Codex older than 0.164.0 degrades to a warning. `aida agent list` shows the state in its `WAKE` column. <!-- trace:STORY-HOME-096 | ai:claude -->
- `new <vendor> --role implementer` (no `--spec`) — launches another member of the **implementer pool**: any number of generic implementers, of any vendor, may run per repo, each with its own handle and mail inbox. Exclusivity applies only where it matters — the spec claim/lease when a member picks up work, so two members never hold the same spec. Mail addressed to the role (`--to implementer`) is taken by exactly one member; mail to a handle reaches only that agent. `aida agent list` lists the pool (handle, role, spec — `(none)` while idle). Advisor, product, integrator and reviewer stay one per scope; their refusal is checked before the bypass and resume prompts and names the fix (`--spec <ID>` for a spec-scoped role). At a terminal, a refused spec-scoped launch (a reviewer, or an implementer whose `--spec` is already held) offers the approved, unclaimed specs queued for its role and launches on the one you pick; headless or piped launches just refuse. `--resume <id|latest>` reopens the ended agent in its own scope and skips this check. <!-- trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude -->
- `new <vendor> --no-duplicate-check` — skip the same-vendor/same-role singleton check entirely, including on the new-launch path. The escape hatch when the live holder of a role is itself wedged and you need a second seat anyway. `--allow-duplicate` is the narrower flag: it drops the confirmation prompt but still lets the check refuse. <!-- trace:BUG-1697 | ai:claude -->
- `[agents] mcp` in `agents.toml` — which AIDA surface a supervised seat gets: `off` (the default — no MCP servers, the `aida` CLI is the surface), `aida` (attach only AIDA's own `aida mcp-serve` definition), or `native` (inject nothing; the vendor's own MCP configuration applies). The default is `off` because a controlled 72-cell measurement put MCP at ~1.8–2x the CLI's token cost for identical or worse task success, and traced the overhead to the protocol's per-call structure rather than a one-off upfront-schema tax. `off` and `aida` both suppress Claude Code's project-MCP trust prompt, since neither consults the repository's `.mcp.json` — so a checkout cannot smuggle a command in under the name `aida`. Same user-base-then-project precedence as `bypass`/`contained`; an unrecognised value fails the launch rather than falling back. Only Claude Code exposes launch-time MCP flags, so for codex and antigravity MCP stays configured in their own files and this knob cannot enforce a surface at launch. <!-- trace:TASK-1558 | ai:claude -->
- `new claude --bg` — detach to Claude Code's background supervisor (`claude --bg`); the session shows up in `claude agents` and `aida status`, and with `--spec` the captured sessionId is recorded on the lease so the cross-substrate view links them.
- `new codex --role <implementer|reviewer> --bg <SPEC>` (or `--spec <SPEC>`; both forms must agree) — start a **detached Codex lane**: a fresh `codex exec` worker in the spec's own worktree and lease, with its **own child grant** (your role shell's grant must delegate the seat; `--bg` never offers a one-time inline grant). It runs only in Codex's native sandbox (`[agents] contained = true` plus the reviewed default-branch `[contained.vendors] codex = "native"`), reported as `native sandbox, not AIDA-contained`; any bypass, raw sandbox/approval override or `--no-default-flags` is refused, never downgraded. An AIDA supervisor process owns the worker after `aida agent new` returns: it binds the grant to the worker's exact process, records it on the lease, in the authorship ledger and in `aida agent ls`/`aida ps`, waits for it, and on exit ends its row and revokes its grant (the worktree, branch and lease stay). The command prints an **attempt id** and says `accepted` when the worker started — not when the work completed. `aida agent launch-status <ATTEMPT>` shows the attempt (read-only); its output log lives in a private directory under `~/.aida/launch-attempts/`. A second driver for the same role and spec — any vendor, foreground or detached, `aida session start --owns`, `aida queue work` (drain and burndown launches), `aida claim`, a resume, and the `aida role enter` resume picker, including `--force`/`--no-duplicate-check` — is refused while an attempt holds the scope; the check runs inside the same lock as the lease write, so the two can never both start. An unreadable attempt record holds the scope it names; one whose scope cannot be read at all holds every scope only while something may still run for it. Inspect an UNKNOWN attempt with `aida agent launch-status <ATTEMPT>` to see the read failure and which scope it holds. If attribution is incomplete, the reservation persists even after the recorded processes exit. A transfer that lost the original dispatcher identity cannot be cleared by a process scan. New receipts preserve that identity across transfer. Ordinary recovery (`aida agent recover-launch <ATTEMPT>`) requires a readable receipt and evidence that the attempt is idle. To retire an unreadable receipt, `aida agent recover-launch <ATTEMPT> --retire-unknown` requires complete dispatcher, owner, worker, supervisor and worktree attribution and a fresh scan that rules out occupancy by attempt ID, process group, session and worktree. Retirement keeps the receipt as evidence. Finished attempt records are pruned after 14 days, keeping at most the newest 64. `--rotate`, `--resume` and `--no-prompt` are refused with `--bg`. Mail wake is `unsupported` for a detached exec lane: the worker reads its inbox on its next turn. <!-- trace:STORY-2254 | ai:claude -->
- `new codex --bg <SPEC> --branch <BRANCH> [--base <REF>]` — put the detached lane's new worktree on BRANCH. An existing branch (local or on origin) is checked out; a new one forks from `--base` (default: the project's default branch). Both flags need `--bg`. A lease that already owns the spec is re-entered as it is, so a launch naming a different branch than that lease's is refused. `aida dispatch` uses them for a Codex `take` (the PR's branch) or `impl` (the requested branch, from the default branch), and a `take`/`impl` request that names no vendor runs on the project's configured vendor (`[orchestrator] headless_vendor`, then `[agents] vendor`). A Codex lane needs a seat grant to delegate to its worker, so it runs under `aida dispatch serve` from a role-entered terminal; the scheduled `dispatch tick` refuses it. The request is `done` once the detached worker is accepted, so `dispatch serve` never waits on the model. <!-- trace:BUG-2390 | ai:claude -->
- `new claude --rotate` (or `[agents.claude] rotate = true` in `agents.toml`) — supervise the session across **context rotations**. When the session exits after writing a fresh seat handoff (`aida session handoff --seat <seat> --write -`), the launcher relaunches Claude in the same worktree under the **same handle, lease and mail recipient**, and the relaunched session's SessionStart loads exactly that handoff file (checked against its written stamp; a newer handoff another session wrote to the same seat's `latest.md` never replaces it, and a missing or rewritten file loads nothing, with a one-line reason). A launch without `--role` rotates on the agent-type seat (`claude`), and the session's `aida session handoff` commands use that seat by default. The `agents.toml` default applies only when stdin is a terminal: a scripted or piped launch rotates only with an explicit `--rotate`. A supervised launch without `--resume` starts a new session and skips the resume picker; `--rotate --resume` restores a crashed seat (see **Restoring a crashed seat**); the `agents.toml` default is simply off for a resumed session. Ctrl-C during the countdown ends the run, releases its lease and exits 130. A handoff counts only when it carries this session's own handle and seeded session id, so a sibling seat's or an older session's handoff never triggers a relaunch. A 5 s `relaunching <handle> #N in 5s, Ctrl-C to stop` countdown runs first. The run stops for real on an exit with no fresh handoff, on `aida session handoff --write - --final`, on an exit within 60 s with no handoff (reported as a crash), or after 3 relaunches in 10 minutes. A relay run holds the handle in the gap between generations, so mail sent then reaches the next generation. The launcher records itself as the lease's live process for the whole run. `aida agent ls` shows a rotated session as `<handle> #N` with its last rotation time, and how AIDA contained the current generation of a rotating session (`containment:aida`, `containment:native` for Codex's own sandbox, or `containment:not by AIDA`, where the vendor's own settings can still contain it); and a non-advisor seat's advisor hello names its generation and the session it replaced; every hello from one handle continues one advisor thread (`aida-hello-<handle>`). `new codex --rotate` (or `[agents.codex] rotate = true`) works the same way under the same handle, lease and worktree. Codex takes no seeded session id, so its handoff counts once it carries the thread id the Codex SessionStart hook recorded for that generation; before the thread is known, a handoff counts when it carries the session's handle and was written after the launch. Each Codex generation gets its own mail wake, which its hook arms once it records the thread. Antigravity, `--bg` and headless lanes do not rotate. <!-- trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude --> <!-- trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude -->
  At relaunch, a rotating Claude seat outside a spec lane can drop bypass flags that its launch settings supplied and no longer request, can never take on a looser posture, and needs a new start to apply a change to `contained`. <!-- trace:BUG-2996 | ai:codex -->
- **Relay grant expiry** (`--rotate` with `--role`) — each generation's seat grant is minted from the grant the launching shell holds, so the relay can rotate only while that grant is valid. A supervised session's SessionStart banner prints `PARENT GRANT <seat> · <time left> · expires <time>` beside the mandate line, whatever the session's own seat. From 2 hours before expiry the banner adds the renewal command, the statusline role segment reads `(parent grant expires in 42m)`, `aida doctor` reports it under `seat-grant`, and the relay mails the `advisor` and `product` seats once. Once the grant has expired the relay does not end the session at a turn boundary and does not exit: it keeps the session (or, when the session had already exited, the handle and lease), prints the renewal command, mails both seats, and checks again every few seconds. The command is `aida role enter <seat> --delegate-seat <seat>… --bind-pid <pid>`, run by a human in any terminal; `<pid>` is the shell the relay runs under, which lets the relay present the renewed grant. The relay then finds the renewed grant (same person and seat, issued later, delegating the seat, accepted by the ordinary grant check for the relay's own process) and continues the rotation. A relay that itself runs under a delegated grant (one started from inside another agent session) also keeps its session, but is not renewed in place: after the renewal, start the seat again from its launcher. Ctrl-C while the relay waits ends the run and releases its lease. <!-- trace:BUG-2585 | ai:claude -->

Rotation supervisors automatically archive ended registry rows and retired handle
reservations before binding a generation, retaining resume and mail history. An
allocation-record-budget refusal triggers safe agent GC and one retry. Allocation
scans retain record and per-file byte limits; filesystem latency alone does not
exhaust their budget. A refused generation binding or ownership check persists
its diagnostic in the relay's terminal record. `aida agent list`, the
`relay-stall` doctor check, and the shared blocked-seat status report it until a
successor binds the same handle. Unresolved faults stay in the live relay index;
a successful successor resolves them and ordinary relay maintenance archives the
original diagnostic. Ordinary agent listings also archive ended registry and
retired reservation history automatically.
<!-- trace:BUG-2639 | ai:codex -->


  Once a supervised session receives its context-ceiling notice, a handoff written **after that notice by the same session** lets the launcher end the vendor at its next Stop boundary and relaunch automatically. Finish the response after writing the handoff; no manual exit is needed. The managed `aida-capture-prompt.sh` Stop relay must be refreshed in existing projects. The launcher pins the child with a Linux pidfd, sends TERM, then KILL after two seconds if needed; goal/Stop decisions cannot veto it. Without pidfd support, a known native session ID, a fresh handoff, or the Stop relay, automatic termination stays disabled (ordinary relaunch-on-exit still works). A pre-notice handoff or a handoff written with `aida session handoff --write - --final` never triggers automatic termination.

  The Stop relay appends bounded recent goal-tool evidence and a best-effort local procfs list of processes sharing the outgoing grant to the matched handoff. It does not rebind processes or transfer a vendor's private goal database. Include the active goal explicitly in your handoff; missing/truncated transcript evidence is reported as unknown and the new session must recover it before continuing. The process list contains PIDs and command names, never environment values or command arguments; unreadable processes can be absent. Restart required watchers under the new grant. The authored handoff retains its 16 KB cap; automatic context adds at most roughly 8 KB. <!-- trace:STORY-2653 | ai:codex -->

- `new claude --permission-mode` / `--sandbox` — the same faithful-launcher posture as `session new`: omit for native (prompts), opt in explicitly, or `--sandbox` for contained mode.
- With trusted `[contained.vendors] claude = "aida"`, contained `new claude --bg` uses an AIDA-owned detached supervisor running foreground print-mode Claude inside the shared wrapper. Dispatch succeeds only after receipt acceptance, binding the worker's own grant, registry registration and barrier release. The supervisor owns wrapper state, signals and grant revocation through exit. The returned attempt UUID selects `aida agent logs <attempt>` (snapshot) and `aida agent attach <attempt>` (read-only log follow; Ctrl+C detaches). Logs live under `.aida/claude-background/<attempt>/` in the launch project. `claude attach` is unavailable for these sessions: use AIDA attach or logs. AIDA reports this hint only when composing a vendor attach subcommand; invoking the vendor binary directly is outside AIDA interception. Rotation and resume remain refused. When the opt-in is unset, the existing native `claude --bg` path and vendor attach/log commands are unchanged. <!-- trace:TASK-3219 | ai:codex -->
- Presentation env is NOT inherited — `AIDA_OUTPUT_FORMAT`, `AIDA_AGENT_OUTPUT`, `AIDA_GLYPHS`, `AIDA_QUIET`, and `AIDA_PUSH_QUIET` are how *your* shell wants output rendered, not how the spawned agent's shell should render — so every launch (direct, `--bg`, and any `[contained] os_wrap`-wrapped launch, across `claude`/`codex`/`agy`) strips them by default and lets the child decide its own output mode from its own TTY/piping. `[agents] inherit_env = ["AIDA_GLYPHS", …]` in `agents.toml` (same user-base/project precedence as `bypass`/`contained`) is the explicit, named opt-in when you genuinely want one preserved. `new --no-exec` and `--show-context` both print a `presentation_env:` / `Presentation env:` line naming exactly what was stripped and what was kept, so an intentional inheritance is never silent.
- `new` (no `--role`, interactive) — without a spec, a valid direct grant from `aida role enter` selects its seat and prints `role: <role> (from aida role enter)` on stderr. The grant must delegate that seat. Otherwise the role picker's cursor starts on your active shell role (`AIDA_SESSION_ROLE`, e.g. from `aida role enter`) when it's in the project's role list, falling back to `implementer` otherwise; a non-interactive launch with no `--role` still always defaults to `implementer`. A launch never asks for a description: give one with `--description`, or later with `aida agent describe`; a restore keeps the crashed seat's. <!-- trace:TASK-1462 | ai:claude --> <!-- trace:BUG-3037 | ai:claude --> <!-- trace:STORY-4486 | ai:codex -->
- `list` (aliases `ls` and `status`) — reports each registered seat as `busy` or `idle`. `busy` means this seat has work in flight; `idle` means its own process tree shows none. The evidence is the *age* of the seat's descendant processes, which leaves one case deliberately uncounted: a build the seat launched **detached** and then stopped attending to, whose start predates the seat's last heartbeat. So `idle` means "this seat has nothing in flight", not "nothing is running under this seat". The window is bounded the other way — a descendant that started after the last heartbeat keeps the seat `busy` for as long as it runs, however long that is. <!-- trace:BUG-1726 | ai:claude -->
- `stop` — terminates the **registered seat pids only**, and signals no descendants: there is no process-group kill and no descendant walk on this path, so a `cargo`/`rustc` child the seat started is reparented to init and runs to completion. This is what makes a stale `idle` benign — such a build is *stranded*, never killed — but stranded is not free: an ownerless build still holds one of the host's cargo slots, with no seat left to read its result. After stopping a seat, check for leftover children yourself. <!-- trace:BUG-1726 | ai:claude -->
- `pause` / `resume` — budget/rate-limit signalling for the fleet, distinct from `stop` (which terminates).

### `aida agent logs`

Print a snapshot of an AIDA-supervised background attempt's output:

```bash
aida agent logs <attempt>
```

The attempt must be the canonical UUID returned by dispatch. Unknown attempts,
linked directories and logs, and directories or logs readable by other users
are refused. At a terminal, valid UTF-8 text, tabs and newlines are preserved; other C0 controls, DEL, C1 controls and invalid UTF-8 bytes are displayed as `\xNN` byte escapes so worker output cannot issue terminal commands. Incomplete UTF-8 sequences are carried across reads and escaped at the end of the log. Redirected output preserves the original bytes. This command has no command-specific flags.

### `aida agent attach`

Follow the same log until the supervisor records its terminal result:

```bash
aida agent attach <attempt>
```

This is read-only log streaming; Ctrl+C detaches. A dead supervisor without a
terminal result produces a diagnostic after the available log output. This
command has no command-specific flags and uses the same private-attempt checks
as logs. The final worker output is drained after observing the terminal marker.

Attempts are retained for manual inspection; automatic pruning is not enabled.
To reclaim space, remove an individual `.aida/claude-background/<attempt>/`
directory only after its `ended` file exists and after saving any logs needed
for diagnosis. Keep active attempts. For an attempt without a terminal result,
first diagnose the failure and confirm that its recorded supervisor and worker
have stopped and its launch resources have been recovered before removing it;
retain the directory whenever ownership is uncertain.
<!-- trace:TASK-3219 | ai:codex -->

**Gotchas.** The startup context snapshot is *not* live — it's a point-in-time brief; an agent that only reads it will miss anything filed after it launched. The "one-shot, ships-a-PR-and-exits" lane is easy to mistake for the orchestrated drain — they are different tools with different guarantees. And `idle` describes the *seat*, not the machine: a detached build the seat started before its last heartbeat keeps running — and survives `aida agent stop` — while the seat reads `idle`.

**Chains with** — `aida brief` files the assignment, `aida agent new` launches the agent to pick it up; `aida session leases` / `aida agent list` show the result running. For the full reviewed pipeline instead, `aida queue work --auto-complete`.

---

### `aida advisor`

**One line** — register the live advisor session, and run its presence-gated maintenance loops.

**Mental model.** The advisor seat is the persistent live Claude session wearing the advisor hat (by convention, one per project today); `aida advisor` is the seam that lets the rest of the system *find* it and run its maintenance loops. `aida advisor register` writes `~/.aida/advisor.toml` recording the current Claude session as the live advisor — and that one fact changes how *every* headless advisor pass boots:

- **Registered** → the pass **forks from your live session** (copy-then-resume its transcript) so it inherits your *full in-flight context* — ~$0.03 warm. This is the good path, and it applies to **both** the `--no-human=both` *in-drain escalation tier* (when an implementer punts mid-drain) **and** the `aida advisor watch` away-loop.
- **Not registered** → the pass **cold-boots** a fresh headless advisor: same model, but only the *persistent* substrate (memory, CLAUDE.md, discipline, spec graph), none of your conversation. Cold-boot is the *fallback*, not the default.

So registration is what turns "a stranger handles the punt" into "your advisor, with everything it knows, handles it" — across the board, in-drain and away alike. Beyond registration, the family carries the advisor's *operational* loops: a situational dashboard, the watch loop, and recurring scheduled tasks.

**Reach for it when**
- `aida advisor register` — at the start of a live advisor session, so headless escalations can fork *you* instead of a cold boot. `unregister` to clear it (idempotent).
- `aida advisor status` — the advisor's read-only dashboard: one screen of counts (intake drafts, pending decisions, findings, backlog, queue depth, live sessions), each row pointing at the command to act on it. The "what needs my attention?" entry point for the advisor seat.
- `aida advisor watch` — while you're `away`, periodically fork the live session and run a bounded garden + mailbox-triage + escalate pass headless. The "keep gardening while I'm gone, but only safe work" loop.
- `aida advisor schedule` — register recurring maintenance/research tasks that land in the queue on a cadence (no daemon — they fire on `aida pull`).

**Don't reach for it when** — you want a *fresh* headless advisor regardless of context: just don't register (the orchestrator cold-boots when no live advisor is on file). And `watch` is opt-in by invocation and presence-gated — don't run it expecting it to act aggressively; `--triage-only` makes the fork *surface* mailbox items without acting on them.

**Key options (rationale only).**
- `register --uuid` — defaults to `$CLAUDE_CODE_SESSION_ID` (Claude sets it every session), so the bare `register` is usually right; pass `--uuid` only to register a *specific* session id.
- `status --json` / `--registration` — `--json` for machine consumers; `--registration` narrows to just the live-advisor block (back-compat for muscle memory and scripts that predate the full dashboard).
- `watch --dry-run` / `--once` / `--triage-only` — `--dry-run` previews each tick's decision *and the estimated fork cost* without forking (a warm fork is ~$0.03 but accrues over a long away window, so the preview matters); `--once` is the cron-friendly single tick; `--triage-only` is the conservative "surface, don't act" mode. `--fork-interval` / `--poll-interval` tune cost vs responsiveness.
- `schedule add` / `list` / `enable` / `disable` / `remove` / `run` — the no-daemon scheduler: due schedules fire on every `aida pull`; `run` force-fires now (the same logic `pull` uses).
- `handoff --to <project> --focus <topic>` — generate a checked-in advisor handoff brief for a *sibling* project: a dated Markdown template (parent identity auto-filled, strategic sections as placeholders the operator authors). The cross-project knowledge-transfer surface.

**Gotchas.** Registration is the switch, and it governs *both* headless paths the same way: with a live advisor registered, the `--no-human=both` in-drain escalation tier *and* `aida advisor watch` both **fork** from your context; with none registered, both **cold-boot** a stranger. An unregistered advisor session silently gets the worse path everywhere — so `aida advisor register` at the start of a live advisor session is the cheap, high-leverage habit. The watch forks aren't free (~$0.03 warm each over the away window) — `--dry-run` previews the cost. (The "two verdicts fire" double-run is *calibration mode* only, not normal operation.)

**Chains with** — `aida advisor register` pairs with the headless drain ([Chapter 3](03-work-autonomy.md), `--no-human=both`); `aida advisor watch` is gated by the away/home presence verbs (Chapter 3); `aida advisor status` is the advisor seat's daily entry point alongside `aida status` ([Chapter 8](08-reporting.md)).

---

### `aida brief`

**One line** — route a pickup assignment to a specific agent, without sharing scrollback.

**Mental model.** A brief is a *one-directional* "here's your next thing to work" note, written by the operator (or advisor) to a named agent, landing as a file under `.aida/agent-briefs/<agent>/`. It exists because a fleet of agents can't share one terminal's scrollback — the brief is how an assignment reaches an agent that wasn't in the room when you decided it. The agent reads it (`read`), works it, and `ack`s it so it stops re-appearing. Briefs are *runtime, per-clone* state; the equivalent MCP tools (`list_briefs` / `read_brief` / `ack_brief`) let MCP-speaking agents do the same without the CLI.

**Reach for it when** — assigning bounded work to a specific agent (`aida brief codex <spec-id> --note "..."`); checking what's pending for an agent (`aida brief list --for-agent codex`); an agent reading or acknowledging its queue.

**Don't reach for it when** — you want a *conversation* (two-way, threaded) — that's `aida mailbox`, not a brief. A brief is fire-and-forget assignment; the mailbox is dialogue. And don't rely on a brief to *interrupt* an idle agent unless you mark it `--notify` (otherwise it's FYI-only and waits to be polled).

**Key options (rationale only).**
- `--note` — operator context for the pickup; `-` reads a multi-line note from stdin (for anything past a one-liner).
- `--notify` — mark the brief *urgent*: writes a `.pending` sentinel so an idle agent's `aida status` / statusline surfaces it without a heartbeat. Omit it for FYI briefs that shouldn't interrupt — the flag *is* the interrupt/no-interrupt choice.
- `--depends-on <SPEC-ID>` — gate the brief behind another spec landing first; the ordering hint for chained assignments.
- `--as-deep-link` — print a `claude-cli://open` deep link so a click opens Claude Code in the spec's worktree with the pickup prompt pre-loaded, eliminating the paste step (needs a recent Claude Code for the URL scheme).
- `list --for-agent` / `--include-acked` — narrow to one agent, or include already-acked briefs (for audit; the default hides them).

**Gotchas.** A brief without `--notify` is *passive* — it sits until the agent polls; if you expected an idle agent to wake on it, you wanted `--notify`. Briefs are per-clone runtime state, not synced specs — they live in the working tree, not the orphan store.

**Chains with** — file a brief, then `aida agent new` launches (or an already-running agent polls) to pick it up; the agent `ack`s it on completion. For two-way coordination instead, `aida mailbox`.

---

### `aida mailbox`

**One line** — peer↔peer messaging between agents (send / inbox / thread), durable across clones.

**Mental model.** Where a *brief* is operator→agent assignment, the **mailbox** is agent↔agent *conversation* — threaded messages addressed to a peer (or broadcast to all), with an inbox, threads, retract/delete, and a git-canonical sync. It's the channel a fleet uses to say "I'm taking the auth specs, you take storage" or "heads up, my PR touches your file." Two layers: a fast *local* layer for the working session, and `aida mailbox sync` which digests that local layer into the durable orphan-branch store so messages are replayable and shareable across clones. The operator views (`list` / `inbox --all`) give a fleet-wide read without being a participant.

Contained launches create and grant the shared `.aida/mailbox/` directory before sandbox startup. The rest of the main checkout's `.aida/` state remains outside that grant. A failed send names the message path and the filesystem error. Restart an existing contained session to receive the new binding. <!-- trace:BUG-2218 | ai:codex -->

**Advisor handshake.** An agent started by `aida agent new` with its own handle, in any role but advisor, mails the `advisor` role once, at session start. A child that only inherited a parent's identity, and a headless `aida queue work` child, send no hello. The hello names its handle, role, spec and worktree or clone path. With no registered advisor (no live advisor row in the agent registry), the hello is queued for the role and the agent is told `no registered advisor; hello queued`, with the check to run. The handshake confirms liveness from a running agent registered with the advisor role. The doctor report lists advisor grants separately because supporting shells can also hold them. Each prompt refreshes the session's registry row and registers the session again when its row is missing. An advisor's per-turn hook lists the hellos still waiting. Reading them with `aida mailbox inbox` (or MCP `read_inbox` with `mark_seen`) acks each one with a reply to the sender's handle. If no ack arrives within `[mailbox] handshake_timeout_mins` (10 by default), the agent's per-turn notice and `aida agent ls` show `advisor unreachable: <reason>`. `aida doctor` (category `advisor-handshake`) names the mailbox the hello was written to, for example a seat clone's local mailbox that the primary inbox does not read. `aida doctor check advisor-handshake` lists registered advisors, advisor grant holders when registration is missing, and each recent hello's state. When no advisor is running, it shows the last advisor seat and recorded exit time when available, plus the rotate relay's status. A matched non-final rotation handoff with evidence that the advisor process exited without a running relay triggers an operator alert on the next scheduled `aida notify check`. The alert uses the seat-health delivery and reminder policy. <!-- trace:BUG-2638 | ai:codex --> `aida mailbox hello` shows the same status on demand. Turn the handshake off with `[mailbox] advisor_handshake = false`, or for one session with `AIDA_ADVISOR_HANDSHAKE=0`. <!-- trace:STORY-B6B1278890774EF993D2EBC327862470-100 | ai:claude --> <!-- trace:BUG-B6B1278890774EF993D2EBC327862470-151 | ai:claude -->

**Reach for it when** — agents coordinating directly: `aida mailbox send "..." --to codex` (or `--broadcast`), `aida mailbox inbox` to read (which marks it seen), `aida mailbox thread` to see a full conversation. The operator's `aida mailbox list` for "who has mail waiting, who has unread/urgent."

Explicit sends and comment mentions resolve against live named agents, role/vendor readers, and known people. Unknown or dead agent recipients refuse before creating mail. Role/vendor sends report the current live readers and warn when several can read the shared inbox; confirmed zero-reader sends refuse. If PID namespaces differ or liveness cannot be observed, an entry counts as an unverified reader only while its `last_active_at` is within the past 24 hours. Stale entries and entries without that heartbeat do not count. Delivery to fresh unverified readers continues to the durable inbox with a notice separating live and unverified readers. Notices list at most five names, live readers first, then report how many more remain. Sending never deletes or rewrites registry records. Instead, `aida agent gc`, `aida agent list` and each session's start hook mark a retained resumable record ended once its process is observably gone, so a finished session stops counting as an unverified reader. Only the start hook always runs outside the command sandbox. `gc` and `list` run wherever they are invoked, and from a sandboxed shell they skip rows whose processes they cannot observe, so ending host rows needs a host-side `aida agent gc`. <!-- trace:TASK-2238 | ai:claude --> Garbage collection never prunes or ends a record whose PID namespace it cannot observe. Human inboxes remain addressable without a running agent. A role wins over a same-named person; use `person:<name>` to address that person explicitly. Refused sends can instead reach a known person with `--to person:<name>` or leave a spec comment with `aida comment add <SPEC>`. The hint names the operator only when `AIDA_USER` resolves to a known person, or exactly one person holds an explicit `operator` seat in the team roster (`registry/team.toml`). Otherwise it names no recipient. It never falls back to an arbitrary catalog person. Mention-drop warnings suggest contacting the operator, without suggesting another comment command. Historical inbox inspection remains available after an agent ends.

Antigravity installs the mailbox relay on both `SessionStart` and `PreInvocation`.
The latter consumes the native `conversationId` payload and wraps the
non-marking `mailbox notice` output in an `injectSteps` system message, so
handle-addressed mail appears on the next model invocation. SessionStart
keeps the `awaiting --notice` path that registers the raw client. Notices leave mail unread; `aida mailbox inbox` acknowledges
it. Raw clients resolve their startup-registered handle from their nearest
vendor process, ahead of potentially inherited vendor/session variables.
Native session evidence remains the fallback inside a PID namespace where
the host client process is invisible.
Once registered, a raw child's default inbox and notices use its own handle
for private mail. Inherited `AIDA_USER`, `AIDA_HANDLE` and `AIDA_AGENT_NAME`
cannot add a parent's private inbox or acknowledge its messages. A cataloged
human `AIDA_USER` remains an additional inbox; session role and vendor inboxes
remain shared audiences. This mail filtering does not change the principal
used for grants or queue ownership. <!-- trace:STORY-1843 | ai:codex -->
Refresh existing wiring with `aida init --force` to install the turn handler.
<!-- trace:STORY-1843.ac0eef56 | ai:codex -->

Headless children scrub parent session identity before receiving their own
handle and launch token. Failed spawns release their unbound reservation;
successful spawns retain it while the child starts. Generated handles use
persisted monotonic counters and at most 64 candidate probes. Allocation
scans cap each directory at 4,096 entries, 64 KiB per record and 250 ms;
namespace-lock acquisition also caps its wait at 250 ms. Exhaustion refuses
allocation rather than ignoring possible owners. Run `aida agent gc` on the
host to collect expired reservations with no live or recently unverified
holder. GC archives them under `handles/retired/` and retains a native-session
index for resume. Archived spellings and their mail remain intact and are
never issued to a new generated recipient. `--dry-run` reports the count
without moving records. GC also archives ended registry rows under `agents/retired/`, preserving
history and resume views while removing them from allocation scans.
SessionStart does not perform either archive sweep.
<!-- trace:STORY-1843 | ai:codex -->

An invalid or unreadable individual agent record produces a warning while other inboxes remain available. Role, vendor, and person catalog names retain their meaning when an older agent uses the same name; addressing that agent by ID does not grant it the reserved inbox.
<!-- trace:STORY-1843 | ai:codex -->

**Don't reach for it when** — you're *assigning* work rather than discussing it — that's `aida brief` (one-directional, with `aida brief --notify` for urgency). And don't expect a message to survive a fresh clone until you `aida mailbox sync` — the local layer is per-clone until digested into the store.

**Key options (rationale only).**
<!-- trace:TASK-176 | ai:codex -->
- `send --to` vs `--broadcast` — single recipient or everyone; mutually the two addressing modes (omit `--to` and pass `--broadcast` to reach all).
- `aida mailbox send <BODY>` vs `aida mailbox send --body-file <path>` vs `aida mailbox send --stdin` — exactly one body source. Prefer `--body-file` or `--stdin` for rich multi-line agent notes so the shell cannot expand backticks or `$()` before AIDA receives the message.
- `send --thread` / `--in-reply-to` — attach to an existing conversation rather than starting a new thread; how a back-and-forth stays grouped.
- `send --urgent` — surface out-of-band (statusline nag) instead of sitting unseen in a chronological inbox. Lightweight: normal-vs-urgent only, the same interrupt/no-interrupt choice `brief --notify` makes.
- `send --from` — override the sender id (default is this shell's agent/user identity); for when you're sending on another identity's behalf.
- `inbox --all` — the operator-wide read-only view across *every* agent, distinct from a single agent's `inbox` (which marks that agent's mail seen).
- `sync` — digest local → git-canonical store and commit on the orphan branch; idempotent. The durability/shareability step; until you run it, messages are local-only.
- `retract` vs `delete` — `retract` leaves a withdrawn *tombstone* visible in views (you take back what you said, transparently); `delete` removes it with a marker so sync won't resurrect it. Different intents: walk-it-back vs erase.

**Gotchas.** Reading an `inbox` *marks it seen* — that's a side effect, so use `inbox --all` (read-only, operator view) when you want to peek without clearing unread state. And the local-vs-synced split surprises people: a message is durable and cross-clone only *after* `aida mailbox sync`.

`aida mailbox migrate --dry-run` previews legacy mailbox reconciliation. Add `--json` for the versioned report. It inventories local and canonical messages, original read-state filenames and timestamps, unresolved recipients, divergent copies of message IDs, and read-state filename collisions. Message bodies are omitted. Malformed or unsupported inputs and observed mailbox changes refuse the preview rather than silently skipping evidence.

The report's fingerprint covers mailbox and read-state content; recipient liveness is sampled advisory information. Historical shared group watermarks cannot reconstruct private acknowledgements. The command does not assign recipient UUIDs, acknowledge mail, rewrite messages or enable a new layout. Write-mode migration is unavailable pending advisor review of the real-store report and compatibility policy.
<!-- trace:STORY-1843 | ai:codex -->

#### Mail retention when a worktree goes

Removing, resetting or reusing a worktree first moves its local mailbox (messages, read receipts and watermarks) into a private retention area under the repository's Git directory. This applies to `aida session end`, pool return and reuse, `aida worktree pool destroy`, `aida worktree gc` and `dismiss`, reaps and doctor heals, and seat-clone teardown. The next occupant of a reused tree starts with an empty mailbox. Retained mail is kept, not acknowledged or archived.

If the mail cannot be retained safely, the worktree is kept. In that case the session is not ended: its lease, claim and manifest stay, and the lease is marked `ending_retained_at`. Only its grant is revoked. `aida ps`, `aida session list` and the doctor show such a session as `ending-retained`, neither active nor cleaned up. Retry once the cause is fixed.

A worktree whose mail cannot be fenced is always kept, even when its mailbox looks empty: a seat clone with no verified host binding to its main checkout, or a worktree outside any Git repository the host can verify.

A worktree whose mailbox holds mail is kept until an operator records that every AIDA process on the machine that can write mail takes a write permit. Run `aida mailbox retention activate --dry-run` to see where that stands; add `--json` for the report. It lists each running `aida` process and any legacy server process that can still write mail and whether it runs this build. The report is incomplete, and nothing can be recorded, when it runs inside a container's pid namespace or cannot read a process's command line. When the report shows every writer taking a permit, run `aida mailbox retention activate` from an interactive terminal to record it. The command re-runs the scan and refuses for agents. A worktree with an empty mailbox is not affected.

The human dry-run report also names an unverified writer's owning systemd service
when `/proc/<pid>/cgroup` identifies one, and prints its restart command. After
swapping the live binaries, `aida dev build` promotion and `aida dev rollback`
restart every enabled `aida-mail-wake-*.service` user unit, including units for
other projects, and report each result. Promotion does this before re-checking
retention activation. A failed service restart prints a command to retry; the
binary swap has already completed. Build-only runs leave services alone.
<!-- trace:BUG-2424 | ai:codex -->

The record names the source build that made it: the version and git commit. A new build from the same source honours the record. A build from a different commit (after an upgrade or `aida dev rollback`) does not: the report then says the activation was recorded by a different build, and the refusal names both builds. Run `aida mailbox retention activate` again with the new build.

The dry run also lists mailbox leftovers. Reusing a worktree moves its emptied mailbox aside to `.aida/.mailbox-tomb-<id>/` before removing it. If a message lands there in that window and cannot be put back, the directory is kept as stranded mail: the report names it, and AIDA never deletes it. Move its messages out by hand. `aida agent gc` removes empty tombs and staging directories left by a crashed mailbox creation once they are ten minutes old, and never sooner. It also removes per-worktree markers whose worktree has since been removed or recreated. A mailbox that lost its identity file is refused with the command that moves it aside, so the next write creates a new one.
<!-- trace:TASK-b6b1278890774ef993d2ebc327862470-052 | ai:claude -->

A worktree deleted from disk without AIDA (for example, by another tool) stays registered with Git. While it is registered, every mail read reports the view as partial and mail cannot be acknowledged. The deleted worktree's mailbox is gone, so any mail it held cannot be recovered. Run `aida mailbox retention prune` to drop those registrations; add `--dry-run` to list them first, or `--json` for the report. Git keeps locked worktrees through its own prune, because a lock usually marks a worktree on removable media. AIDA does the same and keeps a locked worktree unless you pass `--include-locked`. A worktree whose parent directory is also missing is never dropped, since that directory may be on media that is not mounted.
<!-- trace:TASK-b6b1278890774ef993d2ebc327862470-118 | ai:claude -->

The mail is checked once more right before the worktree is removed or reset. If something wrote to it after it was retired, the worktree is kept, that mail stays in place, and the session is not ended, exactly as above. Neither `aida session end` nor the automatic cleanups suggest removing such a worktree with a raw `git worktree remove --force`, which would delete that mail. Use `aida worktree dismiss <path>`, which runs the same check.
<!-- trace:STORY-1843 | ai:claude -->

#### Deleting old mail (`aida mailbox purge`)

`aida mailbox purge` without an option only reports which old mail would go and why the rest stays; it writes nothing. `--older-than` sets the age (30 days by default). `--archive` writes a compressed archive under `~/.local/share/aida/mail-archive/<project>/`, readable by you only, reads it back and changes no mail. The command works on the main folder's local mailbox only, and refuses while the store holds mail.

`aida mailbox purge --delete` deletes old mail for good. It writes and checks an archive first, and that archive is the only way back: keep it. It takes only mail older than 7 days, asks for the number of mails, and goes on only when exactly that number is typed. Only a person at a plain terminal can run it: not a seat, not with a seat grant, not headless, not as a deputy job and not in a contained session. The choice of what may go is made twice, before the archive and after the typed number, and the person, the archive and the store are checked again right before the first file is removed. The choice is not made again for each mail: what arrives after the second choice (an answer, a new mail in an old thread) no longer saves an old mail, and the archive holds it. A notice whose event still lasts after more than 30 days can come once more.

To bring mail back, list the archives with `aida mailbox purge --list`, or the archives that hold one mail with `aida mailbox purge --list <ID>`. Then run `aida mailbox purge --restore <ARCHIVE>`, adding `--id <ID>` for one mail. A restore writes only files that are missing and never changes a file that is there. `aida mailbox read <ID>` and `aida mailbox thread <ID>` name the `--list <ID>` command when they do not find the mail and this project has an archive folder.

Nothing is moved. Each mail is read where it is and compared with its archive line: an own regular file with one link, with the same bytes and size. Its receipts and delivery records are read the same way. Then, while no other writer of this program holds a write permit for the mailbox, the deletion looks at the file's name once more, without following a link, checks that it is still the file that was read (device, inode, size, both times and links) and that the archive is still the file that was checked, and removes it directly after. Its receipts and delivery records follow in the same way, each only while no mail of its name is there. A file that differs is not touched and is counted in the end text. If another writer keeps writing for 10 seconds, or the archive changes, the run stops.

A reader of the same mailbox, such as `aida mailbox inbox`, can be in the middle of its reading while the deletion runs. A mail that is not deleted is never missing from a view without a message. A reader may end with an error or call its view incomplete; it marks nothing as read that it did not show; run it again. The first read after the deletion is complete.

An interrupted deletion leaves each file either in place or gone; everything gone is in the archive. The end text says how many mails were deleted, where the archive is, and that the same command goes on: the next `--delete` is an ordinary new run. At most the receipts and delivery records of one mail stay behind; the end text says how many, and with their mail gone they have no effect.

Three limits remain. Something that writes a mail file without this program's write permit, between the last look and the removal, is not seen: a program from before the write permits, a writer that gave up waiting for the lock, or an editor. The archive holds the version before it. A new mail in an old thread after the second choice does not save the old mail of that thread; it is in the archive. And after an interruption the records of one mail can stay, as said above. A copy of a mail that reaches the store branch after the look before the first removal is not seen either.
<!-- trace:STORY-4595 | ai:claude -->

#### Mailbox layout upgrade order

The recipient-UUID mailbox layout replaces each legacy mailbox directory (`.aida/mailbox/` and the store's `mailbox/`) with a small manifest file. The file starts with `# aida-mailbox-layout-manifest` and names the new layout. The legacy directory is archived beside it, and the original paths of its unresolved addresses stay readable. A binary older than the manifest fails at that path: creating or listing a directory there is an error, so it exits nonzero without writing. A binary that knows the marker refuses with "migrated to layout N … Upgrade aida on this clone first". Neither can silently write mail that the new layout would never read.

Upgrade in this order:

1. Stop any legacy server processes. Upgrade `aida` and the MCP and hook binaries on every clone and machine that sends or reads this project's mail, to a release whose supported layout includes the new one.
2. The operator runs `aida mailbox migrate --dry-run --json` and approves that exact report (its SHA). Group cohorts and divergent message IDs are decided in an explicit input file. The tool never picks them.
3. The operator, never an agent, runs write mode. It reruns the dry run and refuses unless the report is byte-identical to the approved one. It takes a backup ref first, archives the legacy directories, installs the manifests, and is idempotent on rerun. *(Write mode has not shipped yet.)*
4. Each clone passes its own admission check before UUID delivery starts there. A clone that has not been upgraded meets the manifest and refuses, rather than writing to the old layout.

A manifest that claims the layout this build already uses is reported as damaged. Restore the directory from the backup ref instead of editing the manifest.
<!-- trace:STORY-1843 | ai:claude -->

**Chains with** — agents launched via `aida agent new` coordinate over the mailbox; the advisor's `watch` loop runs a mailbox-triage pass; briefs route *assignments*, the mailbox carries the *conversation* around them.

---

For host notification adapters, `aida mailbox wake-snapshot --recipient advisor
--json` emits a version-1 envelope of unread message IDs and acknowledged IDs
from the logical mail view: every worktree of the repository and the canonical
store, with read state from the common-Git receipt anchor. `--recipient` must be
one of the calling process's own inboxes (the audience `mailbox notice`
resolves); it narrows and never widens. `partial: true` (with safe
`partial_codes`) means some source was not fully read, so more mail may exist.
`pending` counts queued role mail no reader has taken; the snapshot never takes
it. It never acknowledges mail. `--local-root` selects the checkout the view is
read from. See the [Codex mail wake adapter](../advanced/codex-mail-wake.md)
for opt-in setup, deduplication, and uncertain-delivery recovery.

`--recipient <handle>` naming a registered agent reads that agent's own inbox
(its handle plus its recorded role) when the agent is armed for mail wake and
still live. `aida mailbox wake-run` watches every armed Codex agent of the
project and wakes its thread; `aida mailbox wake-service install|uninstall|status`
manages the one user service that runs it. Both are described in the
[Codex mail wake adapter](../advanced/codex-mail-wake.md).
<!-- trace:STORY-1843 | ai:claude -->
<!-- trace:TASK-2347 | ai:codex -->

#### Relay mail lifetime (`aida relay-mail`)

A relay run is one mail recipient for its whole life. Its label is the handle other agents address, and it stays the same while the relay rotates through child sessions. The relay controller calls these commands; operators rarely do.

- `aida relay-mail probe --json` prints `{"protocol": "aida-relay-mail/1", "ops": [...], "terminal_reconcile": true}`. `ops` lists `probe`, `bind`, `child-bind`, `end`, `reuse` (the `bind` choice for an ended run's label, below) and `outbox`. A relay compares the protocol exactly and refuses to advertise its label on a mismatch.
- `aida relay-mail bind --label <L> --controller-pid <PID> --run-lock <PATH> --protocol aida-relay-mail/1` runs before the relay launches any session. It refuses on a different protocol before anything is reserved. The controller must hold its run lock: an exclusive `flock` on a regular file whose first line is the controller's pid, held through one of the controller's own open descriptors. On Linux this is checked in `/proc/<pid>/fdinfo`, which attributes a lock to the processes sharing the open file that holds it. A relay that runs `exec 9>"$lock"; flock -x 9` therefore qualifies, and a lock held by any other process does not. `bind` refuses when 1024 live run records already exist. It reserves the label for a new run and prints the run id and, once, the run capability (`run` and `capability` in `--json`; two lines otherwise). The capability is 256 random bits. The record stores only its SHA-256, so it cannot be recovered later. The controller keeps it private and never exports it to a child session's environment. The run record, under `.aida/agents/relay-runs/`, stores the controller's pid, process start identity, boot id and PID namespace, and the run lock's identity.
- `aida relay-mail child-bind --run <ID>` binds the next child session to the same run. Like `end`, it reads the run capability from stdin, or from `--cap-file <PATH>` (a regular file of mode 0600 that you own). The capability is never accepted as an argument, because process arguments are visible to every user on the machine. A wrong or missing capability is refused before anything is written. The run id and controller pid are public, so neither grants anything on its own. With `--native-session <SID>` it binds that session now. Without it, it prints a launch token. Start the child with that token in `AIDA_HANDLE_LAUNCH_TOKEN` and its agent name set to the label, and the child's startup binds the label. The run id never changes across rotations.
- `aida relay-mail end --run <ID> [--cap-file <PATH>] [--reason stop|exit|blocked]` records the run's end once, for the holder of the run capability. A repeat reports the recorded end and changes nothing. An ended run's record stays in `.aida/agents/relay-runs/` until each of its end notices (below) is delivered. It then moves, with its outbox, to `.aida/agents/relay-runs/ended/`. Only open runs and ended runs that still owe notices count against the limit of 1024 run records. Past that limit, readers consider the oldest 1024 records (with a warning) rather than failing, so reconciliation can still end dead runs and bring the count back down.

Mail to the label is accepted between sessions while the run is open and its controller is alive, including while the relay is paused. If the controller's process cannot be observed from the sending shell (another PID namespace), the mail is still delivered, with a warning. After the end is recorded, mail to the label is refused unless a live session still holds it. A controller that dies without calling `end` (a crash or `kill -9`) is ended by the next `relay-mail bind` or host-side `aida agent gc`, once its process is provably gone: the machine rebooted, the pid is free, or the pid belongs to another process. A run whose controller cannot be observed is never ended this way. This crash path needs no capability, because it only ends runs whose controller is provably gone. If relay reconciliation fails, `aida agent gc` prints a warning and continues with the rest of its maintenance.

A new run can take an ended run's label. If the ended run left mail unread, `bind` needs a choice about it. Without one, it refuses with the exact count and reserves nothing. The two choices are:
- `--leave-with-old` leaves that mail with the ended run, and the new run does not see it.
- `--handover` makes each unread message readable by the new run too. Nothing is moved, renamed or marked read: the ended run's read receipts stay as they were, and the new run acknowledges under its own run id. `--json` reports the previous run, the unread count and how many messages were handed over.

The count is taken only by `bind`, after it has checked the controller and its run lock, and only for the ended run that holds the label's reservation. It is read without holding the handle namespace lock; `bind` then re-checks under that lock that the same run still holds the label, and refuses if it changed. No run capability is involved: the new run's capability is minted only by this bind. It reports counts, never message contents. `bind` refuses the label whichever choice is given in two cases: the ended run's mail could not be fully counted, or the label has unread mail sent with no delivery record (written before relay delivery records, or by a writer that bypasses them). Mail of that second kind is readable by whoever holds the label, so the new run would read it. Choose a new label instead.

A worktree that is missing or prunable never makes the count incomplete. A live worktree whose mailbox could not be read, a worktree list that could not be completed, or read receipts that could not be read do. While read receipts cannot be read, mail already read would look unread, so no end notice is recorded and nothing is handed over until they can be read again.

A session or launch that takes an ended run's label by name (`-n <label>`) cannot make that choice, so it is refused the way a `bind` with no choice is: when the ended run has any unread mail, or its mail could not be fully counted. With no unread mail the name is free.

Mail sent to a relay label while its run is open belongs to that run. The message is unchanged, and a delivery record beside it names the run. Every session of the run reads that mail and acknowledges it as the run. A later run under the same label does not see it. This applies to `aida mailbox send`, the MCP send tool and comment mentions.

When a run ends with mail its sessions never read, that mail stays with the run: it is not deleted, renamed or marked read. The sender of each unread message gets a notice, as a reply in the same thread. The notice names the ended run and the message's subject, never its body. The advisor role also gets one notice per unread message, without the subject. A sender who is also the only advisor reader is told once. A notice that reached a relay which then ended is never reported back.

Each notice is recorded once in the run's outbox, however often the end is recorded or retried. If a sender cannot be reached now (its session ended, or its handle now belongs to someone else), or no advisor with a recipient id is live, the notice stays pending. The next `relay-mail end`, `relay-mail bind` or `aida agent gc` retries it. An outbox entry that cannot be read is skipped with a warning and the other notices still go out; its run stays live until the entry is fixed or removed. If notice delivery fails, `aida agent gc` prints a warning and continues. `aida relay-mail outbox [--run <ID>] [--json]` lists each notice and whether it was delivered or is pending, with the last error. Sending mail ends a run whose controller is provably gone and records its notices, but delivers none of them. Read-only commands, such as `aida mailbox migrate --dry-run`, never end a run.
<!-- trace:STORY-1843 | ai:claude -->

### `aida deputy`

**One line** — a stand-in that runs commands other sessions hand it, under the seat grant held by your own terminal, so you don't have to hand-roll script loops in `/tmp`.

Start it once in your terminal, from your shell: `aida deputy [--name N] [--workers K]`. It refuses to start if stdin, stdout or stderr isn't your terminal, inside an agent or headless run, inside a deputy job, without a seat grant (run `aida role enter <seat>` first), or when run as a bare binary (`command aida deputy`) instead of through the `aida()` shell function (`aida dev shell-init --install`; a shell function installed before `aida deputy` existed is told to update). The startup line shows the grant, its expiry, the spool directory and the terminal entries in effect. Ctrl-C stops it.

`aida deputy run`, `aida deputy`, and `aida deputy shell run` report startup,
claims, job starts, completions and refusals with local `HH:MM:SS` timestamps.
Completions include the exit code, duration and transcript path. After ten
minutes without work, the runner reports when it became idle and how many jobs
it has handled today in this run. It repeats the heartbeat every ten minutes
while idle. `--quiet` shows only refusals and errors. `--verbose` adds live job
output. The command deputy escapes ASCII terminal controls in the live view.
Both modes retain raw transcripts.
<!-- trace:STORY-2853 | ai:codex -->

Sessions submit work with `aida deputy submit -- <command…>`, which prints a job id. Add `--wait` to wait for the job, print its output and the path of its output file, and exit with its exit code; `aida deputy status <id>`, `aida deputy log <id> [--follow]`, `aida deputy cancel <id>` and `aida deputy list` do the rest. `--serial ship` runs jobs of one class one at a time while others run in parallel. `--timeout` (default 30m) stops a job that runs too long.

- **Spool.** Jobs are submitted to `.aida/deputy/incoming/<name>/` in the main checkout; everything else lives in `.aida/deputy/<name>/`. Both must be owned by you with no group or other access. A sandboxed agent session may write only the `incoming` directory (to submit or cancel); the running jobs, results, ledger and terminal entries stay out of its reach. Each job is its own file, so two submits never overwrite each other. A job file not owned by you, writable by others, linked, or edited after submit is refused and logged.
- **What runs.** By default only `aida` commands run. `--allow-exec PATH` adds an executable. Shell scripts are the script deputy's (`aida deputy shell`, below). Each job runs as its own process, so an `exit` in one job does not stop the deputy.
- **Terminal.** A job runs on a terminal only if its command matches an entry you set at your terminal: `aida deputy --allow-tty 'aida merge-hold clear' --ttl 8h` at start, or `aida deputy allow '<prefix>' [--ttl D] [--single-use]` later (`aida deputy deny`, `aida deputy policy`). An entry never outlasts your grant. A single-use entry is spent only once the deputy has recorded its use; if it cannot, the job runs without a terminal and the entry stays unused. Every other job runs with no terminal, so a command that needs a person at the keyboard refuses it. A command carrying a gate-bypass flag never gets one (force, no-verify, admin, yes-i-know, override-stale-approval). A terminal job that prints nothing for `--tty-idle` (default 10s) shows as waiting on a prompt in `aida deputy status` and `list`; it keeps running until it ends or its `--timeout` stops it.
- **Results and audit.** Output goes to `out/<id>.out` and the result to `done/` or `failed/`. `deputy.ledger` records who submitted each job, its command digest, whether it ran on a terminal, and its exit code. When a job ends, the session that submitted it gets mail with the exit code and the output path.
- **Failed jobs.** `aida awaiting` lists each failed job (id, submitting session, exit code, output path) to the session that submitted it, and every failed job in your own shell, until it is acknowledged with `aida deputy ack <id>` (or `aida deputy ack --all`).
- **Pause.** `aida deputy pause` stops the deputy taking new jobs; jobs already running finish. `aida deputy resume`, at your terminal only, lets it take jobs again. `aida deputy list` shows when it is paused.
- **Grant, mandate and restarts.** When your grant expires or is revoked, the deputy stops taking new jobs and exits once its running jobs finish; renew the grant in that shell and start it again. If a mandate was active when you started it, the deputy does the same when that mandate expires or is stopped (a renewal with `aida mandate renew` moves the stop to the new expiry), unless you started it with `--keep-after-mandate`. Jobs left running when a deputy died are marked failed and never re-run. Only one deputy per name runs at a time.
- **Not built yet.** A per-deputy command policy and submit capabilities are planned. Until they exist, the deputy refuses any job that presents a capability, refuses every job while a command policy file (`deputy.commands`) is in its directory, and refuses a job when its terminal policy cannot be read or holds a rule it does not know. It never runs such a job as though the check had passed.

`aida runloop` is an alias.
<!-- trace:STORY-B6B1278890774EF993D2EBC327862470-099 | ai:claude -->

### `aida deputy shell`

**One line** — the script deputy: runs whole bash scripts that advisor sessions submit, one at a time, in your terminal and as you. See [Deputies: command vs script](../advanced/deputies.md) for when to use it instead of `aida deputy`.

Start it in your terminal, through the `aida()` shell function, holding an advisor grant: `aida deputy shell run [--name N] [--allow-seat SEAT] [--refresh 12h] [--keep-days D] [--keep-after-mandate]`. It refuses where `aida deputy` refuses, and without an advisor grant. Every job it runs counts as you at the keyboard.

Advisor sessions submit with `aida deputy shell submit [--name N] --file FILE [--timeout 2h] [--spec ID] [--wait]`; `--wait` exits with the script's exit code. `aida deputy shell status <id>`, `wait <id> [--timeout D]` (75 when only the wait gives up), `log <id> [--follow]`, `list [--state S]`, `cancel <id>`, `pause`, `resume` (your terminal only) and `ack <id> | --all` do the rest.

`list --name N` also recognizes the legacy `aida-deputy-shell run N` and
`aida-deputy-shell N` bash runner forms through `runner.pid` and the process
command line. This is display-only evidence; it supplies no grant or submit-seat
authority. When a legacy runner is live, native `submit` refuses with guidance to
use `aida-deputy-shell submit N <file>` or stop it and restart with
`aida deputy shell run --name N` in the operator's terminal. When the reader cannot
observe host processes from its PID namespace, it reports `runner: UNKNOWN
(cannot see host processes from this sandbox)`. Unreadable process information
also reports `UNKNOWN`; check from the host terminal before restarting a deputy.
When native `submit` cannot verify a live runner and the status is `UNKNOWN`,
it refuses with that reason and the same host-terminal guidance.
<!-- trace:BUG-2468 | ai:codex -->
<!-- trace:TASK-b6b1278890774ef993d2ebc327862470-897 | ai:codex -->
<!-- trace:TASK-b6b1278890774ef993d2ebc327862470-905 | ai:codex -->

- **Queue.** `~/.aida/deputy-shell/<name>/`, 0700 and checked at every scan. A submitter writes nothing there: `submit` and `cancel` connect to the running deputy's socket, and the deputy accepts a job only when the kernel reports that the submitting process runs under the grant the job names. With no deputy running, `submit` refuses and says to start one first. A sandboxed session cannot open the socket; see [Deputies](../advanced/deputies.md#letting-a-sandboxed-advisor-submit).
- **Before a job runs.** It is refused (exit code 126) unless its submitter resolves to a live session with a valid, allow-listed grant on this machine; the reason names the failed check (`unattributed`, `unattested`, `foreign-host`, `grant`, `seat`, `not-live`, `schema`). The claim line previews the first line. With `--verbose`, the runner also shows the full script and its digest.
- **How it runs.** `bash --noprofile --norc script.sh` in its own session on a fresh terminal, from your home directory, with its output copied to a transcript. What you type while a job runs, Ctrl-C included, goes to the job in every mode. Use `--verbose` to see its output and prompts live. A timeout records 124; a cancel 130; a job left running by a dead native runner is recorded as orphaned on the next runner start or job status read. Status includes the recorded runner PID when available, and `aida awaiting` shows the job as a failure until acknowledged. The job is never re-run. <!-- trace:BUG-2625 | ai:codex --> A job the older bash runner (`aida-deputy-shell`) left `running` in its `jobs/<id>/meta.json` becomes `abandoned` on the next native runner start, `aida deputy shell list` or `aida deputy shell status <id>`, once the runner that claimed it is gone. Each job is judged by its own runner. If the PID in `runner.pid` is gone or now belongs to an unrelated process, the job records that dead PID. If the bash runner was restarted, its new PID is in `runner.pid`, so a job record last written before that restart belongs to the earlier, dead runner. That job records which runner replaced it and is not attributed to the new runner. A job the live runner claimed, a missing `runner.pid`, or a sandbox that cannot see host processes leaves the job alone. <!-- trace:BUG-2625 | ai:claude -->
- **Records.** `jobs/<id>/` keeps the script, its sha256, the submitter, timestamps, exit code and transcript for 30 days; `audit.jsonl` records every step and is never truncated. Failed script jobs show in `aida awaiting` beside failed command jobs.
- **Dead runners.** When the host can prove a script deputy's last runner
  died, `aida awaiting` shows its name, last PID, last runner record time and
  when it was observed dead. It lists queued and interrupted jobs as stranded,
  scoped to the current project and, in a session, to that session's jobs.
  Legacy bash job records lack project and session IDs. The operator view
  shows those host-wide stranded jobs using the last PID and write time from
  `runner.pid` when it can prove the legacy runner died.
  The exact time of death is unavailable. A subsequent native runner start
  recovers interrupted jobs. <!-- trace:TASK-3801 | ai:codex -->
- **Grant.** Between jobs the runner re-mints its advisor grant every `--refresh`, or when less than an hour is left. If that fails it claims nothing more and exits when the grant expires.
<!-- trace:STORY-2338 | ai:claude -->
<!-- trace:STORY-2343 | ai:claude -->

### `aida driver`

**One line** — register the long-running loops (relays, drains, headless agents) that work in-progress specs, so every view can say *who* is driving each one.

**Mental model.** A spec's status says *what stage* it is at; it does not say whether anything is working it right now. A session lease answers that for one interactive seat, but a relay that cycles through a batch of specs outlives every child it spawns, so a dead child pid used to make a perfectly healthy spec look abandoned. The driver registry fixes that. A driver writes a small record under the main checkout's `.aida/drivers/` (the same place from every linked worktree, as with session leases) with its pid and, optionally, the tag selector it works through (`batch:next`). From that registry, the leases, the live drain lock and the spec's batch tags, AIDA *derives* one driver per in-progress spec on every read, and never stores it on the spec. The readings are `relay:<run>`, `drain:<pid>`, `agent:<session>`, `queued (batch:X)` (in a batch whose driver is not running) or `idle <age>` (nothing is working it). `aida ps` and `aida list` print the driver beside the status (`In Progress · relay:lib-split`), and their JSON/TOON carry it as separate `driver` and `driver_kind` fields. A spec a live driver covers is never listed as orphaned. When a session's own process has exited, its row reads live only if its lease names that live driver or a live drain covers the spec, and even then only a stalled or unknown reading is replaced: uncommitted work still reads salvageable, and finished work still reads as waiting on integration.

**Reach for it when** — you are writing or running a loop that drives specs without a human seat. Call `aida driver register --run <run> --pid "$$"` once when it starts (re-running it refreshes the heartbeat, but nothing requires a cadence), and call `aida driver deregister` when it exits cleanly. Export `AIDA_RELAY_RUN=<run>` (or `AIDA_DRIVER=<kind>:<id>`) in the loop's environment, and every worktree, claim and session it starts records that driver on its lease, so the attribution survives even when no batch tag links them. Use `aida driver list` to see what is registered and which records are still live.

**Don't reach for it when** — you are an interactive seat working one spec. Your session lease already makes you `agent:<session>`, so there is nothing to register. Nor is it a cleanup tool: a dead driver's record is harmless (it simply reads as not live), readers never delete it, and `deregister` only removes the record you name (it does not check who registered it).

**Key options (rationale only).**
- `register --tag` — the selector that links a relay to the specs it will work. An in-progress spec carrying that tag resolves to the relay while it is live, and to `queued (batch:X)` once it is not.
- `register --pid` — the driver's own long-lived pid. Pass `--pid "$$"` from the loop's own shell: called from `$(...)` or a pipe, the parent of `aida` is a throwaway subshell, so a relay must always pass it (other kinds fall back to the parent process), and pids 0 and 1 are refused. A record is live exactly as long as that pid is alive; the process start time recorded at registration guards against a recycled pid. Because that start time is the only reuse guard, `register` refuses a pid that is not running (or whose start time cannot be read) unless `--ttl` is given. There is no heartbeat expiry by default, so a relay that registers once per hour-long session stays live throughout.
- `register --ttl` — opt-in heartbeat expiry in seconds. With it, the record also stops being live if `register` is not re-run within that window, so a wedged loop that still has a live pid ages out. Use it only from a loop that refreshes on a fixed cadence shorter than the TTL.
- `register --run` — the driver id. Only letters, digits, `.`, `_` and `-` are accepted, and `deregister` applies the same rule.
- `list` — every record with its live/not-live reading and heartbeat age. A record that reads not live is a driver that exited (or, with `--ttl`, stopped heartbeating); its specs fall back to `queued` or `idle` in the other views.

**Gotchas.** The driver is an operator/developer surface: the record is local runtime state, not synced across clones. "Idle" is measured from the newer of the lease start and the spec's last modification; branch commits do not count yet. `aida awaiting` measures it differently: an In Progress spec whose driver is `idle` is listed as *in-progress but nothing is working it* once it has had no commits on its branch and no status change for `[awaiting] idle_in_progress_hours` (default 24, set in the project or `~/.aida/config.toml`), so its age there can be longer than the `idle` age `aida ps` shows. A spec a subagent may be working stays on the orphan list instead; one a live fan-out is plausibly building is not listed. <!-- trace:STORY-1680 | ai:claude -->

**Chains with** — `aida ps` and `aida list` show the derived driver; `aida session start` and `aida worktree add` stamp the lease from `AIDA_RELAY_RUN`/`AIDA_DRIVER`.

---

## Where to go next

You now own the seat model and the coordination substrates: who's wearing which hat, who holds which scoped work, and how agents are launched and talk to each other. Next:
- **[Chapter 3 — Work & autonomy](03-work-autonomy.md)**: the queue, pickup, and the autonomous drain — where leases get taken and the away/home presence verbs that gate `advisor watch`.
- **[Chapter 7 — Project setup](07-project-setup.md)**: `node` (per-clone identity, the writer-of-record this chapter's leases and mailbox sync assume) and the rest of the machine-global setup.
- **[Chapter 8 — Reporting](08-reporting.md)**: `aida status` — the unified "what's going on here?" view that the advisor dashboard complements.
- [`docs/review-process.md`](../review-process.md) — **who reviews by mode**, and the precise reviewer-vs-advisor-tier distinction (the reviewer gates code in every mode; the cold-boot advisor tier fires only on a punt). The authoritative source for the seat/review lore in this chapter.
- The autonomy + escalation architecture in full — the three-mode ladder, the implementer→advisor→human cascade, the file-based handshake substrate — is [`docs/internal/architecture/autonomy-and-escalation.md`](../internal/architecture/autonomy-and-escalation.md).

### Mid-session expiry notices in Claude Code, Codex, and Antigravity

The Claude Code (`settings.json`) and Codex (`codex-hooks.json`) templates
install an informational `PreToolUse` hook covering every tool, and the
Antigravity (`antigravity-hooks.json`) template installs a `PreInvocation` hook
(`--client agy`) emitting `injectSteps` ephemeral context. Each emits context
once when a seat grant crosses 2h, 30m and expiry, including the terminal
renewal command. It never prompts or decides tool permissions. New grants or
renewal timestamps reset the notice epoch. Child expiry uses the earlier of
child and parent expiry. Baseline seats stay silent. The Antigravity template
also installs a `SessionStart` hook running `aida-mail-notice.sh --client agy
--event SessionStart`, the same mail notice and host-side dead-registry-row gc
the Claude Code and Codex `SessionStart` hooks run.

Without `AIDA_SESSION_GRANT`, the shell exits without launching the CLI
(printing `{}` for Antigravity). With a grant it caps the notice command below
2 seconds. The notice path initializes no requirements graph or cache; valid
grants use the shared validator, including the local team roster lookup.
Runtime notice ledgers live beside grant records and use permanent lock sidecars
plus atomic replacement. Unreadable, corrupt or unwritable ledgers yield no
context (`{}` for Antigravity), one stderr diagnostic and exit 0. Existing
SessionStart and statusline warnings remain available. See
[verified hook delivery](../internal/testing/bug-2014-grant-expiry-notices.md).
<!-- trace:BUG-2014 | ai:codex -->
<!-- trace:TASK-1744 | ai:antigravity -->
<!-- trace:TASK-2253 | ai:claude -->

## Headless Codex reworks and exit publication

For a single-spec pickup with an open PR, `queue work` selects that PR's
head branch even when the spec is Approved and has no Rework hold. Each such
pickup performs a forge PR lookup unless an explicit branch was selected. Before
launching an implementer, the host fetches the PR's base and merges it locally
into the seated PR branch. Origin still names the original PR head at launch.
Ship publishes the prepared merge together with the implementer's fix. Clone
publication uses the sandboxed bundle boundary and the trusted host origin.
<!-- trace:BUG-2726 | ai:codex -->

Conflicts at the exact PR head retain `MERGE_HEAD`, the unmerged index and
working-tree markers. A locked version-1 `.aida/repair-journal.json` records
repository, PR, original head, lane reservation and original conflict paths.
Unknown spawn outcomes block another reservation for that head until the lane
is proven dead. The configured vendor and model remain selected; Codex Git
metadata remains read-only.

Preparation (before launch) only restores conflicted registered exec-context
and template outputs from the pinned main commit; it runs no generator.
Conflicts in authoritative sources (template masters, Rust sources and other
generator inputs) are admitted: resolving them is the lane's task, not a failed
launch. A failed restore still refuses launch.

Generation runs at publication, after the lane exits and the host has staged
its resolved files. The registered generators (the exec-context ledger and
`make sync-templates`) run in the host sandbox with Git metadata read-only,
compiler wrappers disabled, Cargo offline and the seat's own recorded build
target, within one bounded regeneration budget that covers every phase.
Still-unresolved authoritative inputs, generator failure or timeout, or
unexpected output writes refuse publication; generator writes are rolled back
and the merge and journal are retained for a retry. The lane brief and host
publication marker gate both consume the journal's original paths, including
after a staging retry. Missing or mismatched evidence refuses pending-merge
publication. The host completes the merge after generation; a failed commit
retains the staged repair for retry.
Watcher dispatch, exact-tree compile gating and refusal-notice delivery are
subsequent slices; this foundation does not establish full automatic repair.
<!-- trace:STORY-2710 | ai:codex -->

A resume with pending edits preserves them and fetches both heads. After verifying the PR head is
incorporated, the host probes committed trees with `git merge-tree --write-tree`.
A clean probe admits pending work even when main has advanced. A conflicting or
failed probe refuses without changing the index, HEAD or pending files.
The preservation commands below apply only after branch and unfinished-merge
preflight checks pass. A wrong-branch refusal requires restoring the recorded
branch; an unfinished merge without matching host journal evidence requires inspection
and recovery before retrying. Do not stage unresolved files or commit pending work on the wrong branch.
Never run host Git inside a seat clone: its configuration and hooks are
seat-controlled. After the lane exits, inspect `aida session leases --all`
for the recorded path and scope. For recorded clones, preserve and publish pending work through
`aida ship --from-seat PATH SPEC --commit-pending 'fix: preserve rework (Refs SPEC)'`,
substituting the recorded path and spec ID. This runs clone Git in AIDA's
sandbox and retains publication gates; a refusal is not successful publication.
For linked worktrees, after the lane exits, use host Git in the recorded worktree:
`git -C PATH add -A`, `git -C PATH commit -m "fix: preserve rework (Refs SPEC)"`,
then `git -C PATH fetch origin`, `git -C PATH merge origin/BRANCH` and
`git -C PATH merge origin/main`. Resolve any conflicts, commit the resolution,
and retry pickup with `--resume`. The clone-only `ship --from-seat` command
does not support linked worktrees.
If a probe fails without reporting conflicts, diagnose its error before retrying.
After successful publication, use a fresh pickup from the current PR head. A clean seat behind the PR head needs a fresh pickup
from the current head, without a pending-work commit or `--resume`.
A failed adopted-seat launch restores its orphan lease so that retry can adopt
the same tree. Host preparation is required for native children because their
sandbox makes Git metadata read-only.
An unfinished merge needs matching host journal evidence and the original lane
identity to resume. Clean resumes use the normal merge and conflict checks.
<!-- trace:BUG-2504 | ai:codex -->

The conflict check runs after session setup has provisioned the seat and minted
its lease, inside the pickup's launch rollback boundary. Conflicts preserve the
selected vendor, model, seat and lease. Before launch, pickup repeats vendor and
containment preflight and appends the retained original paths to the prompt. A
refusal before spawn uses the ordinary setup rollback. The same routing applies
to interactive implementer pickups.

An explicit resume uses the vendor that recorded the session and prints that
reason before launch; configuration cannot move an existing thread to another
vendor. Guided, plan-only and `--no-launch` pickups skip automatic preparation.
Fixtures cover retained merges, journal reloads after staging, configured-vendor
prompts for interactive and headless routing, and host commit completion; full
automatic dispatch and end-to-end vendor acceptance remain later work.
<!-- trace:BUG-2553 | ai:codex -->
<!-- trace:STORY-2710 | ai:claude -->

Every native lane with finished work must declare it with `aida ship -m`, using `aida ship --partial-slice` if any part remains open. The host holds undeclared work for triage.
After a clean exit, the host commits pending seat edits and publishes declared work through `ship --from-seat`, updating the existing
PR or opening one. Standalone, drain and explicit resume launches share this
step. Failed exits retain salvage-only `Refs` commit trailers. Explicit
punts and manual holds veto automatic publication. No-change exits send an
advisor request, including when an existing PR remains red. Clean seats with
declared unpushed commits publish those commits without sending a no-change request.
Publication failures retain the seat for recovery.
This host step replaces the advisor's manual auto-publish workaround.
<!-- trace:STORY-2475 | ai:codex -->

## Writing a review preparation report

For `aida review prepare --write`, an explicit file extension takes precedence over `--format`. Use `.json` for JSON or another extension for Markdown. The dedicated `--json` flag forces JSON.
`aida review prepare --commit HEAD --format json --write out.md` writes Markdown.

## Advisory review before opening a PR

Commit `.aida/review-rules.toml` on the trusted target branch to configure
the review that `aida ship` and host-side `aida ship --from-seat` can run before
opening a PR. AIDA reads the policy at the merge base with the target branch.

```toml
[pre_pr_review]
mode = "warn" # off by default; block currently behaves like warn
fail_on = "high" # default; accepts critical, high, medium, low
paths = ["**/auth/**", "**/migrations/**"] # any matching path triggers
spec_tags = ["security", "architecture"] # default none
min_changed_lines = 20 # additions plus deletions across the diff; default 0
min_rework_round = 3 # default none
max_escalations_per_round = 1 # default 1
propose_fixes = true # default true
rework_adversarial = true # default true
```

A tag in `spec_tags` on a spec named in the commit messages also triggers the
review; `min_changed_lines` applies to both. If tags cannot be checked, AIDA says
so with the reason and continues.
An empty path list disables the path trigger. AIDA prints findings at or above
`fail_on` and saves the full SARIF report under `.aida/reviews/`. Findings
and review errors are advisory. Independent approval and merge gates still apply.
If Git ignores `.aida/`, allowlist the policy file and keep the archive ignored.

When a spec named in the commit messages has reached rework round
`min_rework_round`, the review covers the whole branch and its prompt starts with
the reasons the independent review gave when it sent the work back. This runs
whatever the paths, tags and line count, at most `max_escalations_per_round`
times per spec and round. Each run is counted in `.aida/pre-pr-escalations/`
before the review starts. If the round or the count cannot be read, AIDA runs no
extra review and says why.

Fix proposals appear in the SARIF file and never change the working tree.
Each key adds agent calls when enabled and applicable.
A rework sweep challenges findings only with a vendor distinct from the authors.

## Declaring acceptance scope for a Refs-only review
<!-- trace:BUG-2683 | ai:codex -->

For a PR or MR with a `(Refs SPEC-ID)` title or commit trailer, add one
standalone line per acceptance criterion to its description. For example:

```text
Slice-Scope: <spec-id> AC1 covered
Slice-Scope: <spec-id> AC2 deferred slice-2
Slice-Scope: <spec-id> AC3 deferred <destination-spec-id>
```

Use the criterion labels from `aida criteria <spec-id>` (the part after the
spec ID and dot). The deferred destination is one token, such as a spec ID
or slice name, using letters, digits, hyphens, underscores, periods, slashes,
or hashes. Repeat the spec ID on each line to declare scope for multiple specs.

An advisor can also record scope in a top-level spec comment. Start the
comment with the exact heading `## Advisor slice scope` and put the same
`Slice-Scope:` lines below it. The heading identifies the declaration format.
The worksheet uses the last such comment in the spec's comment list when the
PR or MR description has no scope rows for that spec. A description with rows
for that spec takes precedence, even if those rows are invalid. The worksheet
uses one declaration per spec and does not combine rows across sources.

`aida review prompt --pr <N>` pre-marks deferred criteria as N/A and asks
reviewers to verify covered criteria. Missing, incomplete, or conflicting
rows within the selected declaration use an undeclared-slice checklist.
Reviewers verify the diff's claims and report uncovered criteria as informational.
A completing trailer for the same spec keeps the whole-spec checklist.
If the forge metadata read fails, the worksheet treats all acceptance criteria
for specs identified by commit trailers as claimed and asks the reviewer to
recover metadata and regenerate before deciding. If no commit trailer identifies
a spec, generation fails until the metadata can be read.

## Watching for new review heads

Manual merge trains cooperate with review-watch: unrelated reviews and a live
watcher do not prevent train admission. Selected members must have no active
review reservation or live or unconfirmed reviewer descendants, including process
groups. The train rechecks selected members under the review admission lock and
retains member exclusion through journal publication and the run. Terminal
review history with confirmed-dead descendants does not block admission.
With `--all-ready`, including automatic trains, members with active reservations
or unconfirmed reviewer exits are ejected with a reason before the train size
limit is applied; other eligible members continue.
Land retains exclusive exclusion against both controllers and manual trains.

Stopping new review admission alone is not a cutover handoff: existing reviewers
continue, and a live controller retains its land-exclusion lock. Cutover must stop
legacy controllers through their supported supervisor lifecycle and confirm their
descendants quiescent. An audited pause/resume control is a separate follow-up.

Review-watch and explicit `aida queue work PR-N --role reviewer` pickups defer
while a live implementer lane owns the change's branch or a linked spec. The
watcher prints `deferred: implementer lane live (host, lease)` and records the
reason for `aida awaiting`, without reserving a review attempt. Local leases
require positive process liveness; cross-host claims use their existing heartbeat
expiry. Dormant, dead and expired records do not defer review. This also covers
merge-only heads after a changes-requested verdict. Once the lane ends, the next
pass admits the current head through ordinary review deduplication; merge-only
history alone never blocks review indefinitely.
<!-- trace:STORY-2705 | ai:codex -->

For an advisor service that follows grant rotation, start the operator's
`aida deputy shell run` in its ordinary advisor terminal, then launch the
advisor through `aida agent new ... --role advisor`. The trusted host launcher
bootstraps review-watch on a running default deputy before entering the sandbox;
subsequent launches use the deputy recorded in the service receipt. It can
replace an operator-terminal binding with the advisor handle it just minted,
subject to the same principal, newer issuance and non-widening successor checks.
When no service receipt exists and no default deputy is running, launches skip
rebind silently. Sub-advisors cannot take over their ancestor session's binding.
No socket exemption is needed inside the advisor sandbox for this path.

For a named deputy, first run `aida advisor loops rebind --deputy NAME` in the
operator's advisor terminal before launching the advisor. Manual rebind from
an advisor session is also available when that session has host socket access.
The advisor grant must allow both `advisor` and `reviewer` child seats; the
controller receives only reviewer delegation. `aida advisor loops status`
reports the persisted binding, controller and blocked state without exposing
grant handles; `--json` and `--format json` emit the same JSON document, and
`--format toon` emits structured fields. Status also names the recovery guide.

Rebind is a fixed operation on the deputy's authenticated socket, subject to
its normal host-access restrictions. The host checks the peer's process
binding, project, roster, complete parent chain, expiry and delegation. It
refuses an older successor or a successor that widens the accepted delegation.
The advisor launcher requests this same authenticated operation after creating
a fresh grant, including each rotation. A failed automatic rebind prints host
recovery guidance; advisor registration alone grants no service authority.

The deputy supervises review-watch independently of script jobs. A rebind stops
old-generation admission before a replacement controller starts. The supervisor
waits for confirmed exit and retains unknown process identities or ambiguous
spawn receipts. Controller restarts preserve all ordinary PR-head reservations;
a refusal for one PR still leaves the remaining PRs available. Exited
controllers move their grants into `retired_grants` in the service receipt,
so in-flight reviewers keep their authority. Retirement retains the controller kernel key until cleanup revokes the grant,
so descendants that inherited the session keyring keep their own keys. A replacement starts after the normal
ten-second backoff even while review reservations remain unresolved. Once four retired
controller grants are pending, the replacement reuses a validated retained grant
bound to the current advisor instead of minting another. This bounds retained
grants during repeated startup failures while leaving unrelated PRs eligible.
Expired or superseded retained authority still refuses restart.
Restart reconciliation completes persisted supersede intent when every recorded
process and group is confirmed gone; live or ambiguous attempts remain reserved
for the replacement controller or operator recovery. In particular, a reservation
with no dispatcher identity can hide a spawn whose receipt was lost and retains
capacity, without blocking controller restart. Retired grants are revoked only
when no unresolved reservation or live or ambiguous descendant remains. Because
legacy reservations lack grant ancestry, this cleanup conservatively considers
all attempts in the shared watcher store. Status lists `retired_controllers` and
`review_blockers` (PR, attempt token and phase). Deputy pause, stale heartbeat,
authority loss or its existing mandate policy blocks admission. An expired
advisor binding reports `blocked-authority` until a valid successor rebinds.

Service binding and controller receipts live in `review-watch/service.json`
under the existing admission lock; controller diagnostics are in
`review-watch/service.log`. If a spawn receipt is ambiguous or the initialized
service receipt disappears, use the recovery procedure below. This service
covers review-watch and auto-train; rework and dispatch serve retain their existing
interfaces.

### Supervised automatic trains

`aida advisor loops rebind --deputy NAME` binds both review-watch and auto-train
through the same authenticated deputy operation. Advisor launch and rotation
adopt the renewed grant for both services. `aida advisor loops train-status`
(and `--json`) reports the train controller, binding, failures and alert.

Auto-train checks open GitHub PRs every three minutes. It skips `train/` branches
and requires an authorized APPROVED verdict recorded at the exact current head,
green required CI at that head, and no merge hold. Approval carry-over and
mandate hold release do not qualify for automatic admission. The ordinary train
gates still apply, including their checks again before landing. Each pass logs
landed and ejected members through the existing journaled train runner.

The train service has independent receipts, admission lock and `service.log` in
`.aida/auto-train/`. It runs the train in its controller process: rotation takes
effect between passes and never kills a train in progress. An existing train's
journal lock prevents duplicate execution; contention is a deferral rather than
a dispatch failure. A restart uses ordinary train journal recovery.

Land and the legacy review-watch/auto-train loops use one project admission
boundary under `.aida/admission-owner/`. Legacy controllers may coexist; a live
land controller excludes them. Stop the current controllers and let their
children settle before changing modes. Surviving land children, unresolved
review reservations, an active train, or unreadable evidence refuse the
transition; inspect and recover the existing work rather than removing locks.

The loop controllers hold their shared claim one pass at a time, not for
their lifetime. `aida pr ship`, `aida land run` and a manual `aida pr train`
wait for admission instead of failing on the first attempt. While they wait
they record a waiting request under `.aida/admission-owner/`. Loop
controllers check for it between passes and give up their shared claim
within about a second when idle. No new loop claim starts ahead of the
waiting request. A ship or land waits for review-watch and the auto-train.
A manual train waits only for the auto-train, because review-watch can run
alongside a manual train. Running reviews and train passes are never cut
short. A ship still waits until in-flight reviews settle, and a train pass
keeps its claim until it ends. A yielded review-watch keeps settling earlier
reviews, so a superseded review whose processes have exited is cleared and
does not hold the waiting ship. It does not discover or launch reviews while
it is yielded. The wait is bounded by `[admission] wait_secs`
in `.aida/config.toml`: 180 seconds by default, at most 3600, and 0 to refuse
at once. If the requester gives up, its typed **admission busy** refusal
names the holders (PID, boot/start identity, namespace and purpose when known)
and how long it waited. When a review still in flight is what blocks it, the
refusal names that review's change and the PIDs of its live processes. Every wait for the admission receipt lock counts
against the same bound, so a stalled process holding that lock cannot keep
the requester waiting past it. The refusal then names the lock's holder.
A waiting request is removed when its requester gets
admission, gives up or dies. Each request also expires 30 seconds after its
bound. A request dated ahead of the reader's clock (after a backwards clock
correction) is ignored until what is left of it is within that maximum, so no
request holds claims back for longer. Requests and holder receipts are written by rename, so a reader never
sees one half written. A request file that cannot be parsed (left by an
interrupted write) blocks nothing: it is ignored and removed once it is 30
seconds old. A review-watch that gave up its claim during a manual train
takes it back while that train is still running.
<!-- trace:BUG-2703 | ai:claude -->

To keep the loops off admission for longer, for example during a long
landing session, use `aida advisor loops drain --reason "<why>" --for 2h`
(default 1h, maximum 24h). If a backward clock correction leaves more than
24 hours and 5 minutes remaining, the drain ends permanently and the journal
records its expiry. Do not signal the worker processes. An advisor
with a valid grant can drain or resume, and so can an operator at an
interactive terminal outside any agent session. A process without a grant
that has no terminal, or that an agent identity, a session id or a headless
lane marks as AIDA-managed, is refused. While a drain is
active, both controllers give up their claims at their next pass boundary
and take no new one. The deputy's supervisor does not restart an exited
loop worker. Running reviews and trains finish first. `aida advisor loops
resume` ends the drain early; otherwise it expires on its own. The journal
`.aida/admission-owner/loops-drain.journal` keeps the latest 256 drain,
resume and expiry events, with actor, reason, issue time and expiry. It is
also kept under 256 KiB: with long reasons the oldest events are dropped
sooner. A drain or resume checks its caller's authority once it holds the
journal lock, so a grant revoked while the command waited is refused. An
unreadable journal counts as drained. An authorized `aida advisor loops resume`
can replace it and resume both loops. The new journal records who recovered
it and when. <!-- trace:TASK-3246 | ai:codex --> `aida advisor loops status` and
`train-status` show both workers' claims (review-watch and auto-train) with
their ages, the active drain, and any waiting land, ship or train. A claim
taken by an older build shows an unknown age. In `--json` output this is the
`admission_claims` object. <!-- trace:BUG-2703 | ai:claude -->

Land hands only its direct train child its admission
scope; ordinary grant and merge gates still apply. Eligibility scans and idle
passes do not hold `.aida/train/run.lock`; journal recovery and the selected
train driver take that lock separately. These claims are coordination evidence,
not additional merge or seat authority. All controllers must be upgraded before
relying on this boundary; older binaries do not participate.
<!-- trace:STORY-2857 | ai:codex -->

The deputy supervisor and fixed loop controllers launch from the promoted live
`aida` path (`AIDA_DEV_LIVE_DIR/aida`, default `~/.local/share/aida/live/aida`).
Within a second of a promotion or rollback the supervisor withdraws the
obsolete controller's heartbeat. An idle controller notices within its next
one-second idle check; a train or review dispatch already in progress finishes
before yielding. The supervisor replaces the exited controller in the same tick
that reaps it, without the ten-second failure backoff or a failure count.
Retired controller authority, and so its review descendants, stays valid until
those reviews finish. `loops status` and
`loops train-status` report `worker_binary_sha`, `live_binary_sha`, and
`binary_stale` (null when unavailable). Staleness compares executable inode
identity, so even a rebuild with the same source SHA is detected. After first
installing this fix, restart the old deputy once: an already running older
supervisor cannot acquire the new launch behavior from a promotion alone.
<!-- trace:BUG-2645 | ai:codex -->

Three consecutive service failures persist one advisor mailbox alert per failure
episode, with a stable message ID across delivery retries and restarts. A
successful pass clears the episode; idle backoff does not. Status exposes the
failure count and alert. Inspect the service log and authority binding when an
alert arrives. Ambiguous controller spawns retain their receipt and require the
same operator recovery as review-watch, using `.aida/auto-train/` for train
controller files. Keep `.aida/train/` journals intact during service recovery.
Rework and stale-review release remain separate slices.

<!-- trace:STORY-2691 | ai:codex -->

Each review-watch pass writes `review-watch/last-pass.json` and logs one
timestamped line to `service.log`, quiet passes included: the open changes
considered, reviews dispatched, eligible heads the admission hub did not
admit, changes that found admission busy, and the total refused. The report
keeps at most 16 refusal messages; the total is always kept. One change's
refusal is recorded on that change, and the pass continues with the rest.
Only an unusable watcher state, or lost or superseded controller authority,
stops the pass. Its message reads "review-watch pass stopped while processing
PR-N", naming where the stop happened, not a refusal of that PR. Failed
synchronization or discovery is recorded as a pass too.

`loops status` reports a live controller as `degraded` instead of `running`
when its last pass refused changes or stopped; when its passes have found
admission busy or refused changes and dispatched nothing for 15 minutes; when
a head the admission hub holds for another node has had no recorded review or
carried approval for 60 minutes; when it has not completed a pass for 15
minutes (counted from its start until it reports its first pass); or when the
report cannot be read. A held head keeps its first-seen time across passes
while the same head stays held, and the reason names the PR, head and cause.
Waiting for reviewer capacity, an author, a gate or a retry backoff is not
eligible work. `degraded_reasons` names each cause, and `last_pass` shows the
report. These checks apply to the review watcher only: `loops train-status`
keeps reporting a live auto-train worker as `running`, since train passes
write no discovery report.
<!-- trace:BUG-2674 | ai:claude -->

### Review-watch service recovery

Delegation deliberately only narrows during ordinary rotation. To accept a
wider grant, change deputy, or recover a missing service receipt, the operator
must reset the binding from a host terminal. The same reset fixes a deputy
whose runner binary was deleted or replaced by a promotion: `aida advisor
loops status`, `train-status` and `aida doctor check deputy-binary` name that
deputy, its pid, binary path and age.

1. Pause the recorded deputy with `aida deputy shell pause --name NAME`.
   Inspect `aida advisor loops status`, `service.json`, `service.log` and the
   ordinary review receipts. Let any recorded controller exit and let the
   supervisor observe it; with an intact receipt it clears `worker` and
   `child_grant` and retains the grant in `retired_grants` until reviews finish.
   If `review_blockers` lists an orphaned reservation (including one with no
   dispatcher identity), first confirm from host evidence that no descendant
   survives, then run `aida review watch --release PR-N` for that reservation.
   Release clears it only when no recorded process is alive; missing dispatcher
   identity alone does not establish that an unrecorded descendant has exited.
   Wait for all retired grants to be revoked before resetting the receipt.
   If the receipt is missing or ambiguous, identify the controller from host process/grant records and
   establish that it and its descendants have exited. Do not infer exit from
   missing or sandbox-invisible PIDs. If a surviving grant cannot be reconciled,
   wait for its parent advisor grant to expire before proceeding.
2. Stop the operator-started deputy with Ctrl-C in its host terminal. Confirm
   no controller remains. Keep the ordinary `state.json`, `initialized`,
   history and dispatcher receipts: those still fence live review descendants.
3. From the main checkout, remove only the service binding receipts:
   `rm -f .aida/review-watch/service.json .aida/review-watch/service-initialized`.
   Do not delete the directory or ordinary review reservations.
4. Restart the deputy, bind it using the intended advisor grant with
   `aida advisor loops rebind --deputy NAME` from the operator's advisor
   terminal, then launch the new advisor. Check `aida advisor loops status`.

This manual reset is not an automated stop command. Unknown process evidence
must be resolved before removing service receipts. The supervisor checks every
second, refreshes its heartbeat every two seconds, and writes unchanged blocked
state only when it changes; the initialization marker is synced only at creation.
<!-- trace:STORY-2571 | ai:codex -->

`aida review watch` discovers open, non-draft GitHub PRs or GitLab MRs and
starts ordinary attested reviewers as soon as a head is eligible. It does not
wait for CI. Run it from a shell with a validated grant that delegates the
reviewer seat. `--once` performs one discovery pass and leaves admitted reviews
running; the ordinary loop polls every 10 seconds. `--interval` accepts 1–3600
seconds, and `--max-concurrent` accepts 1–8 reviewers. When omitted, it uses
`[review_watch] max_concurrent` in `.aida/config.toml`, defaulting to 2 when
absent. This repository configures 4. <!-- trace:TASK-3472 | ai:codex -->
The fixed service also prunes local orphan reservations for changes absent from
complete discovery, including when its retired-controller limit is reached. Live
processes and process-group descendants, unrecorded descendants, and distributed
claims retain their protection.
A growing service failure streak above `[review_watch] failure_escalation_threshold`
(default 100, positive integer) repeatedly requests operator push notification
through the configured notify transport, in addition to the initial advisor mail.
Requests have a persisted ten-minute backoff, including failed push attempts;
mailbox delivery continues after a push failure. Notify rate limits and quiet
hours also apply.
<!-- trace:BUG-2640 | ai:codex -->

`--vendor` uses the ordinary queue-work vendor selection when omitted.

#### Pausing review launches

An advisor with a valid grant, or an operator at an interactive terminal
outside any agent session, can run
`aida review watch pause --reason "landing-driver cutover" --for 1h`.
A process without a grant that has no terminal or belongs to an agent
session is refused.
`--for` accepts seconds or a duration such as `30m` or `2h`. The default and
maximum come from `[review] watch_pause_default` and `[review] watch_pause_max`
in `.aida/config.toml` (1h and 24h when unset; the maximum cannot exceed 7 days).
A second pause replaces the current deadline and records a new audit event.
`aida review watch status` shows the effective pause and outstanding review
reservations. `aida review watch resume` clears an active pause.

The pause is a record, not a lock. Watchers that share the project's
main-worktree runtime read it where they would launch a new review and skip
the launch, logging who paused and why. A reserved dispatcher checks again
before it starts queue work. Already launched queue work and its reviewers
continue to completion. Merge-train member reservations, reaping and
stale-head reconciliation are unaffected.
The versioned local journal at `.aida/review-watch/pause.json` survives watcher
restart and retains the latest 256 pause, resume and expiry events. Pause
records include the actor, reason, issue time and expiry time; resume records
include the actor. A pause expires on its own at its deadline, and the expiry
is recorded the next time a watcher or `status` reads the pause.

For the landing-driver cutover, pause review launches before stopping the
legacy controllers through their supervisor and confirming their descendants
have exited. A live controller retains its land-exclusion lock during a pause.
On rollback, stop the land driver and confirm its descendants have exited,
then use `aida review watch resume` before restarting the legacy review
watcher. Restored launches still require the ordinary grant, controller and
review checks. <!-- trace:BUG-2650 | ai:claude -->

A refusal or setup failure for one change is reported against that change and
leaves the watcher processing the other changes in the same pass, including
with `--once`. The reason is visible in `aida awaiting`; observed pickup exits
also retain their attempt diagnostic. Watch-level failures, such as an invalid
grant or unusable shared state, still exit nonzero.
<!-- trace:BUG-2471 | ai:codex -->

Landing PRs with a `train/` head branch are excluded before review probes or
reservations: their members are reviewed individually. The watcher logs
`train PR: not reviewed` once per change during a watcher run.
<!-- trace:BUG-2472 | ai:codex -->

The selected forge CLI (`gh` or `glab`) must be on PATH. Git/forge probes have
per-command timeouts; the watcher avoids unbounded version-detection probes.
Initial root resolution and later probes clear ambient Git routing variables.
Discovery pins origin's forge host/project and fetches each change's own
target branch (GitHub `baseRefName`, GitLab `target_branch`) and head into
private temporary refs. It fetches by remote name, so a credential stored in
the origin URL never appears in process arguments. A missing or invalid base,
unknown metadata, head movement, or unreadable base evidence refuses dispatch.
A stale base with overlapping changed paths receives a local mailbox request to
merge the change's base branch, named in the notice; a stale non-overlapping head remains reviewable. The
recipient is the exact forge author login/username, with no inferred mapping to
an agent seat. Read that identity's mailbox with `aida mailbox inbox <login>`.

<!-- trace:BUG-2426 | ai:claude -->
A notified stale head is not left waiting forever. On a later pass, if no live
session lease holds the change's branch (its author lane has exited), the
watcher runs `gh pr update-branch` once for that head, and the merged head is
reviewed when discovery reports it. This is the only branch write the watcher
makes. While the author's session is live, the watcher leaves the merge to
the author. A failure that may be transient (a timeout, or a non-conflict
forge error) is retried once on a later pass. The watcher routes the change to
the advisor's mailbox once, with a subject such as "PR-N behind main with
overlap; update-branch conflicts", when the forge refuses the update
(conflicts), the update cannot run (GitLab merge requests) or fails again on
its retry, the forge did not report the branch so the author's liveness cannot
be judged, or an accepted update produces no new head within 30 minutes.
`aida awaiting` lists every change the
watcher is parking, with its reason and since when (`review_watch_skipped` in
`--json`). Changes that are only waiting for a reviewer slot, or that are under
review or already reviewed, are not listed.

<!-- trace:STORY-2821 | ai:claude -->
Which stale heads are held back is the project's `[review] stale_base`
setting in `.aida/config.toml` (see `aida config` in Project setup). The
paragraphs above describe the default, `refuse-on-overlap`. Under
`refuse-on-conflict` the watcher reviews a stale head that overlaps its base
and notifies the author only when the base no longer merges cleanly into the
head; only such a conflicting head reaches the branch update and the advisor
routing. Under `warn` every stale head is reviewed. In both, the watcher never
runs `gh pr update-branch` on a head that merely overlaps its base.

On enrolled publishing hosts, watcher discovery first synchronizes committed
publications. Distributed admission additionally requires explicit trusted
`[review] admission_hub` and `admission_ref` settings. A signed claim at the single
GitHub authority must be accepted and confirmed before dispatch; GitLab and
bridges only mirror, with no failover. Synced publications answer even without a
local verdict directory and override contradictory local history. Active earlier
heads and uncertain outcomes retain their hub claims. Local `--release` cannot
clear a distributed claim. See [second-node setup and recovery](../agents/second-review-node.md#run-distributed-watchers).
<!-- trace:STORY-2492 | ai:codex -->

Version-1 atomic state lives under the main worktree's `.aida/review-watch/`.
Permanent admission and per-change lock files coordinate watcher instances.
Each launch is reserved before spawn, and its dispatcher records PID, process
start identity and boot ID before calling `queue work ... --role reviewer
--no-human`. Pending/running receipts count toward global capacity, even after
a PID disappears or is reused. When the dispatcher observes queue work exit
unsuccessfully (a stale-base or intermediate-only refusal, a reviewer lease
already held, or a launch-boundary revalidation failure), it records the
attempt as exited with the last line of its log. That frees the slot, the head
uses the existing bounded setup retry policy, and a later head dispatches normally.
A review that ends without a verdict for its head retries after 60 seconds,
then 120 seconds, with at most three attempts per head. A `WAITING` verdict
also permits a fresh review after a 20-minute backoff, sharing that same
three-attempt budget; approvals and change requests still consume the head.
This bounded backoff permits re-review after CI or other external evidence
changes without requiring a manual release. Retry counts and
backoff deadlines survive watcher restarts; a new head resets them. Exhaustion
names the change, head and last diagnostic in `aida advisor loops status`.
Inspect the logs and use `aida review watch --release PR-N` (or `MR-N`) for
operator recovery. Live or ambiguous descendants still prevent a retry.
With a distributed admission hub, the stopped owner records a signed
`Terminal` with `NoVerdict` or `Inconclusive` (WAITING) evidence. Only that
terminal permits the new `Retry` claim for the same head, and the hub independently caps started attempts at three.
An active claim or a conclusive durable verdict refuses readmission; a
terminal recorded with a conclusive verdict (`Verdict` evidence) stays consumed.
An unprefixed terminal written before this change is recoverable only while the
head's synced outcome is `WAITING`. A conclusive publication from any node
takes precedence over a peer's `WAITING` at the same head, so a peer approval
ends the wait and a peer change request is never hidden. Every watcher, with or
without a local attempt, honours the same 20-minute deadline measured from the
signed `WAITING` publication. Local release does not reset the hub's attempt cap.
<!-- trace:BUG-2518 trace:BUG-2521 | ai:codex ai:claude -->

The parent records each dispatcher's process identity; if a dispatcher exits before claiming its
reservation (a refused grant, an unusable store, a timed-out claim), any
watcher, including a restarted one, records the reservation as exited and
frees its slot. Only a dispatcher lost after claiming, before recording an
outcome, stays reserved until its exact process (start identity and boot ID)
is gone. The review is carried by the reviewer process that queue work
launches, and queue work and the reviewer can each outlive their parent. So
the dispatcher records queue work's identity, queue work records the
reviewer's identity before waiting on it, and the slot is freed (recorded as
exited) only once the dispatcher, queue work and the reviewer are all gone. If
either process was being spawned but never recorded, the attempt stays held
and the capacity refusal names it with the recovery step: confirm no `queue
work` or reviewer process for that change remains, then record the attempt as
exited while no watcher runs. The watcher signals a process only to supersede
a review (below). Terminal receipts
retry through lock contention for the same window as the claim. The capacity refusal names each
holder's change, head and token. A missing/corrupt/unsafe state file refuses
reinitialization; inspect the state, dispatcher logs in `review-watch/logs/`,
and `aida session leases --all` before operator recovery. Do not delete lock
files or clear ambiguous receipts while a reviewer may still be running.
Changes skipped only while under review, already reviewed, or waiting for
capacity leave no state, and state for changes no longer open
and non-draft is pruned on each complete discovery pass unless an attempt is
still live. Observed blocking review identities are kept per change in
`review-watch/history/`, which pruning never removes, so a draft toggle or a
close and reopen cannot reset the round count. In the continuous loop a refusal for one change is logged and the
pass continues; only an unusable state file stops the watcher. `--once`
reports any refusal.

Stale-head notifications have deterministic IDs and retry without overwriting
mailbox reader flags. Delivery is recorded only after successful publication.
A head is launched once. Rounds follow the ordinary review policy: only
request-changes or rejected verdicts (the reviews that leave a findings block)
consume a round, so an approved head later merged with its base branch is
re-reviewed at round 1 with the full-sweep contract, and a third blocking
round is refused. Existing manual/drain verdicts and their retained archives
count the same way; current/archive
copies deduplicate using the verdict writer's recording identity. Admission
retains those identities in private watcher state before queue work clears the
current verdict, including legacy rounds without an archive. Canonical history
uses ordinary writer permissions; watcher state and locks require mode 0600. History is
rechecked before queue work and at the final vendor boundary; unreadable or
unidentifiable history refuses dispatch. The round prompt comes from that
combined count. Ordinary queue-work risk and review authority checks still apply. Review instructions forbid local
Cargo, tests/builds, merge, and branch updates. The watcher adds no verdict
authority and takes no merge action; its ship-readiness report (below) only
reports.

### Superseding a review when the head changes
<!-- trace:TASK-1945 | ai:claude -->

When discovery sees an open, non-draft change at a new head while a review of
an earlier head is reserved or running, the watcher re-reads the head from the
forge once and then supersedes the earlier review. A closed or draft change is
never a trigger. First it records a durable supersede receipt in the attempt
(the new head and the time). From then on the attempt can record no new queue
work or reviewer process, so a dispatcher that has not spawned yet spawns
nothing. The attempt keeps its capacity slot until every one of its processes
is confirmed gone.

It then asks the review's processes to terminate (SIGTERM) and kills them
(SIGKILL) if they are still running 20 seconds later. Each signal is claimed in
the receipt before it is sent, so two watchers, or a restarted one, never
signal twice. Every signal goes through a pidfd, and the process it pins must
still match the recorded identity (kernel start time and boot ID), be owned by
the same user, and sit in the dispatcher's recorded process group. A reused PID
is treated as gone and is never signalled. Other members of that group (the
vendor's own children, say) are signalled only when their parent chain reaches
a recorded process that is still running. A member that cannot be proved to
belong to the review is never signalled. A process that left the group is not
covered by group signalling: Claude Code's Bash tool, for example, runs each
command under `setsid`, so those commands sit in a session and group of their
own. Recorded processes are signalled leaf first: reviewer, queue work, then
dispatcher. The watcher never signals a
whole process group, and it never touches session leases, worktrees, verdict
files or merge-hold markers; `aida session reap` handles those as usual.

The new head is admitted only after the earlier review's recorded processes,
its process group and any process it was still spawning are all confirmed
gone. A superseded review that was stopped before it recorded a verdict uses
no review round; one that had already recorded a verdict counts toward the
round history like any other review. The slot
stays held, and nothing is signalled blind, when signalling is unsafe or
fails: no pidfd support (ENOSYS) or a platform other than Linux, a permission
error, an identity in an unexpected process group, a process that survives
SIGKILL, or a group member that cannot be proved ours. Each pass reports the
cause, and the capacity refusal and `aida ps` (a "Review-watch slots held"
section; `review_watch_held` in `--json`) show it. Once you have stopped the
remaining processes yourself, `aida review watch --release PR-N` clears the
attempt. It stays refused while any recorded process is still running. An
attempt recorded before process groups were kept gets per-process signals
only, with no group sweep.

Reviewers can record `aida review record <SPEC> --verdict approved --no-carry`
to require fresh review whenever the head changes, including a clean merge from
main. The approval remains valid at its exact reviewed head. The policy is part
of the authenticated recording and signed publication; older approvals default
to carry-eligible. A later reviewer recording sets the policy anew. Cached
carry-over proofs cannot override a no-carry approval. `--no-carry` is refused
for other verdicts.
<!-- trace:STORY-2696 | ai:codex -->

An authorized approval at an older head can also suppress review dispatch after
clean merges of the protected default branch. Both dispatch checks reconcile
the live verdict corpus and require a durable carry-over proof naming the
reviewed head, current head and refreshed base tip. Standing non-approvals,
malformed or missing-SHA evidence, unavailable protected-tip refreshes, and
unrecordable proofs do not suppress review. This grants no ship readiness:
CI must pass at the current head, and merge holds still apply.

A refusal hold's release condition can use the same coverage, while preserving
the original reviewed SHA and every other clearance obligation. The merge
remains pinned to the current head. `aida review verdict PR-N` reports
“APPROVED at H, carried to H2” with the protected base tip; `--json` includes
an optional `coverage` object with `reviewed_sha`, `head_sha` and the full
`proof`. Reading the verdict does not record a new approval or proof.
<!-- trace:STORY-2694 | ai:codex -->

An approval at the current head shows the observed next actor. A pending STRICT
pre-merge review appears on its own line when the approval or corpus gate still
requires review under strict freshness. Hold-clear wake lines identify the
superseded review head when known and report whether current-head approval was
verified during clearance. `aida session handoff --write` checks explicit
operator-waiting claims on lines or lists containing `#N` or `PR-N` references.
It warns with the observed next actor when the operator ask is unsupported and
saves the handoff as written.
<!-- trace:STORY-2893 | ai:codex -->


New gate-ledger verdict events also record a versioned advisory risk assessment,
computed from the committed diff against the pinned protected-base tip. The tier
is `FASTTRACK`, `STANDARD` or `STRICT`, with repository, base/head and reasons.
Sensitive paths take precedence across the whole diff, including both rename
paths. Version 1 also uses `STRICT` above 500 changed lines or 20 paths,
for executable/symlink/submodule evidence and possible test-oracle weakening;
unavailable or unsupported evidence is `STRICT`. `aida review verdict`
shows the stored tier and reasons as advisory only; `--json` includes `risk`.
Older records have no assessment. This does not change review depth, blocking
rules, hold clearance, fast-track eligibility or train admission. Incoming
reviewer-supplied tiers are not authoritative; the ledger writer computes its
own evidence on each verdict.
<!-- trace:STORY-2698 | ai:codex -->

### Ship-readiness report
<!-- trace:TASK-1945 | ai:claude -->

Once a change has a recorded verdict and no review of it is reserved, running
or being superseded, the watcher judges whether it is ready to ship, at most
once every two minutes per head. It reads the evidence `aida pr ship` checks,
read-only, and stops at the first refusal:

- no live review marker covers the head;
- no merge hold of any kind is set (a marker, an unreadable marker, or the
  forge label). The report names the hold; the watcher never releases one;
- the head is 0 commits behind its base. A head behind only on paths it does
  not touch is "ready after its branch is updated" (`gh pr update-branch N`,
  or on GitLab a merge of the target branch into the source branch); one
  behind with overlapping paths is not ready. The advice is always a merge:
  a rebase rewrites the change's own commits, so its approval no longer
  carries over;
- an authorized, non-author approval covers the head, through the same
  decision `aida pr ship` makes, including the carry-over of an approval over
  clean merges of the base branch. The verdict corpus must not refuse the
  head;
- every CI check on the head commit has finished and passed (success,
  neutral or skipped), and every check the project requires is among them.
  A project names its required checks in `.aida/config.toml`; unset
  requires none beyond every check passing. AIDA requires its
  `Build (ubuntu-latest)` check, which requires every CI lane:

  ```toml
  [review_watch]
  required_checks = ["Build (ubuntu-latest)"]
  ```

  CI is read by commit SHA: GitHub check runs and commit statuses, or GitLab
  job statuses. No checks, a pending or failed check, a missing required
  check, an unreadable config, or a failed read is not ready;
- a final forge read finds the head unchanged.

Each judgement prints `PR-N at <head>: ready | ready after its branch is
updated | not ready: <reason>` on stderr. The last one per change is shown
by `aida ps` (a "Review-watch readiness" section; `review_watch_ready` in
`--json`). It is display only: `aida pr ship` checks everything again. A
head with a wake still waiting for delivery is judged again on the next
pass; otherwise it waits out the two minutes.

When a change becomes ready, the watcher mails the advisor once per head,
readiness and approval. The mail names the command to run (`aida pr ship N`,
or the branch update first) and an actionable `ReviewWatchReady` event lets
`aida watch --emit-wakes` wake a supervisor. The mail has a deterministic ID
and is recorded as sent only after both the mail and the event succeed, so a
failure is retried without a duplicate mail. The watcher never merges, pushes
or updates a branch; an active fire-mode mandate consumer acts through the
ordinary `aida pr ship`.

With `aida watch --emit-wakes --seat product`, every feed skips jobs due for other seats and mail addressed to another known seat, while keeping broadcasts, failed jobs and mail to people or sessions.

For a harness woken by command completion, run `aida watch --until-wake --seat product --for 2h --only mail-received` in the background. Repeat `--only` to accept more verbs or omit it for every wake. The same seat filter applies. The command collects 20 seconds after the first match or reports no event after the timeout (default 2h). Follow its final line to restart unless another wait took over.

The first wait starts at EOF. Later waits resume from the local `.aida/` mark for that seat, including one rotated file. A wait without `--seat` has its own mark, separate from the seat named `all`. Only the newest 50 matches print. Filtered events are passed over, and an interruption before saving can replay lines.

### Review notices
<!-- trace:TASK-1945 | ai:claude -->

The same pass sends two more notices, each once:

- **Findings.** When a review of the current head requested changes (or
  rejected it), and no approval of that head followed, the change author gets
  one mail per verdict. It goes to the AIDA identity the forge login maps to
  (the advisor when none does), the same mapping the merge-base notice uses.
  The mail names the findings file (`.aida/review-verdicts/PR-N.json`, plus
  the archived round file when the verdict was also archived), the round
  number, and whether this was the last round. A new blocking verdict, on a
  new head or the same one, is a new mail.
- **Round cap.** Set `[review] max_rounds` in the main worktree’s
  `.aida/config.toml` to a positive integer. The default is 2 and AIDA sets 4.
  Restart the watcher after changing the value. The watcher dispatches eligible
  heads. The round cap still stops dispatch of an unreviewed head. At the cap,
  an unreviewed, conflicting or otherwise blocked head can wake the advisor.
  The mail names the available verdict sources, including
  gate ledger and synced publication paths. A `manual-review-requested` event
  records the advisory wake in the gate ledger.
  <!-- trace:BUG-2548 | ai:codex -->

Like the ready wake, each notice has a deterministic ID and is recorded as
sent only after delivery. A failed delivery is retried on a later pass and
does not stop the readiness report.
<!-- trace:TASK-1993 | ai:codex -->

Launch setup keeps invocation receipts before Git allocation. Fresh worktrees
materialize at a private staging path and publish to the requested absent path
only after checkout succeeds. Even a failing post-checkout hook triggers cleanup.
Cleanup verifies the worktree's `.git` pointer and deletes a newly created branch
only while its ref still equals the recorded start commit. Pre-existing paths,
branches, adopted leases, and changed identities are retained with recovery
instructions. Shared claims carry optional invocation IDs; rollback compares the
exact acquired claim under the store lock and publishes outside that lock.
Legacy claims remain readable and are never adopted as rollback authority.
<!-- trace:BUG-2188 | ai:codex -->

Pickup checks branch/worktree ownership before pulling the spec store. A clean
review worktree with proven ended ownership can be retired automatically after
its commits are confirmed covered by the forge head and its merge holds are
preserved. Live, unknown, dirty, locked or unpublished work remains protected.
A refused launch reports successful rollback only after its lease file is gone;
retained ownership instead produces a cleanup error naming the lease.
<!-- trace:BUG-2548 | ai:codex -->

### Pipeline stall alarms

<!-- trace:STORY-2476 | ai:codex -->
`aida supervise stalls --json` previews six independent alarms without writing
runtime state, queue data, eligibility caches, mail or notification receipts.
Run `aida supervise stalls --execute --json` every few minutes from a host job,
or use the same detector integrated into `aida supervise watch --execute`.
A watch preview also previews these alarms; watch JSON keeps its objective
report on stdout and emits the alarm report on stderr.

The continuous alarms require `--threshold-mins N` minutes of observations
(default 30, minimum 15), on both `stalls` and `watch`:

- `pipeline-idle`: no worker lane is running, no PR is ship-ready, and a PR
  has red CI/current-head request-changes or the project has queued work.
  Any implementer/reviewer lane, running train or ready PR suppresses this kind.
  Role-less, integrator, advisor and product seats do not count as worker lanes.
- `ready-without-train`: a PR is ship-ready and no train is running. Worker
  activity does not suppress this kind.
- `under-cap`: occupied implementer worktrees are below `[queue]
  standalone_implementer_cap` and project work is queued, continuously for N
  minutes. Reviewer, train and ready-PR activity do not suppress it.
- `no-merge-90m`: the most recent actual GitHub PR merge is at least 90 minutes
  old. It fires on the first conclusive tick, independently of work or lanes.
  It reads `mergedAt`, never default-branch commit age. Empty, malformed or
  saturated merge history without a provable maximum stays unknown.
- `stale-advisor-mail`: a verified live advisor has unread or pending mail at
  least N minutes old. It fires immediately at that age, without another N-minute
  delay. Read mail clears the signal; reading does not establish action.
  Passive inspection neither binds role deliveries nor ACKs mail. Detector
  requests from `aida-pipeline-detector` labeled `Pipeline stall alarm` are
  excluded from this predicate; the same subject from another sender counts.
  With no verified live advisor subject, this kind is explicitly unknown:
  passive inspection cannot attribute unread role mail to an absent reader.
  Other due kinds still use the configured operator notification fallback.
- `empty-rework-exit`: an existing empty-rework retry receipt matches an open
  PR’s unchanged head and current red CI, conflict or request-changes. It fires
  immediately and clears when the PR closes, changes head or loses those blockers.
  Missing/unreadable PR evidence or corrupt receipts stays unknown.

<!-- trace:TASK-3075 | ai:codex -->
Capacity counts verified live implementer worktrees once across leases and
registry records, including distinct harness/MCP processes in the same lane.
An invisible process or missing start identity leaves capacity unknown.

Readiness uses current-head local review, required CI, mergeability, holds and
reviewer activity, without the eligible-idle display's age filter. The detector
uses the latest timestamped attempt of each check and reports `merge-hold-gate`
through the hold blocker, excluding it from CI failures and failed-job log reads.
StatusContext failures without job logs are labeled as unavailable test evidence.
Process identity comes from leases, the registry and train ownership, including PID
namespace checks. Unsupported forges, failed/partial forge reads and invisible
processes remain unknown. Unknown predicates, cleared predicates, backwards
clocks and gaps over 15 minutes reset their continuous timer. Age/event kinds
retain accepted delivery across unknown and false ticks, clock changes and
observation gaps for the same evidence identity (including pending CI reruns);
a new merge timestamp, oldest-mail ID or empty-rework head re-arms that kind.
Empty-rework delivery is tracked separately for each receipt key/head: changes
to the set of blocked PRs do not resend already accepted heads. Settled episodes
are pruned when their receipt is removed/replaced, the head changes, or the PR
closes. Unknown evidence preserves episodes; unresolved delivery reservations
remain even after the receipt/head clears.
Schedule ticks more frequently than that gap; `watch --execute` rejects `--interval` above 900 seconds.
A preview never advances an observation timer.

Execute ticks serialize through the permanent main-worktree
`.aida/pipeline-stalls.lock` sidecar and atomically replace the
versioned `.aida/pipeline-stalls.json` state. Alarm state I/O failures are
reported as unknown by watch; its objective/redrive reporting continues.
The digest names draft/hold/review/CI/conflict blockers and only applicable
unblocking commands; ship-ready PRs get a ship command. At delivery time, up to
four failed job logs are read with five-second timeouts and 1 MiB caps for failing tests
and panic lines. Missing logs or exhausted budgets are labeled unavailable.
One bounded actionable digest covers due kinds: an urgent mailbox
`kind=request` to the live advisor, or the configured operator notification
fallback. Version 2 alarm state retains an episode UUID, exact persisted request
ID and immutable fingerprint. Delivery results distinguish mailbox persistence,
operator sent, operator queued, refusal and uncertainty. JSON `accepted` means
mailbox persistence or operator sent; queued is reported separately under
`deliveries`. Neither persistence nor transport acceptance proves read or action.

A delivery reservation is persisted before sending. Known refusal is retryable;
a crash, ambiguous failure or failed post-send write retains its reservation
and suppresses duplicate advisor copies. A v1 episode without a request ID is
reported as **action unknown** and closed on the next evaluation; no recovery
command exists. A later evaluation may start a fresh episode. Invalid or unsupported
state errors name the state file: inspect it, then remove it to reset tracking.

While a predicate remains continuously true, its request escalates after 30
minutes without an authorized disposition. An `acted` or `declined` response
closes the response obligation, but a stall persisting another 30 minutes after
the response escalates with the actor, reason and evidence. `deferred` postpones
escalation until its deadline. Deferral expiry has a separate notice even if an
unresolved notice was already sent before the deferral. A malformed deferral
without a deadline is reported as unknown and uses 30 minutes after its receipt
timestamp as a fixed fallback. Neither notice consumes the later persistent-stall
notice. Operator-direct initial delivery has no advisor request to disposition; its notice says the stall persists
with no advisor request. Only the latest authorized revision matching the
exact request ID and fingerprint counts. Unknown observations, backwards clocks
and gaps over 15 minutes restart escalation continuity without resending the
request. Known predicate recovery closes continuous episodes; age/event kinds
retain their per-evidence delivery suppression as described above.

Escalation uses the existing operator notifier with distinct episode-specific
`_unresolved`, `_deferral` and `_persistent` rules and a ten-second command timeout.
Quiet hours queue it; operator opt-out is respected. Each escalation kind is sent or queued at
most once per episode. Refusal retries on a later tick; uncertainty retains a
reservation and reports unknown.
Previews report due escalation without writes, notification calls or receipts.
<!-- trace:TASK-b6b1278890774ef993d2ebc327862470-868 | ai:codex -->

This detector never starts work, ends a session, releases a lease or merges.
Codex uses the existing armed mailbox wake service. Explicit recipient responses
use [`aida mailbox disposition`](../advanced/mailbox.md#explicit-responses-to-requests),
independently of read ACKs. Reading, replying or accepting a wake is not action.
Claude/Antigravity wake delivery remains separate work.
<!-- trace:TASK-3074 | ai:codex -->

### `aida own release`

**What it does.** Releases an exact ownership key from a human host terminal,
recording an operator override in the ownership journal. Keys use the directory
and file stem under `.aida/ownership`, for example `train/origin-12` or
`change/origin-9`. Releasing a train also releases its rider reservations.

**Reach for it when** — stale or unknown ownership blocks a rider or reviewer
and the operator has established that the reservation should end. If a failed
train acquisition left only a rider record, release that change key directly.

**Don't reach for it when** — a session should simply finish normally. Release
leaves leases, worktrees and cargo targets intact; use guarded `aida session end`
for retirement. An agent session or a noninteractive caller cannot override.

**Example.** `aida own release train/origin-12`

Manual `aida review claim` markers expire after their requested TTL. Ownership
can override that expiry only when its process identity matches the marker;
a previous closed review at the same head cannot clear a new claim. Unrelated
unreadable records do not disable TTL expiry or an exact-key operator release.
Abbreviated and differently cased head SHAs match the merge gate's comparison.
Store discovery failures and store-wide read failures (including lock timeouts
and failed pending-batch recovery) retain pid-backed markers even after process
death or TTL expiry. Repair the store and retry, or explicitly clear the marker
with `aida review claim --pr <N> --release`.

After PR handoff, the lease remains the seat's cleanup handle. A dead handing-off
session with a clean, published tree can end through the guarded relaunch path.
A later `aida ship` from that detached seat restores its leased branch only if
both HEAD and the branch still equal the recorded PR head and Git permits the
checkout. A moved branch or another session's handoff refuses recovery.
<!-- trace:STORY-2325 | ai:codex -->

Conditional relay/seat handoffs use
`aida session handoff --seat advisor --write handoff.md --spec <spec-id> --until 'pr:42=merged'`.
This parks the named spec using the same typed condition and hold policy as
`aida defer`, and includes the canonical trigger in the handoff note. The
hourly `defer-resurface` job evaluates that spec; a met condition resurfaces it.
Conditional handoffs use the same per-write store auto-push policy as `aida defer`.
The deferral is saved before the note: if note I/O fails, the error names the
saved spec and trigger. Repair the note and retry; the deferral remains active.
This does not automatically execute the handoff instructions or launch a seat.
Free-text triggers are refused. Use `--until manual:<who> --reason '<explanation>'`
for a human decision; this retains an operator hold and routes old manual
conditions to the human queue after 14 days.
<!-- trace:STORY-2402 | ai:codex -->

<!-- trace:BUG-2500 | ai:codex -->
<!-- trace:STORY-2697 | ai:codex -->
A defect-free head receives `approved` even while CI is pending or running;
include "CI pending at review time" in the rationale. Readiness still requires
successful exact-head CI, including after clean-merge approval carry-over.
An approved member may enter a train before its CI settles, but landing still
requires successful stacked-tip CI. Approval may release an eligible Rework
hold before CI settles; releasing a hold merges nothing. Ordinary ship CI
gates and their existing opt-outs are unchanged. A CI failure keeps readiness
blocked; fixing it creates a new head requiring review or eligible carry-over.

A review blocked on independent external evidence (such as an operator-only
canary), or a specific named test result needed for judgment, records `waiting`
(displayed `WAITING`), with a summary naming the dependency, responsible actor
and resume condition, and no substantive findings. Code defects still require
`request-changes`. Waiting blocks completion and merge without implementer
rework, repeat-findings credit or a Rework hold. Existing holds remain intact.
A fresh recorded review at the current head ends an active change's wait;
green CI or a changed head alone does not. There is no automatic resume service.

When the reviewed batch PR or MR is confirmed merged or closed, queue pickup
and merge reconciliation retire that batch's wait even for a Refs-only batch
whose spec remains in progress. A review URL must name this repository; an
index-only association also needs a matching reviewed head. Unknown forge
evidence retains the wait. Closure annotates the exact source round and key,
preserves signed publications, and supplies neither approval nor spec completion.
Independent findings and newer waits remain actionable.
<!-- trace:BUG-2525 | ai:codex -->

### Review freshness assurance

<!-- trace:STORY-2763 | ai:codex -->
The trusted default-branch `.aida/config.toml` controls review freshness:

```toml
[review]
freshness = "fast"
freshness_strict_paths = []
```

`fast` reviews the diff of an automatic merge into the current protected base,
without updating the PR branch. The verdict still names the original PR head.
Freshness decides what evidence a review records; which stale heads a reviewer
launch refuses is the `[review] stale_base` setting alone. When that setting
refuses a `fast` head its base no longer merges into, the work is routed back
to the implementer instead of the author being asked to merge. When it lets
such a head through (`warn`, or `aida queue work --allow-stale-base`), the review runs on the
ordinary diff, since no merged tree exists.
An existing authorized approval survives only when the shared gate proves clean
base merges and unchanged patch identity; CI at the current head is still required.
A resolved conflict or edited merge requires a delta review of the resolution or
manual edits, with current-base context. Blocking rounds with identical patch IDs
count once. Unknown old patch evidence retains the original round count.

`strict` requires a fresh review for each head and counts every blocking head toward the review cap. To force strict
assurance on selected paths even under fast policy, use for example
`freshness_strict_paths = ["aida-cli-lib/src/gate/**"]`. Patterns support literal
paths, `*`, `**`, and `?`; unsupported syntax refuses fast assurance. Renames
consider both old and new paths. This repository uses fast with no overrides.

These keys are protected operator configuration. Check the effective policy with
`aida config show` and edit `.aida/config.toml` on the trusted default branch. An agent's branch-local
copy cannot lower assurance. Missing or unreadable trusted configuration and
invalid policy select strict. In a readable config, omitted keys default to fast
with no path overrides. Raising policy to strict also disables historical cached
carry-over proofs. The gate ledger retains carry-over, delta-admission, conflict
routing and skipped-round evidence; `aida gate state` names the current policy
and the applicable carry-over proof event.

### Project review blocking tiers

<!-- trace:TASK-3814 | ai:codex -->
<!-- trace:STORY-2913 | ai:claude -->
`[review] blocking_tiers` names the finding classes that block a merge.
Findings outside the list are deferred for follow-up.

<!-- trace:TASK-4029 | ai:codex -->
`[review] deferred_findings` in the trusted default branch's `.aida/config.toml`
sets where tier-policy deferrals go. `"spec"` (the default) creates a linked
draft follow-up spec for each finding. `"comment"` adds one comment per finding
to the source spec. Retries deduplicate by finding hash on the source, including
previously filed linked follow-ups. Without blocking tiers, explicit deferrals
use source comments in `"comment"` mode and the findings sweep in `"spec"` mode.

```toml
[review]
blocking_tiers = ["p1", "data-loss", "security-authority-bypass", "unmet-claimed-ac"]
```

The list takes classes from this registry:

| Class | Meaning |
|---|---|
| `p1` | priority-1 defect: wrong behaviour users will hit |
| `p2` | priority-2 defect: real but contained |
| `p3` | priority-3 observation: minor or cosmetic defect |
| `data-loss` | data can be lost, corrupted or silently dropped |
| `security-authority-bypass` | a security defect, or a path that grants, checks or bypasses authority wrongly |
| `unmet-claimed-ac` | an acceptance criterion the change claims to meet is not met |
| `test-gap` | changed behaviour has no test that would fail without it |
| `style` | style, naming or readability only |

Names are case-insensitive. The earlier spellings `security` and
`authority-bypass` are accepted for `security-authority-bypass`, `acceptance`
for `unmet-claimed-ac`, and `untested-path`, `missing-test`, `untested` and
`mutation-kill` for `test-gap`.

Reviews read the list only from the default branch's `.aida/config.toml`,
never from the working tree. A branch therefore cannot relax the policy its own
review runs under. The setting is unset by default. Then no finding is
routed to a follow-up by class, and review behaves as before the setting
existed: a finding blocks unless the reviewer explicitly records it as
`deferred` with a severity and a one-line rationale. An unknown class, an empty
list, a value of the wrong type or a default-branch config that exists but
cannot be read fails closed: every finding blocks, including one the reviewer
marked `deferred`, and review prompts say so. An invalid list therefore never
produces fewer blockers than any valid list.

Two rules apply whatever the list says. `security-authority-bypass` findings
always block. `test-gap` findings in gate, sandbox, authority, seat or
containment code always block. Mark such a finding with the
`blocking_tier` `mutation-kill` or `untested-path`, or give it a `test-gap`
class plus a `file` member naming that code. A finding without a registry
`blocking_tier` also blocks.

Every review prompt, including the prompt a launched reviewer starts with,
quotes the active list and where it came from, and
`aida config show` lists it under `[review]` with its source. Changing it
decides what counts as a defect, so there is no generic config setter for this key. Use:

```bash
aida review blocking-tiers show [--json]
aida review blocking-tiers set p1 data-loss security-authority-bypass unmet-claimed-ac
```

`set` needs a human at an interactive terminal, or the advisor seat under a
mandate that covers the `review-policy` scope, started with
`aida mandate start --scope review-policy`. A drive mandate does not include
that scope. It validates the list,
then writes it to the main checkout's `.aida/config.toml` together with
`blocking_tiers_set_by`, `blocking_tiers_set_at` and
`blocking_tiers_authority` (`operator` or `mandate <id>`). Reviews use the
new list only once that edit lands on the default branch.
`.aida/config.toml` is a gate-protected path, so it lands only through a human
merge.

Reviewers classify findings with the structured finding argument:

```bash
aida review record <spec-id> --pr 42 --verdict request-changes \
  --finding '{"text":"Improve the diagnostic","severity":"minor","blocking_tier":"p2"}'
```

A finding blocks when its `blocking_tier` or its `class` is on the list. A
`class` can also be given through `aida review record --finding-class`, in any
accepted spelling. Both channels are merged before the disposition is decided,
and the merged class is the one that blocks this finding under the active list,
its tier and `file` included, and is kept in the record. Neither channel can
turn a blocking class into a deferral.

The writer retains findings, sets dispositions, and either files linked Draft
tasks (`spec` with tiers) or adds source comments (`comment`). The source
spec resolves by identity, so a review recorded under its agreed ID, its native
ID or its UUID files to the same spec, and repeated recording through any of
those aliases deduplicates follow-ups under the store writer lock. A P2-only review
becomes approved after successful delivery; mixed reviews retain their refusal
while also filing deferred findings. Missing source specs or failed delivery
refuse success; retry the record command after recovery. Contained reviewer
handoffs are delivered by the host collector before approval. Existing review
authority, merge holds, review depth and CI gates still apply.

### `aida role renew-parent`

An operator can opt into mandate-backed relay parent replacement by setting
`[seat] mandate_relay_parent_renewal = true` in **global** `~/.aida/config.toml`.
The default is false; project configuration cannot enable it. At a terminal,
explicitly authorize the project and seats:

```sh
aida mandate start --scope relay-parent-renewal --relay-seat advisor --relay-seat reviewer --ttl 8h
# Or add the explicit capability to the current mandate:
aida mandate renew --scope relay-parent-renewal --relay-seat advisor --relay-seat reviewer
```

Targets supplied with `aida mandate start --relay-seat` or
`aida mandate renew --relay-seat` cover both parent and delegated seats; absent
targets default to advisor. The current project/store identity is recorded. Drive,
dispatch, relay-restart and supervised flags do not imply this capability.
The existing human/roster checks apply to mandate creation and renewal.

The relay or operator runs:

```sh
aida role renew-parent --run-dir /path/to/run --ttl 8h --refuse-within 2h --json
```

Only an expiring, unrevoked direct parent whose subject and live process binding
match the requester qualifies. An expired grant supplies lineage, never minting
authority. The active mandate must belong to that parent’s operator and explicitly
cover its project and seat. Delegation intersects the original grant, mandate
and current roster. Expiry is the earliest of the request, mandate end and grant
cap; less than the requested rotation period refuses. Old grants and existing
children stay unchanged. New descendants revalidate the linked mandate on use;
stopping or narrowing it invalidates the replacement. Renewing a mandate never
extends a previously issued grant.

Exit 0 writes an owned, singly linked regular file `relay.grant` with mode 0600:

```text
version=1
grant=<new UUID>
expires_at=<RFC3339 timestamp>
mandate=<mandate UUID>
supersedes=<old grant UUID>
```

JSON success prints these same five fields. Refusals exit 3 with a closed reason
code (for example `knob-off`, `authority-busy`, `mandate-out-of-scope` or
`insufficient-lifetime`) and create no handoff. Existing handoffs refuse replacement.
The relay must validate and read this file, replace `AIDA_SESSION_GRANT` in its
own launch environment, consume the handoff, and rerun its full expiry preflight
before launching. Changing a subprocess’s environment does not install a grant.
A successful predecessor cannot mint a second replacement. Relay integration is
shipped separately; this command alone does not change the relay hold loop.

Version-1 `RelayParentGrantRenewal` JSON receipts live beside grant storage in
`~/.aida/relay-parent-renewals/<request UUID>.json`. They contain `id`, `at`,
`outcome`, `reason`, `refusal_code`, `mandate`, `supersedes`, `grant`,
`authorization` (version, canonical project/store path, seats), `effective`
(the grant snapshot), `requested_expires_at`, `previous_expires_at`, and `clamps`.
Success receipts precede grant activation; audit failure refuses issuance.
Refusals are receipted too. `.aida/events.jsonl` mirrors the receipt as
`RelayParentGrantRenewal`; `aida mandate status` exposes success/refusal counts
and the last receipt in text and JSON. These local authority records use the
same same-uid trust boundary as existing mandates. A hardened external issuer
remains follow-up work.
