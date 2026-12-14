---
name: aida-fire
description: Fire mode — under an operator mandate, the advisor fans out parallel fixers and independent reviewers, gates each PR by risk tier, and ships on green, one at a time.
disable-model-invocation: true
allowed-tools:
  - Bash
  - Read
  - Grep
  - Agent
  - SendMessage
  - TaskStop
  - PushNotification
---

# AIDA Fire Skill

<!-- trace:STORY-1692 | ai:claude -->

## Purpose

Fire mode is the advisor-driven parallel burndown: the advisor surveys open
work, fans out **fixers** (one per spec, each in its own worktree) and
**reviewers** (separate agents that never review their own work), gates each
PR by risk, and ships green PRs itself. It runs on an **operator mandate**,
which is a time-boxed grant of merge authority. It never replaces review.

The authority model, risk tiers, review-round cap and hold-clear conditions are
in `.aida/discipline/fire-mode.md`. Read that first. This skill is the
procedure.

## When to use

- The operator says "fire mode", "burn it all down, you merge", or a seat
  handoff says a fire-mode mandate is still in force.
- Many independent PRs and specs are open, and review or merge latency (not
  implementation) is the bottleneck.

## Skip if

- No mandate is in force (see step 1). Use `/aida-burndown` for a hands-off
  drain of the blessed queue, or `/aida-orchestrate` for full-backlog
  proxy work with batched integration.
- One spec is in play. Use `/aida-pickup`.
- The work is an architecture change. It needs a sketch and advisor signoff
  first, not a fan-out.
- The session is headless. Background CI watchers (step 6) need an
  interactive harness. Use `/aida-burndown`, whose launcher waits on CI for you.

## Procedure

### 1. Entry: confirm the mandate, or refuse

Fire mode does not start on inference. Before any dispatch, find the mandate
in one of these places:

1. The operator said so **in this session**.
2. The seat handoff you resumed from records it, with an end time that has
   not passed.
3. A mandate note on the mailbox or on a spec comment that you can quote.

The mandate must name its **scope** (which seats, queue, tags or PRs), its
**authority** (the advisor merges on green, whoever authored the PR) and its
**end time**. If any of the three is missing, or the end time has passed,
**refuse to start**. Print:

```text
Fire mode needs an operator mandate: scope, merge authority, end time.
Ask the operator to state it in this session, e.g.
  "Fire mode until 18:00: open PRs + the approved queue; you merge on green."
```

Once confirmed, record it so the next seat can find it:

```bash
aida mailbox send --to advisor --subject "fire-mode mandate" \
  "Mandate (operator, <date time>): scope=<...>; authority=merge on green; ends=<time>. Quote: \"<operator words>\""
```

The mandate never waives the floor in `fire-mode.md`: security, sandbox,
authority and architecture review; a green Build; no weakened tests; no
`--no-verify`; merge-hold clears by the operator.

### 2. Survey, then de-duplicate

```bash
aida awaiting                 # everything gated on the advisor
aida pr list                  # open PRs, spec, CI and rebase state
aida queue list               # blessed work
aida list --status needs-attention
aida merge-hold list          # holds; each one routes to the operator
```

Before dispatching **anything**, check each candidate for existing work.
Fanning out a spec that already has a branch, PR or claim duplicates effort
and races at merge time:

```bash
gh pr list --state all --search "<SPEC-ID>" --json number,state,headRefName
git branch -r | grep -i "<spec-id>"
aida session leases           # spec-scoped claims and leases
aida status <SPEC-ID>
```

Drop anything already in flight. Sort the rest into **ship now** (approved
at head, green), **review needed**, **rework needed** and **fix needed**.

### 3. Fan out, in one message, within the cap

Send all spawns for a wave in **one** message so they run concurrently. Keep
the wave to **about 10 agents in total** (fixers plus reviewers). More than
that costs more coordination than it saves.

- **Fixers:** one per spec, or a tight pair that shares files. Never two
  fixers on files that overlap. Serialize those. Each fixer is a separate
  **process** in its own implementer seat, never an Agent-tool subagent (an
  in-session subagent inherits your advisor seat and the advisor code guard
  blocks its edits). Pre-create its worktree with the role on the lease,
  `aida worktree add <SPEC-ID> --role implementer`, then start
  `claude --bg` from inside that worktree with the fixer prompt below; the
  lane takes its identity from the lease. For a spec whose comments already
  say everything, a headless
  `aida queue work <SPEC-ID> --role implementer --no-human --vendor claude`
  needs no prompt and ends with one `implementer:` line and an exit code.
  <!-- trace:STORY-1662 | ai:claude -->
- **Reviewers:** a separate reviewer **process** per PR, never the fixer and
  never an Agent-tool subagent. Launch each from Bash as a
  `run_in_background` job (see "Reviewer launch" below). The reviewer picks
  the depth itself from the diff; the tiers in `fire-mode.md` tell you which
  PRs also need functional verification.

Each fixer claims its spec (`aida claim <SPEC-ID>`) so a later survey sees it.

#### Fixer prompt template

```text
You are a fixer in <repo path>. First read CLAUDE.md and
.aida/discipline/README.md. Export AIDA_AGENT_TYPE=<tool> AIDA_AGENT_NAME=fixer-<id>.
Rules:
- Work in the sibling worktree you were started in (the advisor created it
  with `aida worktree add <SPEC-ID> --role implementer`), never the main
  checkout.
- Claim the spec first (`aida claim <SPEC-ID>`). If another session already
  claimed it, or it has an unmerged branch or open PR other than this
  worktree's branch, STOP and report.
- Commit format: `[AI:<tool>] type(scope): summary (<SPEC-ID>)` + co-author
  trailer. Never use --no-verify.
- Template masters only; never edit generated mirrors.
**Sandboxed headless lane override** (`AIDA_HEADLESS=1` in a native or
AIDA-contained lane): do not run `make check-ci-fast` directly inside the seat.
Its containment fixtures need sockets, its ratchets invoke Cargo, and the
aggregate can exceed the 60-second tool-call limit. Route the gate by who
publishes:

- **Native, host-published seat:** leave edits uncommitted and report
  `check_ci_fast=deferred(host)` with the reason above. This is not a passing
  gate. The host launcher runs the gate after exit and before publication.
- **Contained, self-publishing lane:** before publication, run
  `aida lane job run -- make check-ci-fast` through the host-side runner.
  On exit 75, poll `aida lane job wait <id>` in bounded calls until it finishes.
  Require exit 0 for the final tree before pushing or opening the PR; rerun
  after further edits. If the runner is unavailable, refuses, times out, or
  fails, stop publication and report the blocker. Deferral is not permission
  to publish, and a later post-exit gate is not a pre-publication pass.

Run targeted Cargo tests through `aida lane job run -- cargo test --profile
agent -p <crate> --lib -- <filter>` and poll `aida lane job wait <id>` on exit
75. If the runner refuses or is unavailable, report `untested=true`. A fast-gate
job does not count as an executed targeted Cargo test. This override applies to
the FASTTRACK/LIGHT/STRICT instructions below as well as CLI golden tests
(route their Cargo invocation through the lane runner).
<!-- trace:TASK-3123 | ai:codex -->

- Testing tier for YOUR work (the full workspace suite runs only in CI; never
  run `cargo test --workspace` locally). <Pick one:>
  FASTTRACK (docs, one line; nothing compiled or embedded into a binary): `make check-ci-fast` only, no cargo.
  LIGHT (the default): ONE targeted `cargo test --profile agent -p <crate>
  <module filter>` run plus `make check-ci-fast`, then push; CI's full shards
  are the gate. `make test-touched` / `make check-ci-compile` only when the
  change touches shared test infra (`test_env`, `test_git`, ratchet
  baselines) or more than 10 files.
  STRICT or heft >= 7: LIGHT plus the area's integration test binaries
  (`cargo test --profile agent -p <crate> --test <name>`).
  Added or changed a CLI command or flag (any tier): regenerate the help
  golden with `AIDA_UPDATE_SNAPSHOTS=1 cargo test --profile agent -p aida-cli-lib help_surface_matches_golden_snapshot`
  and commit `aida-cli-lib/src/tests/golden/cli_help_snapshot.txt`.
  Always `make check-ci-fast` before pushing. Never order the full suite,
  `cargo test --workspace` or `AIDA_CARGO_NO_SLOT`.
- Open a PR. Do NOT merge.
- STOP clause: if the fix needs an architecture change, a new authority path,
  or a design choice the spec does not settle, do not implement it. Report the
  design fork and the options instead.
Task: <SPEC-ID>. Read `aida show <SPEC-ID> --comments` in full.
<Two to five lines of specific direction: files, root cause, acceptance.>
Report the PR number, head SHA, files changed and check results in under 150 words.
```

#### Reviewer launch

The approval `aida pr ship` accepts is the one a reviewer process records from
its own reviewer seat. A verdict you record, or one an Agent-tool reviewer
records inside your session, is refused at ship. Launch each reviewer from Bash:

```bash
aida queue work PR-<N> --role reviewer --no-human --vendor claude
```

It starts a headless reviewer with its own session, a PR-scoped lease, a
review worktree, a child reviewer grant and the AIDA-generated review prompt
(which already carries the strict authority checklist). It records its
verdict, and the launcher collects it onto the PR's gate ledger. Read it with
`aida review verdict PR-<N> --json` only when the job exits 0 with a
`verdict:` line; exit 30 or any other non-zero exit means no verified
verdict, whatever `.aida/review-verdicts/PR-<N>.json` says (that file can be
missing or a previous round's).

- Don't write the reviewer's prompt and don't pass it conclusions. If the PR
  needs operator-specific checks, leave them as a comment on the spec; the
  reviewer reads the spec itself.
- Your seat must have been entered with
  `aida role enter <seat> --delegate-seat reviewer`. Without it the launch
  fails closed; ask the operator to re-enter the seat.
- Reviewer processes count toward the wave cap; run at most 3 at once. Don't
  pass `--sandbox`.
- Always pass `--vendor claude`: under `AIDA_CONTAINED` the codex vendor
  refuses.
- If the launch refuses with "branch pr-<N> is held by worktree ..." (a previous
  reviewer died or ran without `--no-human`), run
  `aida session end --spec PR-<N> --remove --skip-ci --yes` and
  `git branch -D pr-<N>`, then relaunch. If it refuses with "base is N commits
  behind ... overlaps", have the author merge main into the branch first.
<!-- trace:STORY-1654 | ai:claude -->

#### Functional verification: security, sandbox and containment PRs

A security APPROVE reads the code. It does not prove the feature works. A
containment feature can pass review and still refuse every legitimate write.
For any sandbox, containment or permission-boundary PR, add a second agent
before shipping or clearing its hold:

```text
Functionally verify PR #<N> at head <SHA> in an isolated worktree. Build it
and run the REAL end-to-end path, not unit tests: launch the contained agent
(e.g. the real-agent opt-in test such as AIDA_TEST_REAL_CLAUDE=1), perform a
write that MUST succeed and one that MUST be refused, and paste both outputs.
Report WORKS / BROKEN with the evidence, under 200 words. Do not edit code.
```

### 4. Gate each PR

**Approved:** the reviewer process already recorded the approval at the head
it saw. Ship it:

```bash
gh pr ready N
aida pr ship N    # refuses a head behind main: land it with `aida pr train N`
```

Never run `aida review record` yourself. If the head moved after review
(rework push, merge from main), launch a new reviewer at the new head; the
approval binds to a SHA, and `--override-stale-approval` stays an operator
tool.

**RequestChanges:** resume the **same** fixer lane
(`aida mailbox send --to <lane> ...`) with a rework brief per `.aida/discipline/rework-brief-craft.md`: each blocking
finding, its file:line, the failure scenario, and what "fixed" looks like. If
the PR belongs to another seat, mail the owning seat instead.

**Review-round cap.** Use `[review] max_rounds` in `.aida/config.toml`
(default 2, set to 4 here). After the final round, rule. Either merge and file
the remaining findings as follow-ups, or park the PR with a reason on the spec.
Merging still needs an approval at head recorded by
a reviewer process (or by the operator at a terminal); the advisor cannot
record one, so a PR whose final round ends in RequestChanges is parked or
handed to the operator. Non-blocking findings are **always** filed as
follow-up specs (`aida add ... --status draft`), never as another round.

**Merge holds:** the advisor does not clear them. When the release condition
is met (approved at head, green Build, current with main, and functionally
verified where step 3 requires it), ask the operator:

```text
PR #N's hold is ready to release: approved at <SHA>, Build green, up to date.
Please run: ! aida merge-hold clear N
```

### 5. Land approved PRs through the merge train

Two PRs that are each green can still break main together: one adds a required
field, the other adds a literal without it. Neither run saw the other.
`aida pr ship` refuses a head behind main for this reason, and no flag
overrides it. Once two or more PRs
are approved, land them as one train instead of shipping them one by one:

```bash
aida pr train --all-ready --dry-run   # the gate verdict per PR, and the plan
aida pr train --all-ready             # or name them: aida pr train 12 13 14
```

The train applies ship's gates to every PR (approval at head or carried over a
clean merge from main, no merge hold, clear verdicts), refuses drafts with a
reason, and stacks one squash commit per PR on main. Each commit must carry
exactly its PR's approved diff (patch-id), so no re-approval is needed. The
stack is opened as a `train/*` PR and CI runs on exactly what main will
receive. Green: it is rebase-merged pinned to its head and each member PR is
closed with a pointer to its commit. Red: a test failure is not rerun, it is
bisected in halves, and each PR that breaks it is left open with a comment
saying why. Only CI cancelled before a test result is rerun, once.
The train never releases a merge hold. A held PR waits for the operator's
`aida merge-hold clear N`, then rides the next train.

A single approved PR still ships with `aida pr ship N`. Never ship two PRs back
to back on greens computed against an older main; train them.
<!-- trace:STORY-1690 | ai:claude -->

### 6. Wait without polling

For a single approved PR shipped with `aida pr ship N`, start **one background
watcher** that exits on a terminal state or a 540-second timeout, then act on
its notification. Do not loop `gh pr checks` in the foreground:

```bash
# run_in_background: true
timeout 540 gh pr checks N --watch --fail-fast >/dev/null 2>&1; gh pr view N --json number,mergeStateStatus,statusCheckRollup --jq '{n:.number,state:.mergeStateStatus}'
```

<!-- trace:BUG-2492 | ai:codex -->
A timeout (exit 124) is a bounded snapshot, not CI failure. Inspect hold labels
and the current checks; report a pending merge hold and stop for clearance.
If ordinary CI is still running, start another bounded watcher.

For a PR selected for a train that is still waiting for readiness, leave the
wait with the deputy instead. Submit a request to the command deputy:

```bash
aida pr train-request N --when-ready  # optional: --expires DUR
aida pr train --status
```

The request stays with the deputy across seat rotations and applies to the
head present at submission. Report pending merge holds for operator clearance.
<!-- trace:BUG-2952 | ai:codex -->

After every merge wave, also watch **main**:

```bash
# run_in_background: true
gh run watch "$(gh run list --branch main --workflow CI --limit 1 --json databaseId --jq '.[0].databaseId')" --exit-status
```

After each merge, expect conflicts or compile drift in the remaining PRs.
Update the branch, or resume the fixer.

**Main-red stop rule.** If main's Build goes red, **stop shipping**. Every open
PR's green is now meaningless. Diagnose the break (usually the fixer that hit
it already knows), fix it forward with one small FASTTRACK PR through the
normal gate (no `--no-verify`, even for one line), wait for main to go green,
then resume landing from step 5.

### 7. Respect spec-level gates

The mandate does not override a gate written on the spec. The two kinds of
gate are handled differently:

- **"Operator merges"** (or a supervised hold): this gate **always** goes to
  the operator. Ask. Ship only after the operator explicitly authorizes that
  merge in this session, then record the authorization on the spec before
  shipping. Your own comment never satisfies this gate.

  ```bash
  aida comment add <SPEC-ID> "Operator authorized merge of #N in-session (<time>): \"<operator words>\"."
  ```

- **"Needs advisor signoff"** (e.g. on a sketch): only this kind of gate
  may be recorded by the advisor. Record the signoff and its reasoning on the
  spec **before** shipping:

  ```bash
  aida comment add <SPEC-ID> "Advisor signoff (fire mode): <decision> because <reasoning>."
  ```

Architecture changes still need a sketch and signoff. A fixer that hits its
STOP clause hands you a design fork. Take it to the operator, do not rule
alone.

### 8. Capture

- Rulings and signoffs: spec comments (`aida comment add`).
- Follow-ups and non-blocking findings: draft specs (`aida add ... --status draft`).
- Process lessons, e.g. a new failure mode: a comment on the relevant
  discipline spec, or `aida findings add`.
- At the end: run `/aida-capture` over the session.

### 9. Exit and hand off

Stop when the mandate ends, the scope is drained, or main is red and you
cannot fix it forward. Release your claims (`aida unclaim <SPEC-ID>`), then
write the seat handoff (`/aida-handoff`) in this shape:

```text
FIRE MODE <in force until <time> | ended <time>> — scope: <...>
Shipped:      #N (<SPEC-ID>) <one line> ...
In flight:    #N — <state> — next: <exact action>
Held:         #N — <why> — releases when: <condition> (operator clears)
Next wave:    <SPEC-IDs, ordered, with overlap notes>
Owed to the operator: <decisions, hold clears, design forks>
Main:         <green | red since <sha>, fix-forward #N>
```

## Report

End each wave with one status line: shipped / in flight / held / parked
counts, main's state, and the next action. Use the seat status contract in
`.aida/discipline/advisor-role.md`. Once your turn ends, never claim you are
"still watching".

## See also

- `.aida/discipline/fire-mode.md`: the authority model this procedure runs under.
- `.aida/discipline/rework-brief-craft.md`: CHANGES briefs.
- `.aida/discipline/advisor-role.md`: the advisor seat.
- `/aida-burndown`, `/aida-orchestrate`, `/aida-fasttrack`: the neighbouring lanes.
- FAQ-57: the ship recipe.

ARGUMENTS: $ARGUMENTS
