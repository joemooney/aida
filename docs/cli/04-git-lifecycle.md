# Chapter 4 — Git & lifecycle

This is the chapter that untangles the question every git-fluent newcomer gets wrong: **"I merged it — isn't it done?"** In AIDA, *finishing*, *merging*, *completing*, and *releasing* are four different events with four different verbs. Get this chapter and the rest of the lifecycle stops feeling fussy and starts feeling precise.

It also covers AIDA's **two-leg git model** — the fact that every sync touches *two* branches (your code, and the orphan store that holds the specs) — which is why AIDA gives you `pull`/`push`/`fetch` instead of letting you use raw git.

> Manual contract reminder: rationale, not flag tables. `aida <cmd> --help` is the source of truth for exact flags.

---

## The vocabulary, once and precisely

A spec's life after you start building it:

| Event | Verb | State it lands in | Who triggers it |
|---|---|---|---|
| Work finished on a branch, PR open | `aida queue done` after review handoff | **Done** | the implementer |
| Reviewer read the diff, sent it back | `aida review` → request changes / `aida rework` | **Rework** (→ In Progress) | the reviewer |
| Reviewer passed it; PR merged to main | the merge + `aida pull` | **Completed** | the merge (auto-bump) |
| A version tag cut after merge | `aida release` | **Released** | the releaser |

The two that trip everyone:
- **Done ≠ Completed.** *Done* means "the work exists on a branch / in a PR." Nothing has merged. *Completed* means "merged to the default branch." You almost never set Completed by hand — **the merge earns it**: when a commit referencing the spec lands on main, `aida pull` notices and bumps Done → Completed automatically.
- **Completed ≠ Released.** Merged code isn't shipped to users until a version tag. `aida release` flips the merged-since-last-tag specs to Released.

Keep this table in your head and every command below is obvious.

---

### `aida commit`

**One line** — author a commit message that *can't* trip the commit-msg hook, then commit.

**Mental model.** AIDA's commit-msg hook insists on the conventional shape `[AI:tool]? type(scope): description (REQ-ID)`. A reflexive `git commit -am "fix stuff"` gets rejected. `aida commit` is the *builder*: you give it the parts (`--type`, optional `--scope`, `--message`, optional `--spec`) and it assembles a compliant message, **validates it against the same rules the hook enforces**, and runs `git commit`. It's the CLI-native, plain-terminal (and Codex) counterpart to the `/aida-commit` skill, which does the same job from inside a Claude session.

**Reach for it when** — you're committing from a plain terminal and don't want to hand-format the message (or remember whether feat/fix needs a REQ-ID, or whether the `[AI:tool]` prefix is required). Especially after the hook just rejected a casual `git commit`.

**Don't reach for it when** — you're already in a Claude session (use `/aida-commit`, which also links specs), or you genuinely want a non-conventional message (then it's `git commit --no-verify`, deliberately).

**What it infers.** If you omit `--spec`, it scans the staged diff for `// trace:SPEC-ID` comments — exactly one distinct spec → it becomes the `(REQ-ID)`; multiple or none → no trailer (fine for chore/docs). The `[AI:tool]` prefix is added only when an AI-authored trace (`trace:ID | ai:...`) is staged, matching the hook's own rule; `--ai <tool>` forces it on, `--no-ai` forces it off. `feat`/`fix` require a REQ-ID, so it errors early with guidance if none can be resolved.

On GitHub, `ship` polls per-check rows with a 20-minute bound, rather than
waiting for every job through `gh pr checks --watch`. Pending and failed checks
matching `[ci].informational_workflows` or `informational_checks` are ignored
unless branch protection requires them. Other pending checks are awaited and
other failures block shipping, even when branch protection lists no required
checks. GitLab and other providers retain their existing pipeline watch.
<!-- trace:TASK-1331 | ai:codex -->

**Gotchas.** `--dry-run` prints the assembled message without committing — use it to preview. Without `-a/--all`, something must be staged. The message is self-checked before the commit fires, so what you see is what the hook will accept.

**Chains with** — `git add` (stage) → `aida commit` → `aida pull` (after merge, auto-bump to Completed).

---

### `aida done`

*(Covered in [Chapter 1](01-getting-started.md#aida-done).)* The newcomer shortcut — "I finished it." Once you're on a real pipeline, **stop using it** and use `aida queue done` (lands **Done**, the precise "finished on a branch" state) so the merge can earn **Completed**. `aida done`'s simplicity is also its limitation: it doesn't know where in the lifecycle you are.

<!-- trace:TASK-1328 | ai:codex -->
`aida queue done` recognizes both the resolved requirement's display ID and its
stored origin ID when checking branch ownership and commit evidence. A session
can finish on its original branch after the store assigns a new display ID.
Every recognized requirement ID in a scoped branch must belong to that same
requirement (including existing dashed child variants); an unrelated branch
cannot gain ownership through an alias in a commit trailer. No branch rename
or forced completion is needed for an ID remapping.

<!-- trace:TASK-2887 | ai:codex -->
`aida queue done` refuses before changing the spec or queue when the current
branch cannot be read, including a seat-clone safety refusal or detached HEAD.
The diagnostic preserves the Git error. Restore branch lookup access or check
out the spec's branch and retry. `aida queue done <ID> --force` overrides the
ownership and PR checks for work known to have shipped another way;
`aida queue done <ID> --skip-pr-check` bypasses only the PR check and still
requires readable branch ownership evidence. `aida queue done <ID> --yes` only
skips confirmation.

---

### `aida ship`

**One line** — finish implemented work through the CLI-owned commit, rebase,
push, and PR ceremony; choose the stopping point deliberately.

For an independent review handoff, `/aida-pr` is a compatibility redirect to
`aida ship <SPEC> --no-merge`. Preview with the same command plus `--dry-run`.
After successful PR creation or reuse, explicitly run
`aida pr auto-queue-review`: the ship stop mode does not queue review itself.
To drive the independent review pipeline from there, run `aida pr review <N>`
(the same pipeline as `aida queue work PR-N --auto-complete`).
Read the outcome before reporting a handoff; policy skips can exit zero.
Creation derives title/body from the latest commit, so inspect and enrich the
PR with linked specs and actual validation evidence.

Full `aida ship` continues into CI, merge, sync, and cleanup through the
lower-level `aida pr ship` tail. It requires an authorized finish-and-merge
path with independent review satisfied; neither command supplies a fresh
reviewer. Managed/headless implementers follow their orchestrator's stop and
handoff contract. Preserve supervised judgment and draft-only policy:
`--no-merge` creates a non-draft PR, so actual drafts use the established
draft creation path. Opening a PR never earns Completed before merge.
<!-- trace:TASK-1613 | ai:codex -->

A seat working in its own clone commits there; the host then publishes from
the main checkout with `aida ship --from-seat <clone>`. The seat's branch is
bundled inside the seat sandbox, verified, and fetched into a quarantine ref,
never run as host git in the clone. The command prints the diff stat and the
clone's git config and hooks, checks commit trailers, pushes, and opens the
PR. It never merges the PR; `--dry-run` imports and pushes nothing.

After checking the original bundle's diff and trailers, publication pins the
remote branch head. If that head is already an ancestor of the seat's committed
branch (or no remote branch exists), publication leaves the seat untouched;
a live lane or untracked scratch file does not prevent publishing those commits.
Otherwise the host first requires an idle, clean seat and merges the pinned
remote head inside the sandbox, with hooks off and a neutral host commit subject.
Conflicts abort without pushing. The reconciled bundle is checked again before
the ordinary non-force push. A later refusal or push failure retains the
reconciled commit in the seat for inspection and retry; it does not imply that
anything was published. A remote update after the pin can still refuse the push.
<!-- trace:TASK-2879 | ai:codex -->
<!-- trace:BUG-B6B1278890774EF993D2EBC327862470-038 | ai:claude -->

Seat publication derives the PR summary from the owning spec. A conventional
`type(scope): summary` spec title is retained; otherwise the requirement type
supplies `fix` for bugs, `docs` for docs/FAQs, `chore` for tasks, spikes,
decisions and meta items, and `feat` for other types. A categorized feature
supplies the scope. The commit's AI attribution and completing/reference trailers
are preserved. Rework publication repairs the old generic “address CI failures
and review findings” PR title while retaining its existing trailers; descriptive
author titles remain unchanged. If the spec cannot be read, a descriptive commit
subject remains usable, but the generic rework subject refuses publication.
<!-- trace:TASK-2891 | ai:codex -->

A native Codex seat cannot commit: Codex keeps the clone's `.git` read-only
inside its sandbox. In that seat, `aida ship -m '[AI:codex] feat(scope): work (<spec-id>)'`
records a publication declaration without committing or publishing. Supply the
complete subject and exactly one live non-epic lease spec. The declaration
records whether the publication completes the spec: it does unless you pass
`--partial-slice` or the spec still has child slices that are not finished.
Omit this option when repairing a PR that completes the spec, since it applies
to the spec and not the round. The commit and PR trailer is derived from that
answer, `(ID)` when it completes and `(Refs ID)` otherwise; a hand-written
`(Refs ID)` is still read as a partial slice. `--dry-run` validates without
recording.

Only child specs count as a slice plan: a spec's outgoing parent links to its
children (what `aida decompose` and `aida add --parent` record). A plan written
in a comment or a plan document is not consulted, so sliced work must be split
into child specs. The host checks the children itself when it publishes and
again when it writes Done. If it cannot read the store or the branch, or the
children change while it writes, the push counts as partial and the spec is
not marked Done.

A push that completes its spec marks the spec Done, on the first round and on
every rework round; a partial push leaves the status alone, and a punted or held
lane never publishes. When a commit referencing a Done spec lands on the default
branch, the spec becomes Completed whatever its trailer. A `(Refs ID)` landing
on a spec that is not Done leaves it open and adds a note to the spec for
triage. Landing-time status changes are pushed to the shared store at once;
if that push is rejected or the remote is unreachable, the change stays local,
the scan reports it, and the push is retried on the next scan until it succeeds.
<!-- trace:BUG-2696 | ai:claude --> A missing message retains the native publication refusal. The seat
leaves its edits uncommitted. When an implementer lane's Codex process exits,
the launcher commits that pending work in the seat clone. An operator can also
commit and publish it with
`aida ship <SPEC> --from-seat <clone> --commit-pending '<subject> (<SPEC>)'`.
Both commands accept `--commit-body-file <file>` for an optional UTF-8 body,
including required trailers such as `Help-Golden: unchanged`. The body follows
the subject and a blank line. The file becomes the text of the new pull request. For native declarations, the host
rewrites completion-bearing body trailers to `(Refs ID)` groups; only the
validated subject grants completion credit. Other body text is preserved.
<!-- trace:TASK-3736 | ai:codex -->

Store body files outside the checkout (for example under `/tmp`) so host staging does not commit them. For
direct `--commit-pending` messages, avoid body lines ending in `(ID)` groups:
those lines can supply completion credit in squash commits. Failed exits retain
Refs and preserve the sanitized declaration body.
<!-- trace:BUG-2493 | ai:codex -->

When the text of a commit becomes the description of a new request or a comment
on one, a line that begins with `/` gets a backslash before it. GitLab would run
it as a command of your account. So `/assign` in a commit text does nothing on
GitLab, also with `aida ship`; run such a command at the request itself.
<!-- trace:BUG-3151 | ai:claude -->

Either way the commit runs inside AIDA's own sandbox on the seat's leased
branch, with the seat's hooks and config off and the host's git identity.
Before anything is committed, the message's spec trailer and an explicit
`<SPEC>` are checked (under `--dry-run` too). It is also refused for a clone
this checkout did not record, an ended lease, a lease another live process
still holds, or a symlinked or replaced clone path. If the commit fails after
staging, the index is put back as it was.
<!-- trace:TASK-2712 | ai:claude -->

For a retained conflict repair, the host regenerates and stages the resolved
tree, then runs the project's trusted `[validation].repair_check` command
(read from the default branch's `.aida/config.toml`) through the lane job
runner, inside a sandbox with a read-only snapshot of that exact tree as its
working directory and no network. AIDA's own policy is
`cargo check --profile agent --workspace --tests --locked`. A project with no
`repair_check` refuses conflict repair publication instead of guessing a build.
A compile failure reports the command's diagnostics and keeps the pending merge
and staged resolution for retry. The shared repair journal records the
validation against the tree ID.

Only this host route publishes a conflict repair. A lane that would commit and
push its own merge (any launch other than a contained Codex lane) is refused
before it starts. Host publication from a seat also refuses a merge of the
journaled head and base whose exact tree has no successful validation.

Each refusal sends the advisor at most one notice for each PR and original
head. The notice goes out on a mailbox thread named for that PR and head. If
the acceptance receipt is lost (the host exits or the sender times out after
the mailbox accepted it), a retry finds the thread and does not send again. A
new PR head gets its own notice.
<!-- trace:TASK-3804 | ai:codex -->

The declaration lives at the seat's `.aida/native-publication.json`, bound to
its host-recorded lease/spec and a fresh launch token. Standalone, drain/resume,
foreground and background launches clear prior declarations. Supervised rotation
retains the same token and declaration after generation one. Lease release removes
the host binding. The host validates scope and declaration before any commit or
forge probe; stale, mismatched or invalid declarations refuse. Clean exits retain
the declared subject, but completing trailers downgrade to Refs when the existing
PR title is Refs or the forge lookup cannot establish completion eligibility.
On a clean native exit with work and no declaration, the host commits the work
in the seat, stops publication and punts the In Progress spec to Needs Attention.
A declaration from the first round also covers its repair. Failed exits always
use Refs. Existing punt and hold signals veto publication before validation and report that
pending work remains uncommitted. Post-exit trailers use the store's canonical
display ID, never a friendly node alias.
<!-- trace:TASK-2902 | ai:codex -->

A successful native implementer exit with no pending files or unpublished commits
records a host-side, lease-scoped no-change receipt when launched by a drain.
Standalone launches and explicit queue resumes do not retain receipts. Fresh and resumed drains
classify it after checking punt/hold signals. An existing open PR continues through
ordinary gates; otherwise the drain reports `no-change`, exits 0 and pauses with
no shipped credit or NeedsAttention shelving. No bundle is created for no-change.
Failed exits cannot produce a no-change receipt. Pipelined child sidecars preserve
this outcome for batch reporting. Drain state records a finished `no-change` member
without a PR or head binding; status excludes it from merged counts and last-ship
reporting. Confirmed no-change attempts to end the implementer
session immediately. Cleanup failures warn and retain the lease for manual recovery,
without shelving the spec; punt, hold and inconclusive outcomes also retain it.
Fresh no-change lookups keep that context through retries before running preflight,
so an older merged PR cannot grant shipped credit.
Resume publication failures are ordinary phase failures, not spawn failures.
A failed or unreachable PR lookup cannot confirm no-change.
<!-- trace:TASK-3608 | ai:codex -->

---

### `aida pr`

**One line** — the pull-request side-effects that fire around opening a PR.

**Mental model.** `aida pr` is a small family of *PR lifecycle actions*, not a single command. The headline subcommands: `ship` (the fast path — create-if-needed → watch CI → squash-merge → pull → cleanup, in one call) and `auto-queue-review` (files the reviewer story the moment the PR opens, while context is fresh). Think of it as "the things that should happen at PR boundaries, automated."

**Reach for it when**
- `aida pr ship` — you have **already-approved** work (an independent approval is recorded on the PR head) that needs *no* orchestrator review phase: docs PRs, master-signed architecture work, recovery merges. It's the direct-publish counterpart to the full reviewed pipeline.
- `aida pr review <N|PR-N|MR-N>` — a PR/MR is open and still needs **independent review**. It runs exactly `aida queue work PR-N --auto-complete` (or `MR-N`): a separate reviewer session, rework routed back to the implementer, and merge only where merge is already authorized. A bare number takes the configured forge's prefix (PR on GitHub, MR on GitLab). It grants no extra authority — leases, merge holds and supervised/draft restrictions apply as for `queue work`, and the `queue work` spelling still works. The three finish verbs in order: `aida ship --no-merge` opens the PR, `aida pr review` gets it reviewed, `aida pr ship` lands work that is already approved.
  <!-- trace:TASK-1715 | ai:claude -->
- `aida pr hold` — you want to push the branch but *deliberately not open the PR yet*, pending a manual gate (a smoke test, an out-of-band sign-off).
  Branch lookup and push use the invoking directory, including sibling worktrees
  and their subdirectories. A Git safety refusal or repository lookup error is
  reported with its original diagnostic; it does not prove the branch is missing.
  In particular, native seats can encounter the private-clone Git refusal. A
  refused lookup performs no push and records no hold marker. A direct push alone
  does not record a hold either.
  <!-- trace:TASK-2852 | ai:codex -->
- `aida pr rebase` — collapse the standard 6-command "rebase a PR before review" recipe into one.

  <!-- trace:BUG-2618 | ai:codex -->
  Projects can enable `[pr-head] protect = true` in their project configuration
  (enabled in AIDA's own repository). Rebase writes, forge branch updates, and
  AIDA publication refuse a recorded approval at the current head or an unfinished
  train reservation. The refusal names the approved head or reserving train.
  `aida pr rebase N --check` remains read-only and available. Unreadable approval
  or train evidence refuses a write. A human must revoke approval or retire the
  train before retrying; this policy supplies no automated override.

- `aida pr gc` — opt-in sweep of local `pr-N`/`mr-N` review-snapshot branches (created when you or a headless review fetches a change's head ref) whose change has reached a terminal state. Never removes a branch tied to a still-open change, checked out anywhere, or diverged from the fetched head; `--dry-run` previews.
- `aida pr train-request N [--spec ID] [--wait] [--name=NAME]` — ask the operator's command deputy (`aida deputy`) to run `aida pr train N`, the same job `aida deputy submit -- aida pr train N` queues. The train request allows four hours of runtime from job start, compared with the 30-minute default of `aida deputy submit`. It refuses a malformed N, a PR that is not open (or an open-PR read that fails), and a second request while one for the same PR is still queued or running. The refusal shows `aida deputy status <id>` and offers `aida deputy cancel <id>` only while the request is queued. Add `--name=NAME` to either command for a non-default deputy. The deputy carries out cancellation when it runs. An earlier request with no result past its timeout plus ten minutes is treated as dead and named in a warning. It never retries.
<!-- trace:STORY-3512 | ai:claude -->
- `aida pr train-request N --when-ready [--expires DUR]` — the same request, left waiting with the deputy until PR N could ride a train at the head it has now. The request reads that head once and queues `aida pr train N --expect-head <SHA>`; the deputy checks the waiting requests together at most every five minutes, with the read-only evaluation `aida pr train --check` uses, and runs the train only when the PR is eligible at that exact head. The request fails, with its result mailed, if the head moves, the PR closes, or it expires: 6 hours by default, 24 hours at most (a longer `--expires` is refused before anything is queued). A waiting request blocks another request for the same PR. Not with `--wait`. Readiness only decides when to try: the train re-runs every gate.
<!-- trace:BUG-2952 | ai:claude -->
- `aida pr state [--format human|json]` (or `--json`) — read-only PR decisions with state, next action, concrete owner, reason, evidence key and current-head review attempt count. Uses batched GitHub reads and rechecks heads and bases; unsupported forges refuse visibly. Pending or transient evidence remains `EvidencePending`; missing or ambiguous owners become `NeedsRuling` with an explicit refusal if the advisor seat cannot be resolved. WAITING and attempts without verdicts supply no verdict; retry backoff remains pending and exhausted retries require a ruling. Older-head verdicts are diagnostic only. The command performs no dispatch, queue mutation, clearance, train nomination or merge. These decisions grant no action authority; existing action-specific gates still apply.
<!-- trace:STORY-2688 | ai:codex -->

  The `NEXT ACTOR` column (JSON `next_actor`) names the first observed train gate and its reason. Missing or stale approval points to the reviewer, full-tier CI points to CI, and a train rider or eligible member points to the train. A confirmed human-only refusal points to the operator. A caller who lacks the advisor grant sees the advisor as the next actor when the mandate requires that grant. Unreadable or unchecked evidence is shown as `unverified`. The train probe may refresh remote-tracking refs and uses a bounded batch budget before starting each new PR.
<!-- trace:STORY-2893 | ai:codex -->


- `aida pr list` — one row per open PR/MR: the spec IDs it maps to (from its title, else branch, else body, else a lease on its branch), comma-joined when there are several (`spec_id` in `--json`, `null` with `mapping_source: none` when it maps to nothing; `--mapped-only` hides those), plus review status, CI, and whether a rebase is needed. The CI column reads "Failing" when any red check is *not* matched by the `[ci]` `informational_workflows` / `informational_checks` allow-list in `.aida/config.toml` (default: workflows named `Cross-platform*`). Branch-protection required checks are not consulted, so a red check that does not actually gate the merge still reads "Failing" unless you allow-list it; when every red check is allow-listed the column shows "Passing (N informational red)".

Both views show the reserving train's PR number when available and its owner (or `unknown`).
The display uses local evidence without asking the forge whether the train PR is closed.
JSON `protection.protected` is `true` for current-head approval or a train pin,
`null` for unknown protection, and `false` when a clean read finds neither.
<!-- trace:STORY-2901 | ai:codex -->

**Don't reach for it when** — the work has not been **reviewed** yet. `aida pr ship` does not run a reviewer phase; it merges only when an approval of the PR head has already been recorded by a session that did not author the work, and refuses otherwise. For work that still needs review, use `aida pr review N` (the same full reviewer pipeline as `aida queue work PR-N --auto-complete`) instead.

**Gotchas.** `auto-queue-review` and `ship` detect the PR via `gh pr list --head <branch>`, so `gh` must be on PATH and authenticated. `ship` squash-merges — if you need merge commits preserved, it's the wrong verb.

`auto-queue-review` refuses `train/` branches with a nonzero exit before forge
or store access. Train members receive their own reviews; the landing PR must
not get a reviewer story. The session-end backup also refuses to file one.
The refusal omits the manual retry hint because retrying a train branch cannot
create a reviewer story.
<!-- trace:BUG-2472 | ai:codex -->
<!-- trace:TASK-2963 | ai:codex -->

**Post-merge cleanup.** The main merge lease covers check → merge → pull and
is released before session cleanup, including when pull is skipped or fails.
Session end, reap and merged-worktree pruning run sequentially in one cleanup
worker, serialized by a separate cleanup lock that never blocks merges.

- **At a terminal**, the worker runs in the foreground with your terminal, so
  the attended merged-worktree prune works as it always has.
- **Unattended** (no terminal: agents, CI, scripts), the worker is detached.
  Ship waits up to 20 seconds, then reports the worker PID and its
  `.aida/cleanup-logs/<uuid>.log` progress path and returns while cleanup
  continues. Ship keeps the 20 newest logs. Destructive doctor heals that need
  a human at a terminal are skipped; inspect retained trees with
  `aida doctor --category merged-agent-worktrees`.

The worker records the final lease-end outcome in the ship activity log, even
when it finishes after ship has returned. `--no-cleanup` skips the worker.
Step 6 (reap plus merged-worktree pruning) runs under one supervised 60-second
wall-clock budget, including clone probe setup and scans. On expiry the sweep
and its observed descendants receive SIGKILL. Termination confirmation waits at
most 200ms before handing off to a reaper; the sweep retains its inherited
cleanup lock until it exits, including while kernel I/O delays termination.
Direct sweep entry requires the supervisor’s verified lock handoff. Cleanup
reports an interruption with `aida doctor` recovery advice. Earlier cleanup actions may already have
applied; inspect before retrying. Lease end (step 5) is outside this budget.
<!-- trace:BUG-2535 | ai:codex -->

During ship cleanup each clone probe has a shared 10-second budget; timeouts and
unreadable evidence retain the clone with a diagnostic. Shipped heads are
checked in one Git batch, with exclusions streamed to revision walks. Existing
salvage, mail retention, live-process and protected-lease gates still apply. A
completed ship does not promise every retained tree was removed.
<!-- trace:BUG-2384 | ai:codex | ai:claude -->

**Non-completing slices.** The squash subject's trailing `(SPEC-ID)` group is
what completes a spec at merge time. Ship derives it from an explicit title
trailer first, then from the branch name — so a slice PR with no id in its
title but a `<spec-id>-…` branch would complete `<spec-id>` after one of many
PRs. Three things stop that: `aida pr ship --no-complete`, a PR-body line
reading `aida: no-complete` or `Non-completing slice` (either one withholds
the trailer from every source, so the merge completes no spec), and, with no
declaration at all, the branch-name fallback is skipped when the spec carries
`closure:pending` or still has open slice children (a Done child counts as
finished). An explicit title trailer is always honoured. Before merging, ship
prints the trailer it derived and its source — `from the PR title`, `from the
branch name`, or `none` with the reason it was withheld — and names the ids
the merge will complete; `--dry-run` prints the same line.
<!-- trace:BUG-1919 | ai:claude -->

A non-completing squash ship writes the `aida: no-complete` line into the
squash commit's body, so the pull on every clone reads the declaration from
main. This works on GitHub (`gh pr merge --body`), GitLab (inside the squash
commit message, after the MR title) and pure-git (the squash commit's body).
The cost is on GitHub: an explicit body replaces GitHub's default one, so
GitHub does not add `Co-authored-by:` trailers for the other commit authors
on that merge. Trailers already written in commit messages are kept. An
ordinary squash ship leaves the body to the forge.
<!-- trace:TASK-1951 trace:TASK-2115 trace:TASK-2116 | ai:claude -->

A title ending in `(Refs SPEC-ID[, …])` is a reference, not a trailer: ship
appends no completion trailer to it, not even from the branch name, and the
merge completes nothing. Merge-time completion reads intent from the line
carrying the trailer: an id the subject names in a `(Refs …)` group is not
completed even when a bare `(SPEC-ID)` group follows it, while a squash-body
bullet such as `* slice (Refs SPEC-ID)` never suppresses the subject's trailer.
<!-- trace:BUG-2203 | ai:claude -->

**Drive-owned PRs.** A live drive's PR remains protected by its independent
reviewer. A direct human terminal invocation reports the owning wave/PID
and phase, plus recent headless activity when that member's session is known.
Activity from another member is never attributed to this PR. Missing activity
is reported as unavailable; a live PID alone does not establish progress.
The explanation describes the outcome: the drive merges if authorized or
escalates the merge decision to the operator. It does not prompt.

Use `aida pr ship <N> --wait 120` to poll ownership every two seconds for up to
120 seconds; bare `--wait` uses 300 seconds. Release continues through the
ordinary CI, approval, and merge-hold gates after refreshing PR metadata. If
the drive merged while waiting, ship runs post-merge sync/cleanup without
watching CI, merging again, or claiming merge credit. Shared run identity is
reported unavailable because phase entry can leave a sibling run UUID in the
snapshot. Timeout and ownership refusals
exit non-zero. Drive seats (including headless callers) refuse immediately,
even with `--wait`, so they cannot wait on their own pipeline. The explicit
`AIDA_PR_SHIP_ALLOW_IN_DRIVE=1` override remains available and never bypasses
merge holds. Operator explanations use the same direct-TTY/non-managed-agent
predicate as direct role grants.
<!-- trace:TASK-1602 | ai:codex -->

**Preflight and CI deadline.** Ship checks mergeability, approval at the current
head, verdict reconciliation, review-in-progress, merge-holds (including a
label without a local marker), and stale CI definitions before watching CI.
It checks again before merging because the head and gates can change during
the wait. The stale-check and stale-approval overrides apply in both phases;
they do not bypass verdict reconciliation or holds.

For one PR at one head, verdict reconciliation uses append order. Spec-ID
lookups also preserve each ledger's append order if the host clock rolls back.
Retained `rounds` are oldest first; the top-level recording is later than every
retained round. Ledger-backed aliases retain the shared ledger's append sequence. An
identical recording connects histories across artifacts; unrelated opposing
artifacts remain unresolved. `recorded_at` never establishes supersession, so
clock skew cannot make an older approval erase a later refusal, even after the
skewed timestamp elapses. A subsequent appended approval resolves the refusal.
Phase-3, drive and approval views use this same rule and preserve the selected
request-changes or rejected outcome. Malformed retained evidence or
contradictory append histories refuse. Review authority and other merge-hold
clearance requirements continue to apply.
<!-- trace:BUG-2474 trace:TASK-2964 | ai:codex -->

`aida pr ship [N] --wait [SECS]` bounds drive ownership, registration, and
CI settlement with one deadline. Bare `--wait` uses 300 seconds. Omit `--wait` for an unbounded wait. Pending state is printed
on each poll; expiry leaves the PR open. Informational checks remain excluded
unless required by branch protection.

| Exit | Outcome |
| --- | --- |
| 0 | Merged or already merged (dry-run only previews) |
| 1 | Other command/forge error |
| 20 | CI red |
| 21 | Ownership or CI wait timed out |
| 22 | Needs rebase / forge reports not mergeable |
| 23 | Needs review, approval at head, or verdict repair |
| 24 | Stale CI definition |
| 25 | Merge-hold present |

Draft-only, supervised, and drive-owned review handoffs return 23, leaving
the PR open. Scripts can branch on these codes instead of parsing messages.
<!-- trace:TASK-1606 | ai:codex -->

**Completion credit.** Ship uses an explicit trailing `(REQ-ID …)` title group,
then branch-name recovery; each ID must resolve unambiguously in the store.
Mid-title references and PR-body prose do not become completing trailers.
An older branch-head trailer is ignored when the PR has a title. For partial
work, use a descriptive title and neutral branch without completion IDs; ship
preserves the title without adding a trailer. Existing constituent commit
trailers in squash bodies remain landing evidence for the auto-bump scanner.
<!-- trace:TASK-1600 | ai:codex -->

<!-- trace:STORY-2735 | ai:codex -->
For tiered GitHub CI, direct ship requires FULL CI for the current Build run.
FAST PRs should use `aida pr train`, or add the `ci:full` label and wait for a
FULL run before shipping. The repository Actions variable `AIDA_PR_CI_TIER=full`
opts ordinary PRs into FULL by default; unset or `fast` selects FAST. Train,
main, merge-group, scheduled and manually dispatched runs always use FULL.
See [CI tiers and lane policy](../internal/testing/ci-test-shards.md).

**Rebase merge mode (`--rebase` / `--merge-method rebase`).** `aida pr ship [N]
--rebase` runs the identical preflight, CI, independent review/approval,
stale-head, and merge-hold gates as squash, pins the merge with
`--match-head-commit <HEAD_SHA>`, and invokes `gh pr merge --rebase`. When
`scripts/split-lib/verify_stack.py` is present and the PR range contains
`refactor(cli-lib): extract|extend <m>.rs` slice commits, ship runs
`scripts/split-lib/verify_stack.py <base> <head>` before merging. Because rebase
merges land slice stacks incrementally without a squash subject, `--rebase`
leaves the owning spec's status unchanged by default unless `--final-slice`
(`--complete-spec`) is passed to complete the spec on the final slice.
<!-- trace:STORY-1663 | ai:antigravity -->

When confirming a forge-reported merge without an ancestry or PR-subject
receipt, AIDA can recover an absent pinned head through a private, 30-second
fetch from origin. Patch equivalence of every original PR commit on the
independently fetched base confirms a rebase landing, including when the PR
was behind base or unrelated commits landed afterwards. Missing patches,
changed conflict resolutions, merge commits in the original PR range, unrelated
histories and unavailable evidence retain unconfirmed state. The fetch leaves
`FETCH_HEAD`, tracking refs and the checkout unchanged and removes its temporary
ref. Native private-seat Git restrictions still apply.
<!-- trace:BUG-2463 | ai:codex -->

**Merge train (`aida pr train <N...>` / `--all-ready`).** Lands several
approved PRs together so that two PRs that are each green cannot break main
together. Every member passes ship's gates (approval at head or carried over a
clean merge from main, no merge hold, clear verdicts, open, on the default
branch). Drafts are refused with a reason, since CI never runs Build on them.
The train is main plus one squash commit per member, with the subject ship
would write. Each commit's patch-id must equal the member's approved diff, and
a member that conflicts or whose diff changes when stacked is dropped with its
reason. The train opens as a `train/*` PR, and CI and merge-hold-gate (train
mode: every listed member's labels) run on it. When it is green and main has
not moved, it is rebase-merged with `--match-head-commit <tip>` under the
merge lease. Each member PR is then closed with a pointer to its commit, and
`aida pull` completes specs from the trailers. A failed test or gate sends the
train to bisection (two sub-trains at a time). When the failures consist only of
cancellations or confirmed setup failures before tests ran, the train reports
the infrastructure failure and retries the same composition once. A one-member
red train leaves that PR open with a comment. `--dry-run` prints the gate
verdicts and the plan. `--dry-run --local-ci <CMD>` simulates the whole run
with a local CI command. `--max N` caps the batch (default 10). Naming more PRs than
`--max` is refused. The command exits non-zero when a named PR was not
landed. The train is GitHub-only for now: GitLab's merge-hold gate has no
train mode, so `aida pr train` refuses a GitLab project; ship its merge
requests one at a time with `aida pr ship N`.

With `[landing] promotion_holds = true` in the default branch’s `.aida/config.toml`
(default `false`), advisor and integrator seats can run `aida pr train hold N`
and `aida pr train release N`. The store records the hold by PR number.
Auto-train skips held PRs, and its log and `--check` show who held them and when.

**Would a PR ride a train right now? (`aida pr train --check <N...>` /
`--check --all-open`).** Prints one line per PR: `yes` with the head the train
would carry, or `no` with the first gate that stops it, the train's own reason
and what clears it. The gates are the ones `aida pr train` runs, in the same
order: PR state, already riding a train, a live drive, merge hold, hold
labels, a review in progress, the head fetch, approval at the head, full-ci,
verdicts, the commit message, and spec policy. Named PRs are judged as
`aida pr train N` would judge them, and `--all-open` as `--all-ready` would.
Nothing is changed: no CI request, label, hold, journal, gate-ledger entry
or event is written, and an expired review claim is left in place (the check does fetch,
so remote-tracking refs are refreshed). For a PR that depends on an active mandate,
the check evaluates the same coverage rules in memory and reports the reason
for any refusal. `--json`
prints `{base, eligible, prs: [{pr, eligible, head, gate, reason, remedy,
evidence}]}`. For one eligible PR named by number, text and the optional JSON
`train_ci` object show the configured mode and both skip decisions before
train regeneration, for information only. A failed display read gives two
`unknown` answers and preserves eligibility and exit status. The exit status
is 0 only when every PR is eligible. Failed eligibility reads make a PR
ineligible and generally report `"evidence": "unavailable"`. When the
human-gate config cannot be read during mandate admission or before checking
the stack, the affected PRs report `"evidence": "unknown"` and `"eligible": false`.
Clients should treat those PRs as ineligible and retry the check later, once the
config is readable. `--all-open` uses an
explicit 1,000-PR listing limit and refuses results at that limit, failed
listings, or malformed rows with a nonzero exit instead of reporting eligibility.
A confirmed empty list remains successful. `--timeout SECS` (default 45) sets
one deadline for discovery and member checks. The deadline stops outstanding
Git and forge subprocess groups. Known PRs without a finished check appear as
`not-checked`. When the open PR list cannot be discovered before the deadline,
the command exits nonzero with a discovery error. JSON uses `null` for an
undiscovered base branch.

The PRs that pass those gates are then stacked the way the train builds:
on the default branch's current tip, in the train's order, each one's
approved diff merged onto the ones before it. A PR the train would eject
there (a conflict with an earlier PR, or a diff that changes when stacked)
reports `no` with gate `stacked-build` and the train's reason. The stack is
built offline from git objects; no branch or ref is moved, and the same
`--timeout` deadline applies.
<!-- trace:TASK-3964 | ai:claude -->
<!-- trace:STORY-2824 | ai:claude -->
<!-- trace:STORY-2824 | ai:codex -->
<!-- trace:TASK-HOME-2080 | ai:codex -->

<!-- trace:STORY-2809 | ai:claude -->
On tiered CI, a member also needs a green FULL run on its exact head before it
is admitted. Recording an approval starts that run; a member without one is
left out with a reason naming the missing, running or red run, and the train
requests a run for a head that has none. `--skip-full-check` admits such a
member and records the override in `.aida/advisor-activity.jsonl`. See
[Landing approved work](../advanced/landing.md).
`aida pr train N --expect-head <SHA>` trains PR N only while its head is
exactly that full 40-character commit SHA. A different head is refused at
admission ("request the train again for the new head"), and a head that moves
later in the run drops the PR from the train; it is not re-admitted at the new
head in that run. The flag takes exactly one PR number.
<!-- trace:BUG-2952 | ai:claude -->
<!-- trace:STORY-2693 | ai:codex -->
Train selection gates all candidates before applying `--max`. It greedily picks
the PR with the smallest sum of shared-file counts against the remaining
approved candidates, recomputing after each pick and breaking ties by PR number.
This deterministic heuristic reduces disruption to waiting PRs; it does not
promise a globally optimal schedule. Unreadable changed-file evidence stops
selection. Existing approval and landing gates still apply.

Before assembling a train, advisors can run
`python3 scripts/check-open-pr-flags.py` from the checkout. This read-only GitHub
check includes draft and other open PRs, excludes synthetic `train/*` copies,
and emits JSON naming potential duplicate long flags and PR numbers. Exit 0
means no candidates found, 1 means candidates await triage, and 2 means the
inventory could not be checked. The check recognizes explicit clap `long =
"name"`, builder `.long("name")`, and single-line bare `#[arg(long)]` /
`#[clap(long)]` declarations followed by a field. It compares added names minus
removed names within each PR's Rust diff. Macro-generated declarations and
unrecognized formatting can be missed. Matching names in different subcommands
can be legitimate; this is an advisor signal, not a merge gate. PR heads and
open state are rechecked after each diff; a moving head refuses the report.
`--fixture <file>` accepts a JSON array of `{ "number": 123, "diff": "..." }`
for offline checks without forge access.

<!-- trace:TASK-3782 | ai:codex -->
While waiting, the train reports CI run IDs and each shard's check bucket from
its existing check-row snapshot. Only `CI (...)` checks in workflow `CI` count
as shards; ancillary checks such as Release are listed separately. The Build
summary appears after all shards finish. Failed checks are named immediately.
This display adds no forge reads and leaves the readiness result unchanged;
progress lines are printed separately from required-check names. Check rows do
not distinguish runner queue time from execution time. No GitLab-specific
progress lookup or runner queue timing is provided.

<!-- trace:BUG-2538 | ai:codex -->
Train coverage audits store digest summaries per review key, including a digest
and sequence reference for the bound source event. Full review histories remain
live gate inputs. Before publishing a train branch or opening its PR, the train
budgets proof metadata and possible unbound verdict imports against the 16 MiB
evidence cap, reserving space for gate events. Riders that exceed the build-time
budget are ejected with a suggestion to ship separately. The budget is refreshed
before publication, and the actual ledger plus audit size is checked before the
audit is appended.

A newly opened train waits up to 180 seconds for its first CI checks to
register. After checks appear, pending lanes continue through the ordinary
CI wait; a missing required check after the other lanes settle keeps its
600-second registration bound. Failed check-row reads retry three times on
the same train. If CI never starts or stays unreadable, the command exits
non-zero and leaves the train PR open for inspection, with its members still
eligible. Retry the same command to resume: before admitting riders, a non-dry
train reads its intent journals under the main worktree's `.aida/train/` and
resumes only journals whose member PR set equals the requested PR set (order does
not matter). `--all-ready` uses the discovered open PR set. Nonmatching journals
are reported and retained while the requested train starts fresh. Matching journals
reconcile pinned heads with fresh forge confirmation.
<!-- trace:BUG-2547 | ai:codex --> A completed merge is
not repeated; remaining member closes finish from forge state. Recorded retirement
decisions are confirmed again before closure. Unknown evidence stops admission and
retains the PR and journal for inspection. A permanent run lock serializes whole
train runs on one main worktree, including CI waits. Concurrent `pr train` calls
refuse with a retry diagnostic. Dispatch flow/train fallback returns its request
to Pending on this contention so a later serve pass can retry. Dry runs do not
recover or write journals. Trains predating the journal retain the confirmed
owner-liveness cleanup path.

Train ownership starts when the train PR opens, before its CI wait or merge
lease. Confirmed retirement or abandonment releases its riders even if no merge
lease was taken. Admission also repairs legacy rides when the forge confirms the
old train is closed or merged, recording the release in the ownership journal.
Open trains and unknown forge evidence retain their riders; dry runs never write
these repairs.
<!-- trace:BUG-2537 | ai:codex -->

Recovery never inherits consent from the run that wrote the journal; consent
comes only from the current invocation. A journal resumes only when the PRs
named now are exactly its member set, so a human at a terminal who explicitly
names that same set consents for its recovered supervised members, with no
mandate needed. An `--all-ready` sweep or a recovery without a terminal never
consents: recovered supervised members then still need a current mandate
cover. Previously green trains wait again if CI is pending;
confirmed red CI retires the train through the normal non-landing confirmation.
Completed entries are fsynced and removed; startup also prunes valid old Done
receipts. Unreadable journals, ambiguous lookups and changed head/base/branch
pins stop admission and name the evidence to inspect.

**Seeing what the train is doing (`aida pr train --status`).** One read-only
command replaces reading `.aida/train/*.json` and `gh` by hand. For each
unfinished journal it prints the train PR number and branch, the step and how
long the train has been in it, the last forge call, the base and tip, every
member with its approved head (`riding`, `landed` or `rejected` with the
reason), and a CI summary: shards passed, checks passed, failed and pending,
then one line per workflow run. The first line says who drives it:

```text
Train: running (driver PID 41873, running 14m 2s)
train PR #4050 (train/7c1e-1)  step Ci for 12m 3s
  last call: watch CI, 8s ago
  base 91d3b85f92  tip 1a2b3c4d5e
  members:
    #4028 @ d5f90aedd3  riding
    #4036 @ ce660d553f  riding
  CI: 9/12 shards passed; 14 of 19 checks passed, 0 failed, 5 pending
```

The steps are the journal's own: `Open` (the train PR is being opened), `Ci`
(waiting for CI), `Gate` (final member gates under the merge lease), `Merge`,
`Members` (closing landed member PRs) and `Retire` (closing a train that will
not land, with the reason). A driver that holds the run lock but has not built
a train yet is still gating or building, and is reported as running with no
train. Auto-train controllers release the run lock when each pass returns,
including failed passes, before their idle interval. While running a pass,
status names a verified controller as `held by the auto-train controller pid N`.
An idle controller does not prevent an operator train or local journal abandonment.
<!-- trace:BUG-2622 | ai:codex -->

| Exit code | State | Meaning |
|---|---|---|
| 0 | running | A live process holds the train run lock. |
| 40 | none | No journal and no live driver. |
| 41 | orphaned | A journal remains but no live process drives it: `no live driver (orphaned journal)`. The output names the command that resumes it and the one that discards it. |

`--status --json` prints the same facts as one object: `state`, `exit_code`,
`driver` (`pid`, `running_secs`, or `null`) and `trains[]` (`journal`,
`branch`, `train_pr`, `base`, `tip`, `step`, `time_in_step_secs`, `last_call`,
`last_checkpoint_secs`, `members[]`, `ci`). The exit code is the same in both
forms and nothing else is printed.

The command takes no train lock, runs no gate and writes nothing, so it is safe
beside a running train. Main-worktree discovery has a 3-second timeout and
refuses status on lookup failure. Journal discovery reads one snapshot of at most
4,096 directory entries; receipts retired before open are skipped, while unsafe
or corrupt receipts still refuse status. Everything comes from local files except the CI
summary, whose forge classification and single `gh pr checks` read share a
20-second budget per train PR. Classification never repairs forge config;
when it fails the status still prints, with `CI: unavailable` and the reason. Lock occupancy always decides whether the train is running. The recorded
process supplies a PID only when its identity is still alive; stale or
unjudgeable records (another node, boot or PID namespace) leave the PID
not visible. A live recorded process with a free lock is not a driver.
`time_in_step_secs` is `null` for a journal written by a binary older than
this command.
<!-- trace:STORY-2823 | ai:claude -->

**Inspecting and discarding a blocked journal.** Run
`aida pr train --abandon <id>.json` to discard one local recovery journal. This
acquires the train run lock and leaves forge PRs, branches and members unchanged.
It also accepts malformed journals so they can be cleared after inspection.
<!-- trace:BUG-2547 | ai:codex -->

`aida pr train --sweep --dry-run` lists the journals whose members have all
landed or closed on the forge; `aida pr train --sweep` retires them under the
run lock. A member that is still open, or whose state cannot be read, keeps
its journal. Train PRs are left as they are.

**A killed driver.** The journal records the train PR number as soon as the
forge creates it, before any further GitHub call, so a driver killed at any
point after opening leaves `orphaned at Open with PR #N open (driver gone
since …)` in `--status`. On SIGTERM or SIGINT the driver re-saves its journal
naming the signal, releases the run lock and exits (143 or 130). Rerunning
`aida pr train` with the same members adopts the open train PR instead of
opening another.

Do not wrap seat train loops in an outer `timeout`. A train can wait in the
admission queue and then on train CI for longer than an hour; the driver
bounds its own waits by the CI ceiling. If a wrapper is unavoidable, make it
longer than admission plus the train CI ceiling.
<!-- trace:BUG-2789 | ai:claude -->

For manual inspection from the main worktree, open an
operator shell holding the same permanent lock as train recovery:

```bash
flock -n .aida/train/run.lock bash
```

If lock acquisition fails, wait for the current train to exit. In that shell,
inspect the reported `.aida/train/<id>.json` (for example with `jq .`), its
`change_id`, `branch`, pinned train and completed members. Use `gh pr view NUMBER`
and fresh Git/forge evidence to reconcile the train and its members. For an
interrupted open without a number, search all states with
`gh pr list --state all --head BRANCH`. A malformed entry may need its branch
recovered from the filename and forge history. Resolve remaining open train PRs
and member cleanup deliberately before discarding their recovery intent.

A crash during atomic journal replacement can leave `.<uuid>.tmp` files in this
directory. They carry no admitted intent and are ignored by recovery. While holding
`run.lock`, these temporary files can be removed; keep the `.json` entries until
reconciled. Retirement deletes a remote train branch only after confirmed closure,
with an explicit lease against its journaled tip. A moved branch or failed deletion
retains the journal for inspection and retry.

Once reconciled, move only that entry out of the live scan, retaining the file
for inspection (replace `<id>` with the reported filename stem):

```bash
mkdir -p .aida/train/archive
mv -n .aida/train/<id>.json .aida/train/archive/
exit
```

Do not delete or replace `run.lock`. The archive is not scanned on startup.
Discarding an entry neither closes a PR nor grants completion, consent or merge
authority; after leaving the locked shell, retry `aida pr train` normally.
<!-- trace:STORY-2401 | ai:codex -->

A required check that was skipped, a train PR whose head, base or state
changed, and a required check still missing after 600 seconds are not read
failures: the train PR is closed and its members are ejected with that reason.
<!-- trace:BUG-2423 STORY-2401 | ai:codex -->
<!-- trace:STORY-1690 | ai:claude -->

**Chains with** — `aida queue done` (finish on a branch) → `aida pr` (open/ship the PR) → `aida review` (if reviewed) → merge → `aida pull` (auto-bump to Completed).

---

#### Merge serialization and recovery

<!-- trace:TASK-3364 | ai:codex -->

The branch merge lease at `.aida/merge-locks/<branch>` records a cooperative
`ProcIdentity` holder generation. The shared judge reports **Alive**, **Dead**,
**ForeignUnknown(reason)** or **Refused(reason)**. Dead holders are reclaimable
immediately. Alive holders are never stolen, even after expiry or a wall-clock
jump. Separately, a persisted `deadline_boot` plus `deadline_boottime` uses
Linux `CLOCK_BOOTTIME` (including suspend): non-Alive holders become **Expired**
after 600 seconds, or after the deadline's boot ends. Clock readings are whole
seconds, so a record expires only once the clock is strictly past its deadline;
reaching the deadline second is not proof that the full TTL elapsed. This local-file deadline
is not process death and does not authorize signaling. A failed clock read
retains the lease. Incomplete publications keep their 30-second mtime grace.

Writers preserve the line-oriented format and add JSON `process` evidence.
`pid_ns=proc-identity-v1:<inode>` and the compatibility
`ttl_secs=9223372036854775807` fence older readers' PID probes and wall-time
expiry; the new boot deadline governs recovery independently. Upgrade all
mergers and `scripts/release.sh` together and retire older processes before
rollback: older writers do not share the permanent mutation guard.

At Rust acquisition, a complete record lacking both deadline fields is
rewritten once under the branch mutation guard, with a fresh boot deadline
bounded by 600 seconds. No wall-clock age is converted to elapsed boot time,
and no old PID is recaptured as an admitted holder. Unrebindable legacy process
evidence stays ForeignUnknown(MissingIdentity). Repeated acquisitions do not
extend that deadline. To migrate before train/release admission checks, run
`aida merge-lock --migrate-legacy` once on upgrade. This explicit guarded repair
also handles legacy records that prevent a caller from reaching acquisition.
Read-only inspection never rewrites records.

`aida merge-lock` text and JSON expose the holder verdict, reason, lease state,
and operator repair hint; JSON also exposes `reclaimable`. Incomplete records
report `lease_state: Incomplete`, with reclamation controlled by the 30-second
grace independently. The read-only
`aida merge-lock --check-file <path> --json` helper applies the same judge and
expiry policy for `scripts/release.sh`. The script fails closed if that helper
is unavailable or fails, preserves the helper error, and asks for an up-to-date
CLI rather than asserting that a merger is alive. Retained-lease refusals include
the observation and legacy migration guidance. The script stamps its own
unadmitted shell records with a one-hour boot deadline. Normal exit removes
only its exact publication, with a bounded five-second guard wait and an
explicit recovery warning on failure.
`AIDA_RELEASE_LEASE_TTL_SECS` does not change recovery policy.

For manual repair, stop all mergers for that branch, inspect the record on its
owning node and establish that no merge is running, then remove only that
branch's inspected lease file. Preserve `.guard-<branch>`: this permanent
sidecar serializes publication and generation-fenced deletion. Never infer
process death from wall-clock age or a numeric PID absent in another view.

### `aida review`

**One line** — drive human review of a spec against its acceptance criteria.

**Mental model.** `aida review <SPEC>` is the **human-review counterpart to `aida queue work`**. It finds the spec's *review surface* (an open draft PR, else the branch + commits, else "built locally, never pushed"), runs a reviewer over the **diff** against the spec's `## Acceptance` criteria, shows you the verdict, and lets you decide: approve, request changes, open the diff, or defer. **It never auto-merges** — the decision stays yours.

**Reach for it when** — a spec is Done and you (a human, or the reviewer seat) want to actually look at the code before it merges. This is the review *gate* of the lifecycle.

**Don't reach for it when** — you only want the diff pointer without the agent analysis (`--no-agent` just locates the surface and the recommended next command); or the orchestrator is already driving review for this spec under `aida queue work --auto-complete` (don't double-drive it — check `aida session leases` first).

**Key options (rationale only).**
- `--no-agent` — skip the reviewer-agent analysis, just report *where* the review surface is and the next command. For non-interactive contexts or when you only want the diff pointer.
- `--target-branch <branch>` — the branch a newly offered merge or pull request should target. Before offering one, AIDA checks that this branch exists on `origin` and differs from the source branch. An explicit value always overrides any saved recovery state.
- the `prompt` / `assemble` subcommands — generate a markdown review prompt from linked specs' acceptance criteria (from an explicit `--specs` CSV or parsed `(REQ-ID)` trailers in a PR's commit range). The building blocks when you want to review *outside* the interactive flow.
- `submit-draft <LAUNCH_DIR>` — Write draft.json in the launch directory and run this command. Fix any reported errors and retry. After validation succeeds, exit so the launcher can recheck and record the current draft. Validation reads the file without changing it. Any unresolved finding requires request-changes.
- `mode mass-change on|off|status` — the switch for the temporary mass-change review mode, in which reviewers defer acceptance gaps as tracked findings instead of blocking on them. `on` writes `[review] mass_change_mode` to the main checkout's `.aida/config.toml` together with the start time, who turned it on, and the expiry: one week by default, or `--days N` (1-30). Running `on` while the mode is active is refused, so the window cannot be extended without turning it off first. When the window closes the mode turns itself off, and nobody has to run anything. While the mode is on, bare `aida status` prints one line such as `mass-change mode: ON, day 3 of 7 (expires …), 12 deferred findings open`. After it expires, `aida status` says it expired. When it is off, `aida status` prints nothing about it. `off` ends the mode early and reports how many deferred findings are still open. Nothing already merged is blocked again. Deferred findings are open specs tagged `review:deferred-finding`. `--json` prints the state for scripts.

- `aida review nodes enroll` / `aida review nodes revoke` — a direct human operator adds or removes a publishing node's ed25519 public key in the shared roster. Removal refuses that node's future review credit after consumers sync. `aida review nodes publisher` configures the local host's private key path; keys and local authority evidence stay on that host.
- `aida review authorship` — publish the existing author sessions for the checked-out PR head before another host reviews it, when the PR was opened or pushed outside AIDA. Configured hosts do this automatically whenever AIDA opens a PR or pushes a new head to one. Stable session identity remains comparable when a conversation resumes elsewhere.
- `aida review publish` — retry publication of an existing locally validated verdict. Refusals with filed findings use `--blocking-findings` to name native origin IDs. Consumers verify the OpenSSH signature against the current enrolled roster, require the exact PR head and an independent reviewer, and prefer synced evidence over a contradictory local verdict. Independent concurrent refusals remain blocking. See [second review node setup](../agents/second-review-node.md); watcher reservation synchronization remains deferred.
<!-- trace:STORY-2492 | ai:codex -->

- the `record` subcommand's finding class — each recorded finding may carry a defect class from a small fixed vocabulary (incomplete-fix, fail-open, absent-evidence-reads-as-good, untested-path, contract-drift, race, perf, portability, stale-base, scope-creep), paired with the findings by position. An unknown class warns and records the finding unclassified; it never blocks the verdict.
- the `classes` subcommand — counts recorded findings per class across every verdict, archived rounds included, optionally limited to a recent window. It answers "how often does this defect class recur?" without a keyword sweep that cannot tell an approval from a refusal. Findings recorded before classes existed stay unclassified; nothing is back-filled.

**Gotchas.** A reviewer reads **code**, an advisor reads **commit messages** — when their verdicts conflict on whether to merge, trust the reviewer. The whole reason `review` runs the agent over the *diff* is that the diff is ground truth.

Interactive PR review collects the child's original verdict using the current
PR head and the exact reviewer grant issued by this launch before presenting or
re-recording it. A `request-changes` or `rejected` result arms a Rework hold and
synchronizes the forge merge-hold label. Failed collection or hold placement
returns an error; a verdict anchor alone does not finish that protection.
<!-- trace:BUG-2522 | ai:codex -->

**Chains with** — the verdict either passes the spec toward merge, or sends it to `aida rework`.

---

### `aida rework`

**One line** — the single verb for the implementer → reviewer → fixup recovery loop.

**Mental model.** When review says "changes needed," the spec has to go *backward* — out of Done, back to active work, re-queued, with the reason captured. `aida rework <ID>` does that whole sequence in one verb (a top-level alias for `aida queue rework`): it flips the status to the smart target, re-queues to the routing role, and optionally relaunches the session.

**Reach for it when** — a reviewer (or you) requested changes on a Done spec and it needs another implementer pass. Also for any "this shipped wrong, reopen it" recovery. It is also the one-keystroke **requeue** for a spec parked in Needs Attention (a punt, a drain shelve, or an advisor escalation): once you have triaged it, `aida rework <ID>` moves it to Approved, clears the parking markers the drain left, records on the spec why it came back, and puts it back on the queue, so the next drain picks it up. `aida findings list` and `aida awaiting` print this command next to each parked spec. Run `aida rework` with no ID at a terminal to walk every parked spec: each one shows the status it would land in, its queue, and any dependency it still waits on, then takes one key (`[r]` requeue, `[s]` skip, `[o]` show, `[d]` decide when a decision is open, `[q]` quit). Without a terminal it prints the requeue commands instead, and flags such as `--work` or `--status` need an ID. Returning a parked spec is an advisor decision, so it needs advisor authority (`aida role enter advisor` at a terminal), the same as `aida edit <ID> --status approved`. An advisor's `needs-human` escalation tag is cleared only when a human runs the command at an interactive terminal; an agent or drain phase gets the status change but the spec stays parked, with a warning saying so. A spec with an unanswered decision stays parked until that decision is answered (`aida questions`).

**Don't reach for it when** — the spec is genuinely fine and you just want a comment (use `aida comment add`). And mind the terminal-status guard: rework refuses on already-terminal specs unless you pass `--force` — that guard is there to stop you accidentally reopening Completed work.

**Key options (rationale only).**
- `--reason` — capture *why* it's being reworked as a comment at rework time. Do this; future-you will want the audit trail.
- `--ruling` — record an advisor ruling on the spec. The next `aida queue work` pickup prompt leads with the latest ruling (one you passed here, or a comment whose first line starts with `Advisor ruling` or `Ruling`), so a relaunched lane works from it instead of from the description alone.
- `--work` (+ `--resume`, `--permission-mode`) — also launch (or resume) a session immediately, so rework-and-pickup is one step. The pass-through flags only matter with `--work`. The retired `--steal` flag refuses explicitly; proven-dead owners are reclaimed automatically under ownership and session-end safeguards.
- `--force` — bypass the terminal-status / already-in-progress guards. The escape hatch for "yes, I really am reopening this." It does not override another session's live claim on the spec: end that session first (`aida session end <id>`).

**Gotchas.** `--no-pull` and the session flags are no-ops without `--work` — they only apply to the launched session.

**Chains with** — `aida review` (request changes) → `aida rework` → back to the implementer → `aida queue done` again.

---

### `aida integration tags`

**One line**: mark the open specs whose work has reached the integration branch but not yet `main`.

**Mental model.** Approved PRs can land on an `integration` branch first and reach `main` later, in one promotion. Until that promotion, a spec's completing commit is on `origin/integration`, the spec is not complete, and nothing in its status says its work has landed anywhere. `integration tags` closes that gap. It reads the completing-commit trailers on `origin/integration` that are not yet on `origin/main`. It adds the `landed-in-integration` tag to each open spec they name, and removes the tag from specs that are closed or no longer ahead of `main`. Completion is unchanged: a spec still completes when its commit reaches `main`.

**Reach for it when**: you merge a PR into integration, or after a promotion, so `aida list --tag landed-in-integration` shows what is waiting to be promoted.

**Don't reach for it when**: you want to complete a spec or promote integration to `main`. This command edits tags only.

**Key options (rationale only).**
- `--dry-run` prints the tag changes without making them. Use it to check the plan before tagging after a large merge.

**Gotchas.** It reads the local `origin/` refs, so run `git fetch` first if they may be stale. Otherwise a fresh landing is missed, or a spec that was just promoted keeps its tag until the next run.

**Chains with**: `git fetch` → `aida integration tags --dry-run` → `aida integration tags` → `aida list --tag landed-in-integration`.

### `aida integration merge`

**One line**: merge one open change into `integration`, after deciding whether it may go in.

**Mental model.** A change enters `integration` in one of two ways. It is approved at its current head, or it is low-risk enough to be reviewed after the merge. The second way exists only when the default branch's `.aida/config.toml` turns it on:

```toml
[integration]
review_after_merge = "low-risk"   # default "off"
max_effort = "4h"                 # largest opening estimate a spec may carry
excluded_tags = ["architecture", "security", "gate", "supervised"]
checks = ["make check-ci-fast"]   # each must exit 0 on the merge result
```

A change is low-risk when every spec its title names is in the store, carries none of the excluded tags, is not supervised (execution mode guided, operator or decide), has an `effort:open:` estimate no larger than `max_effort`, and the change touches no protected path. Protected paths are always excluded; no setting removes them. The first rule that fails is the reason the command prints, and `aida land status` shows the same reason on integration rows that still need review.

An armed merge hold refuses the merge in both cases. After the merge, each command in `checks` runs on the result. If one fails, or the merge stops on a conflict, the branch goes back to the commit it started from.

A change merged before review is not exempt from review. Its specs get the `merged-before-review` tag, the merge commit says why it was eligible, and `aida integration promotion-check` refuses a promotion until the change is approved at the head that was merged.

**Reach for it when**: you hold the integration worktree and a change targeting `integration` is ready to go in.

**Don't reach for it when**: the change targets `main`. Those land on a train.

**Key options (rationale only).**
- `--dry-run` says whether the change would be admitted, and why, without merging.
- `--push` pushes `integration` once the checks pass. Without it the merge stays local so you can run more checks first.

**Gotchas.** Run it on `integration`, with no tracked changes, equal to `origin/integration`; it refuses otherwise. The `[integration]` table is read from the default branch, not from the worktree, so a change cannot switch the setting on for itself. A value the command cannot read is an error, not "off".

<!-- trace:BUG-2690 | ai:codex -->
`aida land status` and `aida land run` read the GitHub CI job's checkout
commit and compare its first parent with the target branch tip fetched for the
pass. A mismatch reports `STALE-CI-BASE` and keeps that result out of landing
and CI-failure rework. The lander can request GitHub's merge-based branch
update for an idle, unheld branch, subject to PR head protection. Clean base
merges remain eligible for ordinary approval carryover. If the job log or
checkout commit is unavailable, landing status reports `UNKNOWN` for that CI
evidence.

**Chains with**: `aida land status` → `aida integration merge <PR> --dry-run` → `aida integration merge <PR> --push` → `aida integration tags`.

PR review coverage and merge-time commit-range reads exclude an integration
prefix when its exact tree already appears in the base branch's first-parent
history. This keeps a later squash promotion from claiming earlier constituents
again. The boundary uses Git content, not current spec status or branch naming;
without a matching tree the original range remains in force. Promotions that
combine unrelated base changes may have no exact tree match.
<!-- trace:BUG-2632 | ai:codex -->

### `aida integration promotion-check`

**One line**: check that everything on `integration` not yet on `main` was reviewed at the head that was merged.

**Mental model.** The check reads git, not tags. It walks integration's first-parent commits back to the commit the last promotion was cut from. A merge of `main` is skipped. A merge of a change must have that change's newest verdict approving exactly the merged head. Any other commit is refused, because nothing reviewed it. Removing the `merged-before-review` tag by hand changes nothing: the merge is still there, and so is the missing approval.

For each change that fails, the output names the change, its merge commit, and the `git revert -m 1` that takes it out of the snapshot. The command exits 1 when anything fails. For each change that passes, it removes the `merged-before-review` tag from the change's specs.

**Reach for it when**: you are about to cut a promotion from `integration`.

**Key options (rationale only).**
- `--tip <COMMIT>` checks a commit other than `origin/integration`, for example a promotion branch's head.
- `--since <COMMIT>` names the integration commit the last promotion was cut from. A promotion is squashed into `main`, so git cannot always tell which commits it carried. Without `--since`, the check goes back to the newest integration commit whose content is exactly a commit on `main`. A promotion leaves such a commit only when `main` took nothing else in between; otherwise the check reaches further back than it needs to and may refuse over commits that are already on `main`.

**Gotchas.** It reads the local `origin/` refs, so run `git fetch` first. An approval at a different head does not count, even when the difference is only a merge of the base. A `--since` commit that is not on the tip's first-parent line is an error, not an empty check.

**Chains with**: `git fetch` → `aida integration promotion-check --since <last cut>` → cut the promotion.

## The two-leg git model: `fetch` / `pull` / `push`

Here's the thing raw git doesn't know about your AIDA project: **there are two branches that must move together** — your **code** branch, and the orphan **`aida-store`** branch that holds the specs. `aida fetch`/`pull`/`push` are the verbs that keep both legs in sync, because doing one and forgetting the other is the mistake everyone makes. Each takes `--code-only` / `--store-only` to scope to one leg when you mean to.

An explicitly enabled clone-local `work` transport profile changes push/pull
planning and execution to store-only refs: push is ref-only and pull is
fast-forward-only after scanning incoming history; dry-run/JSON plans perform
no fetch or lifecycle actions.
See [transport configuration](07-project-setup.md#aida-config-transport) for
enrollment, the execution boundary, and the raw-Git bypass limit.
<!-- trace:STORY-1742 | ai:codex -->

### `aida fetch`

**One line** — refresh both remotes' refs without merging or touching your working tree.

**Mental model.** The *read-only* leg-aware counterpart to `pull`. It updates what `origin/<branch>` points at — for both code and store — so downstream checks (the statusline "behind by N," queue prechecks, rebase dry-runs) see current reality, without the cost of two `git fetch`es or the surprise of an implicit merge.

**Reach for it when** — you want to *know* whether you're behind before deciding to pull/rebase; or a background caller (statusline, hook) needs fresh refs cheaply (`--quiet`).

**Don't reach for it when** — you actually want the changes in your tree (that's `pull`). `fetch` never merges.

**Chains with** — `fetch` → inspect → `pull` or `rebase`.

### `aida pull`

Set `AIDA_PULL_TIMING=1 aida pull` to print phase starts and elapsed times to
stderr (fetch/merge, scans, cache work, completion, schedules and mirror push
when those phases run). Timing is disabled by default.
<!-- trace:BUG-2589 | ai:codex -->

**One line** — bring both legs down from origin (code via fast-forward, store via rebase).

**Mental model.** Symmetric to `push`. The code leg is `git pull --ff-only` *by design* — it refuses to surprise your working tree with an auto-rebase; on divergence it hands you the explicit rebase command rather than guessing. The store leg uses rebase (store conflicts are rare and the worktree is AIDA-managed). **`pull` is also where Done→Completed auto-bump happens** — after the store pulls, it promotes any spec whose referencing commit just landed on main.

Store pulls (`aida pull` and `aida db sync --pull`) fetch only the named branch
into a temporary ref, resolve its commit, remove the ref, and rebase onto that
SHA. Concurrent code fetches and overlapping fetch refspecs cannot change the
chosen rebase target through shared `FETCH_HEAD`. Structural conflict merging
and plain-pull abort recovery still apply. A failure reports the Git error;
absence of an active rebase does not imply a transient network problem. This
target isolation does not serialize concurrent store commits or rebases.
<!-- trace:TASK-1604 | ai:codex -->

Concurrent pulls of the same kind in one checkout can reuse a successful
in-flight pull only after checking that each selected leg contains the
currently advertised origin head and the selected store leg has no pending
writes. `aida pull` checks the code remote unless `--store-only` was selected.
A moved or unreadable remote vetoes
reuse. For diagnosis, `AIDA_PULL_COALESCE=0 aida pull` disables coalescing;
the same setting applies to `aida db sync --pull`.

The pull in flight is named by a marker file beside the coalescing lock
(`pull-<kind>-running.lock`: process id, process start identity, pid
namespace, call token).
The lock itself is taken only while a caller decides whether to wait, reuse or
run, and is closed before the pull starts, so no coalescing lock is held or
inherited while the store window, its hooks or `git gc` run. A marker whose
process is gone is ignored. A pull started by a hook of the running pull does
not wait for it: it runs at once and meets the ordinary store lock.

`AIDA_PULL_COALESCE_WAIT_SECS` sets the wait budget in seconds (default and maximum 30).
On expiry the caller runs its own pull through the ordinary store lock.
`AIDA_RECONCILE_WATERMARK_TTL_SECS` bounds reuse of a completed code-derived
reconcile for unchanged code and store HEADs (default 900); set it to `0` to
force reconciliation on every pull. These controls accept unsigned integer
seconds; invalid values use the defaults. Disabling coalescing does not disable
the reconcile watermark, so set both controls when diagnosing stale reconcile
results.
<!-- trace:BUG-2565 | ai:codex -->

**Reach for it when** — starting work, syncing after others merged, or right after a merge to trigger the auto-bump. The `--dry-run` (and `--json`) variant shows what *would* come down — the safe "what changed upstream?" check.

**Don't reach for it when** — the code leg refuses with "diverged" — that's not a `pull` failure, it's `pull` correctly refusing to auto-rebase. Follow the printed hint (`git pull --rebase` after inspecting) or use `aida rebase`. The `--auto` flag handles *stacked-branch* re-basing specifically; it deliberately refuses anything the classifier flags `diverged-risky`.

**Key options (rationale only).**
- `--dry-run` / `--json` — fetch both legs and show what each would pull, without merging. The pre-flight.
- `--no-gate` — skip the post-pull merge-gate (which promotes pending node-aware IDs to their agreed short form). It's idempotent and cheap, so skip it only in tight loops; `AIDA_AUTO_MERGE_GATE=false` is the project-wide opt-out.
- `--auto` — auto-rebase tracked *stacked* branches whose base just merged. Narrow, powerful, and self-limiting (refuses risky cases into `/aida-rebase`).

**Gotchas.** If the auto-bump "misses" (the YAML was unreadable at pull time, or the spec flipped to Done *after* its commit already landed), recover with `aida db reconcile-status` — a manual replay of the same scan over a wider window. You don't hand-set Completed; you re-run the bump.

**Deliberate reopen.** A status edit or CLI/MCP rework out of Done/Completed
records the code-repository HEAD. Both pull-time auto-bump and manual replay
ignore completion evidence at or before that reopen point, including closure
holds and review propagation. A genuinely later commit can complete the spec.
The marker is best-effort when the code repository cannot be read.
<!-- trace:TASK-1600 | ai:codex -->

### `aida push`

**One line** — push both legs to origin (the two operations you routinely forget to do together).

**Mental model.** Symmetric to `pull`: `git push` on your branch *plus* `aida db sync --push` for the store. The entire reason it exists is that pushing code but forgetting the store (or vice versa) leaves a collaborator with code that references specs they can't see.

**Reach for it when** — you've committed work and/or filed/edited specs and want both visible to others. `-m/--message` commits pending store changes in the same breath.

**Don't reach for it when** — you're in CI/scripted context where the interactive pre-push checks ("branch behind main," "PR already merged") would hang on stdin — pass `--no-rebase-check`. And `--dry-run` first whenever you're unsure what's pending on either leg.

**Gotchas.** `AIDA_PUSH_DEFAULT=code|store` flips the default scope if your workflow leans one way. **One hard-won caution** (a real near-miss): in a *shared working tree* where sibling agents have branches checked out, your local branch's upstream can get silently repointed — a "Everything up-to-date" after a real commit is the red flag. Verify `git rev-parse --abbrev-ref @{u}` before pushing, and prefer your own worktree.

### `aida rebase`

**One line** — detect, classify, and (optionally) execute a rebase of the current branch onto its upstream.

**Mental model.** Four phases: **detect** (ahead/behind + file-path overlap), **classify** (clean / ahead-only / behind-only / diverged-safe / diverged-risky), **execute** (auto for safe cases, prompt for risky), **report**. It's stateless and safe to invoke anywhere — its first job is to *tell you what kind of divergence you have* before doing anything.

**Reach for it when** — `aida pull` refused with "diverged," or you just want to know your rebase situation (`--dry-run` classifies and exits without touching anything).

**Don't reach for it when** — you have a dirty tree you don't want auto-stashed (`--no-stash` makes it refuse instead) — decide consciously. And risky (file-overlap) cases will still prompt; don't `--auto` your way through a conflict-likely rebase blind.

**Key options (rationale only).**
- `--dry-run` — classify only. The "what would happen" that should precede any real rebase. Run from inside a linked worktree (`git worktree add`), it classifies that worktree's branch and working tree, not the primary checkout's. <!-- trace:TASK-1321 | ai:claude -->
- `--auto` — execute the *safe* classes (behind-only, diverged-safe) without prompting; risky still prompts. The right default for "just catch me up if it's clean."
- `--no-fetch` — classify against the already-cached upstream (when you just fetched and don't want to again).

---

### `aida remote`

**One line** — wire up a git `origin` for a project that has none (guided bootstrap).

**Mental model.** AIDA's store and sync verbs need a remote. `aida remote create` walks you through getting one — GitHub (via `gh`), a remembered personal GitLab (push-to-create over SSH, no token needed), another GitLab host, or attach-an-existing-URL — and `aida remote attach <url>` wires a repo you made elsewhere.

**Reach for it when** — `aida push` said "no origin — skipping," or you're setting up a fresh project and want the remote wired without leaving the CLI.

**Don't reach for it when** — you're on a corporate GitLab where push-to-create is disabled: don't fight it — create the repo in the UI, then `aida remote attach <url>` (the clean fallback the menu offers).

**Gotchas.** Non-interactive (no TTY, no route flag) it prints the manual recipe and exits cleanly rather than hanging — so it's CI-safe. Pre-select a route (`--github` / `--gitlab <host>` / `--attach <url>`) to stay scriptable.

**Mirror hubs.** A project can keep a second hub (for example a GitLab mirror) level with `origin`. `aida remote mirror-sync` pushes origin's default branch and spec store to every mirror listed in `[store.sync] mirror_remotes`, one line per hub and branch (`--json` for scripts). It fetches and pushes origin's observed SHA, ignoring and reporting local-only commits even if a protected origin has rejected them. The pre-push hook only mirrors a proposed ref when origin already advertises that exact SHA; pending or rejected updates are skipped. A later mirror-sync catches up the default branch and store; `aida push` fans out code branches after origin accepts them. Raw `git push` of feature branches or tags requires retrying the mirror hook plumbing once origin confirms the ref. <!-- trace:BUG-1803 | ai:codex --> It only fast-forwards: a hub that has diverged is reported, left untouched, and the command exits non-zero. `aida pull` runs the same sync quietly after a successful pull, because a merge done on the forge never fires the local pre-push mirror hook. The hook itself is generated once, at `aida remote mirror` time: `aida doctor` (category `mirror-hook-drift`) compares the installed hook against the current script and reports when a re-run of `aida remote mirror <name>` is needed to pick up hook fixes — it recognizes only AIDA's own hook and never flags a custom pre-push hook. <!-- trace:BUG-1738 | ai:claude --> `aida remote mirror <name>` lists the hub in `.aida/config.toml` and then settles that change: run non-interactively it commits only that file (`[AI:aida] chore(remote): list <name> as a store mirror`); on a terminal it asks first. If you decline, or the file already had uncommitted edits, nothing is committed and it prints `config changed: .aida/config.toml — commit it with: …`. It ends with next steps: run `aida remote mirror-sync` to bring the new hub level now, since the first push skips a mirror until origin confirms the ref, then `aida remote status` to confirm every hub is in sync. `aida init` handles its end-of-run config refresh (forge provider, project capabilities) the same way: committed when you accepted the scaffold commit, otherwise announced. <!-- trace:BUG-1938 | ai:claude -->

**Chains with** — typically right after `aida init` on a project with no remote; then `aida push` works.

---

### `aida identity`

**One line** — the project's email allowlist: refuse commits and pushes that would publish a non-allowlisted author, committer, or Co-authored-by email. <!-- trace:TASK-1330 | ai:claude -->

**Mental model.** A work machine whose git config carries an employer address will happily sign every commit with it, and nothing in stock git objects. Declare the addresses this project may publish under `[identity] allowed_emails` in `.aida/config.toml`; from then on `aida identity check` reports the identity a commit made here would carry, `aida commit` refuses to assemble a commit under any other address, and the pre-push hook installed by `aida identity install-hook` refuses a push that introduces *any* commit — author, committer, or `Co-authored-by:` trailer — outside the allowlist. The push gate is fail-closed: if the gate cannot run (unreadable config, missing subcommand) while an allowlist is configured, the push is refused rather than waved through. `aida pr ship` closes the last gap: when a squash merge's body would carry a non-allowlisted co-author trailer, the body is replaced with the branch's commit messages with the offending trailers stripped. The `link` / `list` / `show` subcommands are a different concern sharing the namespace: the shared person-alias registry that collapses one human's several identity strings into one canonical person.

**Reach for it when** — a machine's git config might carry an identity this repository must never publish (work laptop, shared box), or right after an identity leak while you rewrite history — this is the recurrence guard.

**Don't reach for it when** — no allowlist is configured: every check is silent, so there is nothing to bypass or tune. The gate is opt-in per project.

**Gotchas.** The installer never clobbers a custom pre-push hook — it prints the lines to paste instead. Repos running the mirror fan-out hook get the gate embedded in that same hook (git only runs one pre-push hook); re-running `aida identity install-hook` or `aida remote mirror <name>` refreshes an older gate-less install in place. `aida doctor` (category `identity`) reports a git identity outside the allowlist and a pre-push hook that does not run the gate. A deliberate bypass is `git push --no-verify` — loud, explicit, and on you. Pushes from the `.aida-store` worktree (the spec store) are gated by the owning project's allowlist — the store's own `.aida/config.toml` is never consulted. A store checkout whose owning project cannot be resolved (for example a standalone clone of the `aida-store` branch outside `<project>/.aida-store`) is refused; attach the store as a linked worktree at `<project>/.aida-store` (as `aida init` does) or bypass deliberately with `git push --no-verify`. A linked code worktree without its own `.aida/config.toml` uses the main worktree's allowlist. <!-- trace:BUG-1926 | ai:claude -->

**Chains with** — `aida commit` (commit-time enforcement point), `aida remote mirror` (shared pre-push hook), `aida doctor` (drift reporting), `aida pr ship` (squash-body sanitizer).

---

### `aida changelog`

**One line** — generate `CHANGELOG.md` mechanically from git tags + the spec graph.

**Mental model.** The changelog is *derived*, not hand-written: `changelog` walks `v*` tags as release boundaries, scans the commits between them for `(SPEC-ID)` trailers, classifies each referenced spec (Features / Fixes / Documentation / Infrastructure / Internal / Other), and renders one structured section per release. Same git state → byte-identical output, so it's safe to regenerate any time.

**Reach for it when** — cutting a release (it's part of the release flow), or any time you want the changelog to reflect what actually merged. `refresh` writes the file (idempotent); `generate` prints to stdout/`--out`; `preview` shows only the `[Unreleased]` section.

**Don't reach for it when** — you want to *hand-edit* prose into the changelog — it's mechanically regenerated, so manual edits get overwritten. If a release needs narrative, that belongs in release notes, not `CHANGELOG.md`.

**Gotchas.** The classification depends on the `(SPEC-ID)` trailer convention — commits without a trailer land in "Other." This is one more reason the commit-trailer discipline matters.

**Chains with** — driven by `aida release` (which regenerates it as part of the version bump); reads the same `(SPEC-ID)` trailers that earn Done→Completed.

---

## Where to go next

You now own the back half of the lifecycle and the two-leg sync model. Next:
- **[Chapter 3 — Work & autonomy](03-work-autonomy.md)**: the front half — queue, pickup, and letting agents drain work (where Done comes *from*).
- **[Chapter 8 — Reporting](08-reporting.md)**: `history` / `metrics` to *see* the lifecycle you just drove.
- The full state machine, with every edge and edge-case, is [`docs/lifecycle.md`](../lifecycle.md).


### `aida merge-hold auto-release`

Release an eligible Rework-only hold from a fresh recorded approval at the
current PR head. Omit the PR number to inspect every local hold, or use
`aida merge-hold auto-release <pr>` for one. Any seat may retry this command;
it has no override flag and never merges. Refused candidates remain held and
produce a nonzero exit with a reason. The review-record handler runs the same
release after a verified APPROVED write. A hold composed with any non-Rework
kind keeps the human clear, and so does a sensitive spec unless a mandate
started with `aida mandate start --include-supervised` covers it (see
[`aida mandate`](#aida-mandate)). See [clearance policy](08-reporting.md#merge-hold-gate-and-clearance-limits)
for grant, arming-round, metadata and audit requirements.

- **Composed Rework holds.** When refusals on several specs compose into one
  hold, each refusal must be answered by its own fresh approval at the PR
  head. One unanswered or unreadable refusal keeps the whole hold, and the
  reason names it. The clearance records the primary approval and lists the
  others under `also_released_by`.
- **Busy lock.** The release's second check and the marker removal run under
  a per-PR hold lock, which hold placements take too. If another placement or
  release holds it for 10 seconds, the command refuses with
  `merge-hold PR-N is busy` and changes nothing; re-run it.
- **Withdrawn clearances.** If the second check refuses after the clearance
  was written (for example, the head moved), the clearance is moved aside to
  `.aida/merge-hold-clearances/PR-N.superseded-<timestamp>.json` for audit, an
  "authorization withdrawn" comment is posted, and the hold stays armed. A
  superseded file is never read as a clearance. When two releases of one PR
  overlap, the one that finishes second leaves the first one's clearance in
  place.
- **Order.** Auto-release records the clearance, posts the audit comment,
  drops the forge labels, and removes the marker last, so a forge failure
  leaves the hold armed for the next retry. The human `aida merge-hold clear`
  records the clearance, removes the marker, then drops the labels; the
  operator sees any label failure and re-runs it.
<!-- trace:STORY-1687 | ai:codex -->
<!-- trace:TASK-1951 trace:TASK-2286 | ai:claude -->

### `aida mandate`

**One line** — a time-boxed fire-fighting mandate that lets the advisor seat
ship held PRs while the operator is away.

**Mental model.** Normally only a human at a terminal can release a merge-hold.
`aida mandate start --ship-held` (human at an interactive terminal only) mints a
mandate bound to the advisor seat of the person who started it. While it is
active, `aida pr ship <pr>` from that advisor seat may release the hold and
merge, but only when an approval with a verified reviewer identity covers the
PR's current head, that approval came from neither the implementer nor the
shipping session, the advisor did not author the work, and CI is green.
The stale-approval override of `aida pr ship` is never honoured under a
mandate.

**Options.** `--ttl` sets the duration (`8h` by default, `90m` style also
accepted, at most `24h`). `--reason` records why. `--scope <scope>` adds explicit scopes such
as `dispatch` (`aida mandate start --ship-held --scope dispatch`), and
`--drive` starts a drive mandate covering all scopes. `--include-supervised`
covers sensitive specs (security, containment, review or merge authority,
guided, keystone) and unheld PRs that require supervision because an execution
mode is unset or differs from `drain`. The same approval, authorship, CI and
protected-path checks apply. The mandate audit records an unheld ship of this
kind as `supervised-by-mode`. With `--drive`, `--exclude-supervised` keeps
sensitive specs human-only. `--include-gate-paths` also covers protected-path PRs in
ships and trains; all other gates still apply.

**Renewing.** `aida mandate renew [--for <duration>]` (`--ttl` is the same
flag) extends the active mandate in place. Its scope, supervised flag,
protected-path opt-in, reason and id stay the same, and anything already acting under it (queued dispatches, the
drive tick, a running `aida deputy`) keeps working. The new expiry is now plus the duration: by default
the duration it was started with, at most `24h`. Like start and stop, it needs
a human at an interactive terminal. If the latest mandate expired, renew
re-mints its scope, supervised flag and reason with a fresh ID and TTL, and prints when
the old mandate expired. Old derived grants stay expired. Stopped mandates
stay stopped. With no prior mandate, run `aida mandate start --ship-held`.
A renewal can also change the mandate with the start flags: `--ship-held` and
`--scope <scope>` add scopes (a renewal never removes one), `--drive` makes it
a drive mandate, `--include-supervised` / `--exclude-supervised` and
`--include-gate-paths` / `--exclude-gate-paths` set those flags, and `--reason`
replaces the reason. A flag you do not pass keeps its value. Each change is
printed as `name: before -> after` and recorded with the renewal in the
mandate's lineage. Human gates keep their existing policy. A revived mandate
records the mandate it replaced and the same change lines, and
`aida mandate status` shows them as `revived:`. Turning off the supervised
flag or the protected-path opt-in takes effect at once: a ship or train
already in progress that started under the wider mandate is refused before
its merge, and its hold is put back.

**Renewing your session grants with the mandate.** After the mandate is
renewed (or revived), the same command extends, in place, every live session
grant that started from your own `aida role enter`: your advisor, product and
integration seats, and the deputies, runners and controllers launched from
them. These are the grants `aida mandate status` lists. Each grant keeps its
ID, the processes it is bound to, its subject and its delegated seats. Only its
expiry changes:

- A root grant (the one `aida role enter` issued) is extended to the
  mandate's new expiry, but never beyond the `[seat] max_grant_hours` cap that
  `aida role enter` applies in the directory where you run the command. That
  cap can never exceed the 168h hard ceiling.
- A descendant is extended only while every grant above it is still valid.
  It is extended to its parent's new expiry, within the same cap, so it never
  outlasts the grant it came from. A child that a launcher capped below its
  parent keeps that shorter expiry.
- Renewal never shortens a grant. A grant that already lasts longer is
  printed as `kept`. An expired or revoked grant is never revived, and neither
  is anything under one. Those grants are printed as `skipped`. Inline
  `aida agent new` parents are not part of this.
- A relay's parent grant is skipped and left to the relay's own
  `aida role renew-parent`. This covers the replacement grant, the grant it
  replaced, and the grants under it. Extending them here would extend the
  relay twice.

Each grant is rewritten under its own record lock and checked again under
that lock, so a revoke that happens at the same moment wins. Grants are
extended one at a time. If one fails, the grants already extended stay
extended. The command prints one table with each grant's role, holder
processes, old and new expiry, and outcome (`extended`, `kept`, `skipped` or
`refused`, with the reason). If any grant it should have extended was refused,
the command exits non-zero and names that grant. The mandate renewal still
stands. A refused seat needs `aida role enter` again, or its agent needs to be
relaunched. Each extension and refusal is also recorded in the renewal's
audit event. A sandboxed tool call presents the grant through a session key,
and that key keeps its original expiry unless the renewal runs in the terminal
that holds it. The table notes every key that keeps its old expiry. Bound
processes keep the extended grant either way.

During the last 60 minutes, the status/hook banner shows
`MANDATE expires in Nm, run: aida mandate renew`. A deduplicated mail notice
is queued for the operator and advisor; failed deliveries retry on the next
status, hook or due-job read. Advisor/operator due jobs surface the same
human-terminal action. These checks run when those surfaces are read; there
is no background timer.
<!-- trace:STORY-2346 | ai:codex -->
Each renewal is recorded on the mandate (who renewed it, the old and the new
expiry) and in `.aida/events.jsonl`. `aida mandate status` shows the renewal
count.
Specs tagged `operator-only` or with execution mode `operator` or `decide`
always stay human-only. Exclusion is sticky: a spec that was ever in an
excluded class, in any stored version or in the local exclusion ledger
(`~/.aida/mandates/exclusions.jsonl`, append-only), stays excluded after the
tag is removed. A mandate releases only eligible typed holds. A recorded hold
with a missing marker, a label-only hold or a recusal hold still needs a human.
For a held train member, the train records mandate coverage at the source PR
head under the merge lease before releasing the hold. Final verification
checks that release against the recorded coverage and revalidates mandate
authority, approval and CI before merging.
<!-- trace:BUG-2663 | ai:codex -->
<!-- trace:BUG-2666 | ai:codex -->

Mandate exclusions also consider committed trace IDs in changed source hunks and
their enclosing Rust functions/impls, plus the file’s leading header traces
(including doc comments), on both base and head. Rust module comments outside
fn/impl items and their leading prefixes also add exclusions, including traces
between items and at EOF. Inline-module headers apply even when attached to an
unchanged first function. Other unchanged fn/impl prefixes remain scoped.
Deletions and renames
retain the old traces. When a hunk cannot be attributed safely, the check uses
the full file; other text formats (including docs, configuration and hooks) use
that conservative fallback. Every changed text path is scanned, including nested
build directories. A stale local `origin/<base>` can include older changes and
therefore exclude more specs; fetch the current base before retrying.
These IDs only add exclusions, with the same sticky history/ledger rules. They
grant no completion credit or author/reviewer authority. Unreadable evidence or
a changed/dirty store refuses mandate coverage; fetch missing source commits or
finish the store write before retrying. See OVERVIEW.md for source scope and
fallback limits.
<!-- trace:TASK-1790 | ai:codex -->

**Stopping.** `aida mandate stop` (human at a terminal) ends it at once. Expiry
is checked by every ship at the moment it decides, again under the merge lease,
and once more immediately before the merge call. `aida mandate status [--json]`
shows the current mandate; the statusline shows `MANDATE <time left>` while one
is active. The full status also summarizes the operator principal's role-enter
grants and descendants: one text line per role and holder, giving how many are
valid, the earliest expiry among the valid ones, and the refused ones counted
per distinct reason. Each grant's id, holder PIDs, parent, expiry, effective
seat lifetime cap and configuration origin are in `--json`. There each holder
names its pid namespace (`pid_ns` is null for the host, otherwise a sandbox's
namespace inode, where the same number names an unrelated process). The cap is the one
`aida role enter` enforces where you run the command, so a worktree's own
`[seat] max_grant_hours` applies there. Text omits and counts a grant only if its
chain is complete and a record in the chain is revoked or has been expired for
more than 24 hours. Grants with incomplete chains stay listed even when a
readable record meets either condition. Inline agent-new roots are outside this
inventory. This read-only report does
not renew grants or establish that the reader may present them. JSON carries
these rows under `grant_inventory`, plus `mandate_diagnostics` with the effective
mandate cap, its origin and rejected-record warnings. The JSON leaves out the
same grants as the text, never a valid one, and counts them in
`grant_inventory.older_omitted`; `--json --all` lists every grant. Lowering a mandate cap
continues to reject records whose lifetime exceeds it; status does not
grandfather them.

**Audit.** Each release is recorded in the merge-hold clearance ledger and in a
PR comment as `released under mandate <id> by advisor`; start and stop are
recorded in `.aida/events.jsonl`. The authority record lives only in the
user's AIDA home (`~/.aida/mandates/`, mode 0600), never in the shared store.
Each record is re-validated on every read (24h cap, no future issue time,
advisor seat, current user, a 0600 regular file you own, never a symlink); an
invalid record is ignored with a warning. Stopping writes a `<id>.stopped`
tombstone that is never removed, so editing a record cannot revive it.

**Trust boundary.** Start and stop require a human at an interactive
terminal. A same-uid process that forges files in the AIDA home is outside the
threat model, the same as for session grants: the mandate keeps work moving
while the operator is away, and is not a defense against a malicious agent
running as the same user. Accepted risk: a process that wraps itself in a
pseudo-terminal passes the terminal check, as it does for `aida role enter`.
<!-- trace:STORY-1698 | ai:claude -->

#### Drive mandates

**One line** — `aida mandate start --drive` makes the system drive the open
list while you are away: the advisor seat may ship held PRs, sign off sketches
and dispatch fixers, and a 15-minute tick routes every stalled lane.

**What it covers.** `--drive` implies `--ship-held` and covers sensitive specs
unless you pass `--exclude-supervised`. Everything above still applies: the
same human-only start, renew and stop, the 24h cap, sticky exclusion,
and specs tagged `operator-only` (or in `operator` / `decide` mode) stay
human-only.

**The tick.** The `mandate-drive` schedule job runs `aida fleet drive --tick`
every 15 minutes (with no drive mandate it does nothing). The tick runs no
model and holds no seat grant. It ignores a grant, role or purpose in its
environment and removes them from anything it starts. For each relay run and
each held PR:

- **Substrate actions it does itself:** expiring leases of dead sessions,
  notifying you, and ledgering every decision.
- **Seat actions it routes to the advisor:** shipping an approved held PR,
  signing off the sketch a blocked relay waits on, answering a blocked relay's
  question, re-dispatching a crashed, capped or slot-starved run, and
  dispatching a fixer for an approved spec nobody owns (no live claim, no
  branch, no open PR). Each one arrives once as a due item in
  `aida awaiting` and an advisor mail carrying the exact command. A blocked
  relay counts as a sketch signoff only when its question names a spec that
  is open with a sketch comment newer than its last `ADVISOR SIGNOFF`;
  otherwise it is a question to answer.
- **What it sends to you:** an advisor-seat run, a run stopped on API credits,
  and anything behind a human gate.

It never ships or clears a hold itself. Before each action it re-reads the
mandate, so a stop or an expiry takes effect mid-tick.

**Crashed relays.** The tick restarts a relay itself only when the relay died
without its exit handler running (killed or crashed, not stopped, capped,
blocked or finished), and only when all of these hold:

- the run's `relay.launch` record shows that you started it at a terminal,
  that it belongs to the mandate's principal, and that its profile is unchanged;
- it is not an advisor-seat or forced-seat run, and no `relay.norestart` marker
  is present (the relay's no-restart option writes one);
- the run's spec is known: from its status, or from the spec named at
  launch (the relay's spec option or the profile's `spec` key), and not an operator-only spec;
- no agent session of the run is still alive (a `kill -9` of the relay alone
  leaves its session running; stop it first);
- it has been restarted fewer than 3 times, after waiting 1, 2 and then 4 ticks;
- sessions are left in its budget and the mandate has at least 30 minutes left;
- the mandate was started with the `relay-restart` scope (`--drive` adds it;
  a drive mandate started before it existed does not cover it).

The restart runs the record's resume arguments (the same run, its existing
handoff, no initial prompt), with its session limit set to the sessions
left. It uses no grant and no session role. Any other crashed run
goes to the advisor as before. After the third restart you get one
crash-loop notice.

**No advisor.** If no advisor seat has been active in the last 30 minutes, you
get one notice per absence. Seat actions wait in `aida awaiting` for the next
advisor; the substrate actions continue.

**Human gates (opt-in).** List the actions that stay human:

```toml
[mandate.human_gates]
ops = ["ship"]   # any of: ship, sketch-signoff, dispatch, hold-clear, relay-restart
```

- The list is empty by default. An unknown op is a configuration error.
- Gates come from `origin/main:.aida/config.toml` and `~/.aida/config.toml`.
  To select a different remote-tracking ref, name the repository's Git directory
  in the operator's `~/.aida/config.toml`. Use the absolute path, with symbolic
  links resolved, that this command prints:
  `git rev-parse --path-format=absolute --git-common-dir`.

  ```toml
  [gate_branches]
  "/home/joe/ai/herdr/.git" = "aida-main"
  ```

  Linked worktrees share that entry. An entry that names a checkout instead
  gates every action, in every project, until it is corrected. Only the
  operator's file can select the branch. A missing selected ref requires a human
  decision. Held PRs are still compared with `origin/main`; without it, a human
  decides. `whoami` and
  `aida mandate status` show the selected ref, as `committed_gates_ref` in JSON.
- If the committed layer cannot be read, every action is gated.
- Committed gate reads and held-PR path diffs ignore inherited `GIT_*` variables
  except for the fetch limits `GIT_ALLOW_PROTOCOL`, `GIT_NO_LAZY_FETCH`, and
  `GIT_PROTOCOL_FROM_USER`. Held-PR diffs ignore local grafts, replacement refs
  and the commit graph, and report repository-root-relative paths including submodules.
  Set `safe.directory` in a Git config file if the checkout requires it.
- A PR that changes `.aida/config.toml`, anything under
  `aida-cli-lib/src/gate/`, or the gate-path ratchet
  `aida-cli-lib/src/tests/story_1888_gate_paths_tests.rs` requires a human merge
  by default. A human at a
  terminal can opt in with `aida mandate start --drive --include-gate-paths`
  (or `--ship-held --include-gate-paths`). Such a mandate lets ships and trains
  take protected-path PRs and release their eligible holds. Train CI on top of
  main replaces each member's CI rerun. The matched path, protected entry and
  source are recorded in release audit lines and commit audit trailers.
  `aida mandate status` shows the opt-in. Existing records default to false.
  `aida mandate renew --include-gate-paths` turns it on for a running or
  revived mandate and `--exclude-gate-paths` turns it off; a renewal that
  passes neither keeps it as it was. Unresolved changed
  paths still refuse, and human gates, holds, approval at head, independent
  review and authorship checks still apply. The protected floor and config
  layering are unchanged.
  Listing `ship` or `hold-clear` stops mandate rework releases too.
- You can protect more paths. Entries are exact paths, or directory prefixes
  that end in `/` (`gate/` matches `gate/x.rs`, never `gateway/x.rs`):

  ```toml
  [mandate.human_gates]
  protected_paths = ["aida-cli-lib/src/pr_cmd/", "scripts/release/"]
  ```

  The same two layers apply. Each layer can only add paths: neither can remove
  a built-in one. A malformed entry (absolute, `..`, a glob) is a
  configuration error, so every action is gated. `aida mandate status` lists
  every protected path and where it came from (`--json`: `protected_paths`).
  A refusal names the matching entry and its source.
- `[mandate.drive] max_actions_per_tick` (default 10) is honoured from
  `~/.aida/config.toml` only.
- Drive never clears holds; `hold-clear` exists so you can state that
  explicitly.

**Where you see it.**

- `aida mandate status --line` prints
  `MANDATE drive · 5h40m left · by joe · <reason> · gates: none`.
- Every session prints that line at start and on every turn.
- `aida session handoff --show` prints it first, read live, never copied into
  the handoff.
- Each seat sees one line when the mandate expires or is stopped.
- `aida mandate status` lists the action counts and the last 10 actions, and
  `aida digest` has a "Mandate-driven" section.

**For programs.** `aida mandate status --json --brief` prints one line without
reading grants or sending expiry notices. The end stays the scheduled UTC time
even after a stop. A missing or empty mandate directory gives `none`.

```jsonl
{"state":"active","ends_at":"2026-12-30T18:00:00Z","stopped_at":null,"scopes":["drive"]}
{"state":"ended","ends_at":"2026-12-29T18:00:00Z","stopped_at":null,"scopes":["ship-held","dispatch"]}
{"state":"stopped","ends_at":"2026-12-30T18:00:00Z","stopped_at":"2026-12-30T16:00:00Z","scopes":["ship-held"]}
{"state":"none","ends_at":null,"stopped_at":null,"scopes":[]}
```

If the directory cannot be listed, or any record is unusable and no valid
mandate is active, the command exits nonzero with empty stdout and a reason
on stderr. A valid active mandate takes precedence over unusable records.
Use `--brief` with `--json` alone, without `--all` or `--line`.

**Before you leave.** `aida mandate start --drive` and
`aida doctor check mandate-drive` warn in these cases:

- no schedule driver is installed;
- no enabled job runs the tick;
- the driver would run as a different user than the one who started the
  mandate. The fix is `AIDA_USER=<you>` in the driver's environment.

`aida fleet drive` on its own previews what `aida fleet drive --tick` would
route, and changes nothing. The preview applies the same holds as the tick: an
unreadable store, `[mandate.human_gates]`, and the operator-only floor of every
spec a lane touches. `aida fleet drive --json` prints that preview as JSON, and
`aida fleet drive --tick --json` prints the tick report.
<!-- trace:STORY-1700 | ai:claude --> <!-- trace:TASK-1955 | ai:claude -->

### `aida pr ship-batch`

**One line** — ship several PRs that need a human merge, one at a time, in your
order, while you only confirm each ship.

**Mental model.** A PR that changes the mandate or merge-gate code, or carries
an operator-only spec, needs a human to ship it. Each such merge moves main,
so the next one goes stale: it needs a refresh from main, a new CI run and a
new independent review before `aida pr ship` accepts it. `aida pr ship-batch
2792 2798` does that waiting for you. For each PR, in the order given:

1. A merged PR is skipped. A closed, draft or conflicting PR stops the batch.
2. The branch is refreshed from main (GitHub's update-branch, pinned to the
   head it read) only when GitHub reports it behind, or when its green
   predates a CI-definition change on main (the check `aida pr ship` refuses).
3. It waits for CI on that exact head. Checks from an earlier head never count.
4. It queues the PR for review and waits for an independent approval recorded
   at that exact head, printing once a minute that a reviewer has to act. It
   never records a verdict, and an approval from an earlier head does not count.
5. It asks you to type the PR number. If the PR has a merge-hold, it then asks
   you to type `clear`, and clears it with `aida merge-hold clear`.
6. It ships with `aida pr ship`, every gate in force and no override.

**Options.** `--review-timeout` sets how long to wait for each approval
(default `60m`). `--dry-run` reads each PR and reports what the batch would
do, changing nothing. It does not run `git fetch`, so the stale-definition
check reads your local `origin/*` refs as they are; fetch first for a current
answer.

**Record.** The start, each PR's outcome and the stop are written to the
events feed; `aida history events --kind ship-batch-step` shows the run.

**Stopping.** Any failure stops the batch and ships nothing further: red CI,
CI or review timeout, a negative verdict, a head that keeps moving, an
unconfirmed prompt, end of input, or a refused ship gate. Run the same command
again to continue; merged PRs are skipped. The command first prints the order
and waits for `go`; it refuses duplicate PR numbers and more than 20 PRs.

**Who can run it.** Only a human at an interactive terminal, on a GitHub
project. Each batch, PR outcome and stop is logged to
`.aida/advisor-activity.jsonl`.
<!-- trace:STORY-1887 | ai:claude -->

### `aida pr emergency-land`

<!-- trace:STORY-2732 | ai:codex -->
`aida pr emergency-land N` is a GitHub/GitLab escape hatch for an explicitly
operator-requested urgent fix. It uses the same human-presence floor as `pr ship`: a human terminal or
an operator-attributed script-deputy job. Captured stdout is allowed. It refuses
headless, direct lane and implementer/reviewer sessions. The PR must be open,
non-draft, known mergeable and target the default branch. Defaults cap the diff
at 200 added/deleted lines and ten files; `--max-lines N` changes the line cap,
and `--allow-large` overrides both size limits.

The command saves protection under `.aida/emergency-land/`, lifts admin
enforcement only when originally enabled, and admin squash-merges using the PR
title. It restores enforcement on failure, interruption and panic, then compares
protection with the backup ignoring URL fields. A restoration failure or mismatch
exits nonzero and prints the exact recovery command. Check that command and the
backup immediately. An already disabled setting is left disabled.

`audit.jsonl` records the operator, PR/head/squash SHA, skipped required checks
and restoration result; title spec trailers receive an audit comment. The default
watch polls squash-commit CI for up to 30 minutes. Red CI prints a revert PR
recipe without reverting automatically. `--no-watch` skips the watch;
`--dry-run` prints the plan and validates preconditions without writes.
`/aida-emergency-fix` guides the operator-requested fix through one targeted check,
PR creation, operator-attributed emergency landing and a cause/fix record on the
spec. The skill submits the landing script with
`aida deputy shell submit --file F --wait` and checks the job exit code;
exit 75 means the job is still pending, not a successful landing. Claude,
Codex and Antigravity receive the skill through the shared template inventory.
<!-- trace:TASK-3788 | ai:codex -->
On GitLab, `N` is the MR IID. The backup contains the project's
`only_allow_merge_if_pipeline_succeeds`, `allow_merge_on_skipped_pipeline` and
`only_allow_merge_if_all_discussions_are_resolved` settings. Only the first
setting is temporarily disabled, and only when originally enabled.
The command uses `glab api` to PUT the MR merge endpoint with squash enabled,
auto-merge disabled, the reviewed head SHA and the MR title as its squash
message. This also handles MRs with auto-merge already armed behind running
or failed CI. The nullable skipped-pipeline setting is preserved and compared
without writing it. Approval rules
and protected-branch merge roles remain enforced; a merge refusal preserves
GitLab's reason after restoring the pipeline requirement. Restoration runs on
failure, interruption and panic, and all three saved settings are compared.
Incomplete or unknown diff/mergeability evidence refuses before writes.
The CI watch queries GitLab pipelines by the actual default-branch merge SHA
(falling back to the squash SHA for fast-forward merges), rather than
`glab ci status`'s current branch pipeline. On red CI, the suggested revert
reads the commit's parents and uses `git revert -m 1` for a merge commit,
or ordinary `git revert` for a single-parent commit. Pure-git projects refuse:
there is no forge-side protection to lift; push the fix normally.
