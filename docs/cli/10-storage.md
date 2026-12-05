# Chapter 10 — Storage & data

This is the chapter you can mostly *not read* and still use AIDA every day — which is the point. The store and the cache that hold every spec are designed to manage themselves: `init` creates them, ordinary `add`/`edit`/`list` keep them in sync, and `pull`/`push` move them with your code. The commands here are the **plumbing and the recovery kit** — the things you reach for when you want to *look at* the storage layer, or when something needs un-sticking. A healthy project rarely touches them by hand.

> Manual contract reminder: rationale, not flag tables. `aida <cmd> --help` is the source of truth for exact flags.

---

## Store compaction

Store sync and pull paths use bounded, best-effort `git gc --auto` and never
escalate based on pack count. The old `AIDA_STORE_GC_AGGRESSIVE_PACKS` setting
has been retired.

The project schedules `store-compaction` daily. The store operator enables
it from the primary checkout on the chosen host by adding this setting to
the machine-local `~/.aida/store-local.toml`, using the canonical checkout path.

```toml
[repo."/absolute/path/to/primary-checkout"]
scheduled_compaction = true
```

Run `aida store compact` for on-demand maintenance. Compaction skips when the
host repack lock is already held, lane occupancy exceeds the configured cap,
or Linux `MemAvailable` is below the default 4096 MiB floor. Scheduled resource
skips are recorded in `.aida/schedule.log`. Git runs at low CPU and I/O priority
with these defaults in the project's `.aida/config.toml`.

```toml
[store.gc]
window_memory_mib = 512
threads = 2
```

Both settings take positive integers. AIDA clamps project settings to fixed
host ceilings of 512 MiB of delta-search window memory per thread and two
packing threads. Lower positive Git settings for `pack.windowMemory` and
`pack.threads` take precedence. Host jobs can further reduce either clamped
limit or change the memory floor using the
[store GC environment variables](../environment-variables.md).

## The storage model: where your specs actually live

AIDA is **git-canonical by default**. The writer of record is an orphan branch called **`aida-store`** — a branch with no shared history with your code, holding **one YAML file per spec** under `objects/TYPE/000/SPEC-ID.yaml`. That file is the truth: every field, every relationship edge, and the spec's full transition `history:` array live inside it. The store lives on a branch (versioned, pushable, mergeable across machines) but checks out into a gitignored worktree at `.aida-store/`, so it's *alongside* your code without cluttering your working tree. When you `aida add` or `aida edit`, AIDA writes that YAML and commits it to the `aida-store` branch — git is the database.

The **rebuildable SQLite cache** at `.aida/cache.db` is a read projection of canonical store data. Canonical writes and projection updates have distinct failure and freshness behavior; a successful Git write is not an unconditional promise that every later cache-backed view is already current. Read operations can use the projection for summaries and search, with the freshness labels described below. Avoid deleting files as a first repair step; inspect cache/store state and use the documented maintenance command.

The cache tracks the canonical store revision. A revision mismatch means the view may need refresh; bounded ordinary reads can return labeled stale, deferred or writer-busy context. They do not promise that every read waits for a full rebuild or that a deferred label starts a background worker. Explicit cache operations and mutation/gate paths have stricter contracts. Inspect the [read-label contract](../../OVERVIEW.md#bounded-cache-reads) and `aida cache status` when freshness matters.

A cache rebuild recreates a projection from the available canonical store. It cannot recover unpublished history that is missing from that store, local grants, verdict artifacts or handoffs. History has its own index/maintenance behavior; use the documented reporting/history interfaces rather than assuming every history field is a cache table. On a fresh clone, available store history can be attached by a store-reading command; failures and unavailable context must be inspected.

What this means in practice: **a normal user needs almost none of the commands below.** The two you might genuinely reach for are `aida cache rebuild` (when the cache somehow drifts — rare) and `aida db reconcile-status` (when a merge's Done→Completed auto-bump missed). Everything else is for multi-repo workspaces, distributed-ID housekeeping on an enrolled HOME clone at merge-to-trunk, or auditing the store's integrity — operations the lifecycle normally performs for you.

> `aida fetch`/`pull`/`push`/`rebase` *also* move the store (it's the second of AIDA's two git legs), but they're the everyday sync verbs and live in **[Chapter 4 — Git & lifecycle](04-git-lifecycle.md)**. This chapter is the store's *direct* management surface; reach for Chapter 4 for routine syncing.

### The adoption plane

The `aida-store` branch can also carry an `adoption/` namespace: `adoption/settings.toml` with shared, non-executable project settings and guidance documents. Each worktree projects one pinned revision of it into the git-ignored `.aida/` (see [`aida adoption`](07-project-setup.md#aida-adoption)), so a project can adopt AIDA without tracked configuration on its code branches. Settings are read from Git objects at one commit, never from a checkout, so a branch that moves mid-read cannot mix two revisions. The plane must be an orphan: one that shares history with the product branch is refused. Executable settings are not accepted there; they keep coming from the trusted default-branch config. Publishing plane content is an ordinary store write and goes through the same outbound checks as any other store change.

### Concurrent object edits and pull failures

Store pulls resolve conflicting object YAML in process. For user-editable
scalars, one-sided edits survive and upstream wins when both sides changed
the same field to different values. Priority, archive, and deferral fields
each merge as a group with their associated metadata. The pull note names the
overridden fields.
The merge appends one `aida-pull-merge` history entry when it overrides any
local scalar, recording each field with its JSON-encoded local value as the
old value and its JSON-encoded upstream value as the new value.

Tags, relationships and dependencies use a three-way set merge that preserves
additions and honors removals. Existing comments and history are unioned by
ID and sorted by timestamp, and processing records are retained. Modify/delete
conflicts still refuse. Symmetric reconciliation keeps its existing policy;
hypothesis evidence checks and conflict-marker refusals remain in force.
<!-- trace:BUG-2680 | ai:codex -->

Pulls refuse pending tracked edits without autostashing; publication retries
also retain their stricter pending-change check. Review and commit or stash
pending changes before retrying. A failed pre-pickup or burndown pull stops the
operation. `--sync` also returns an error instead of continuing with a stale
local view. Local-only stores without an origin remote remain supported.
<!-- trace:BUG-2501 | ai:codex -->

### Store sync and pre-registration

Every store sync AIDA runs (the `aida pull` store leg, `aida db sync`, push-retry pulls, `aida remote reconcile` merges and fast-forwards, and the coordination refreshes behind claims and locks) checks [locked hypotheses](02-specs.md#pre-registering-a-hypothesis) on both sides before Git touches the store, and checks the result before reporting success. A clean Git merge is not enough on its own.

- **Compatible changes go through.** Edits to titles, tags, comments or other specs merge as usual, and an existing lock keeps its exact timestamp and hash. If both clones locked the same description independently, the earliest lock wins.
- **Conflicting evidence is refused before anything changes.** Examples: one clone changed a locked description, deleted or renamed a locked hypothesis, or wrote a different description just as the other recorded the first result. Your branch, index and files are left as they were. Fix the description in one clone, then sync again. There is no override flag.
- **A lock can be created by the sync itself.** If the first completed result exists only in the combined store (one clone added the link, the other completed the experiment), the sync writes the lock in an extra commit, `aida: lock hypothesis evidence after store sync`, on top of the merged history. Its timestamp is the latest change to the hypothesis or its result, not the time of the sync, so two clones that both write it make the same commit and sync with each other without a conflict.
- **A failure after Git finishes stops the sync without undoing it.** AIDA reports the commits it started from and the commit the store is at now, and pushes nothing. It never resets, force-pushes or stashes. Inspect the store history and repair it explicitly. `aida remote reconcile` follows the same rule: when the check stops it, reconcile skips its usual rollback, keeps any merges that already passed the check, and says where the store is.

The check covers syncs AIDA runs while it holds the store write lock. A raw `git merge` or `git rebase` in `.aida-store/`, or a clone running a binary older than this check, can still combine changed evidence. Readers that do not take the lock can briefly see Git's half-updated working tree. Unrelated store histories (no common commit) may join only while neither side holds hypothesis evidence.
<!-- trace:BUG-2162 | ai:claude -->

---

### `aida db backfill-completed-at`

Recover missing completion stamps from the latest Completed status-history entry.
Start with `aida db backfill-completed-at --dry-run` to review the candidate count
and every record whose date remains unknown. Without `--dry-run`, the command
writes recovered dates under the store writer lock; it preserves existing stamps
and is safe to repeat. Records with no completion history stay unknown rather
than using the date of a later comment or tag edit. This maintenance command
requires a git-backed store.
<!-- trace:BUG-2597 | ai:codex -->

### `aida db`

**One line** — direct management of the git-backed store: inspect it, sync it, and run the ID/integrity housekeeping the lifecycle usually automates.

**Mental model.** `aida db` is a *family* of subcommands operating on the `aida-store` branch beneath the spec-level commands. Picture two tiers: **inspection** (`path`, `info`, `status` — pure sight) and **maintenance** (`sync`, `merge-gate`, `reconcile-status`, `check`, `block`, plus the rare `workspace-init` / `retire-legacy-ids`). Most of the maintenance tier runs *for* you — `aida pull`/`push` call `sync`, the merge flow calls `merge-gate` — so reaching for them by hand means either you're scripting, or you're recovering from a miss.

**Reach for it when** — you want to *see* the store's state (`db status`, `db info`, `db path`), recover a stranded spec (`db reconcile-status`), or set up a multi-repo workspace (`db workspace-init`). The recovery and audit subcommands are the ones a regular user touches; the rest are plumbing.

**Don't reach for it when** — you just want to sync with origin in normal work: that's `aida pull` / `aida push` (Chapter 4), which wrap `db sync` *and* move the code leg too. Using `db sync` directly moves only the store leg — correct when you mean exactly that, a footgun when you forgot the code.

**Key subcommands (rationale only).**
- `path` / `info` / `status` — the **read** trio. `path` prints where the store worktree lives (useful for scripts and "where is this actually?"); `info` is store statistics; `status` shows pending changes, sync state, and conflicts — the "is my store clean?" check before a push.
- `sync` — the store-leg sync primitive (`--pull` before, `--push` after, `-m` to commit pending changes). You rarely call it directly because `aida pull`/`push` call it *and* handle the code leg; reach for it only when you deliberately want store-only.
- `merge-gate` — collapses a distributed node-aware id (`<spec-id>-001`) down to its agreed short form (`<spec-id>`) at merge-to-trunk. It runs automatically inside `aida pull` only on an enrolled HOME clone (the merge-gate step); call it by hand only when you've disabled the auto-gate or are reconciling IDs manually.
- `reconcile-status` — **the recovery tool you'll actually use.** Replays the Done→Completed auto-bump over a wider commit window than the `pull` that missed it. See its own entry below.
- `check` — store integrity audit (currently `--collisions`: two specs claiming the same short id). The recovery-side counterpart to the gate-time prevention.
- `audit-ids` — read-only audit of allocation claims (global ID ranges, node bindings, display IDs) across the store and any local refs you name, with a manual repair plan. Runs the check every store sync runs before it merges, and also reports conflicts already inside `HEAD` that a sync admits. See its own entry below.
- `migrate-related-edges` — a one-time repair for custom-typed edges whose spelling resolves to a standard relationship type (`related`, `depends-on`, `verified_by`, `replaced_by`, and similar), which graph traversals don't follow. Converts each to its standard type, or deletes it when an edge of that type to the same target already exists. See its own entry below.
- `migrate-defer-conditions` — preview legacy deferral text and tag conversion to typed conditions; write only with `--apply`. Original input is preserved in audit comments. See its own entry below.
- `block` — pre-allocates blocks of agreed IDs to a node so offline `trace:` comments can cite a final id. Distributed-multi-node housekeeping; single-machine projects never need it.
- `workspace-init` / `retire-legacy-ids` — the rare ones. `workspace-init` sets up multiple code repos sharing one store; `retire-legacy-ids` is a one-time migration collapsing old zero-padded ids onto their short agreed ids. Both are setup/migration events, not daily verbs.

**Gotchas.** `db sync` moves *only the store branch* — it is **not** a substitute for `aida push`/`pull`, which move both legs. Pushing your store but forgetting your code (or vice versa) is exactly the split that two-leg `pull`/`push` exist to prevent; don't reintroduce it by reaching for `db sync` out of habit. And the destructive-shaped maintenance verbs (`retire-legacy-ids`, `check --repair`, `migrate-related-edges`) take `--dry-run` for a reason — preview first.

**Chains with** — `db status` before a push; `db reconcile-status` after a merge whose auto-bump missed; `db merge-gate` is invoked by `aida pull`. For routine two-leg syncing, the wrappers in Chapter 4.

---

### `aida db audit-ids`

<!-- trace:BUG-2017 | ai:claude -->

**One line** — find every allocation claim two clones dispute, before (or after) a store sync refuses them, and get a manual repair plan.

**Mental model.** Every store sync AIDA runs checks allocation claims before it merges (see [Allocation claims at every store sync](#allocation-claims-at-every-store-sync)). `audit-ids` runs that check on demand, over commits you already have: `HEAD` joined with each `--against` ref and all their merge bases, exactly as a sync would. Each conflict found there is marked **sync refuses**. It also checks `HEAD`'s own tree against an empty baseline, which no sync does, so it reports conflicts a sync admits. Syncs refuse only newly introduced conflicts (claims that differ between the local tip, the incoming tip and their merge bases); conflicts already inside `HEAD` are admitted by syncs and surfaced only by `audit-ids`, marked **already in HEAD**. A dispute both checks find is reported once, as **sync refuses**. It reads committed trees only. It never fetches, never opens the store backend (so no load-time migration runs) and writes nothing.

It reports four kinds of conflict:

- **global ID ranges** that can dispense the same ID (overlapping ranges with different owners, or one block claimed independently on two sides);
- **node bindings**: one node id bound to different registrations, or registered independently on two sides;
- **display IDs** claimed by two different object UUIDs;
- **unissued** global display IDs above every recorded range and counter.

When joining `HEAD` with an `--against` ref, a claim both sides already shared at their merge base is not a new conflict and does not block the sync; it is still reported, as **already in HEAD**, if it conflicts inside `HEAD` itself. Without `--against` the audit cannot tell whether a conflict inside `HEAD` is new since the last sync, so name the incoming ref to see which ones a sync refuses. If a git read fails, a ref is missing, a size bound is exceeded or a registry row is malformed, the audit is **incomplete**. An incomplete audit is never a clean answer.

**Reach for it when** — a store sync refused with "allocation claims check refused this store sync", or before syncing a clone that allocated IDs offline. Name the incoming side explicitly, for example `aida db audit-ids --against origin/aida-store` after `aida fetch`.

**Key options (rationale only).**
- `--against <REF>` — also audit joining `HEAD` with this already-local commit or ref, as a sync would. Repeatable. Without it, only the conflicts already inside `HEAD`'s own tree are reported. `HEAD`'s own tree is always audited, with or without `--against`. A store with no commits yet holds no claims and audits clean; with `--against`, the incoming tree's own conflicts are reported as already in `HEAD`, since the first sync lands them there.
- `--json` — the same report as JSON: `status` (`clean`, `conflicts` when a sync refuses at least one, `conflicts_in_head` when every conflict is already inside `HEAD`, or `incomplete`), `counts` (per kind, per scope and per gap), `conflicts` (each with `scope`: `introduced` or `in_head`), `gaps` and `repair_plan`.

**Output.** Per-category counts, then each conflict as opaque references only: object UUID, path class (`objects`, `registry/blocks.yaml`, `registry/nodes.toml`, `registry/agreed_counters.toml`), row ordinal and commit. Node names, hosts, emails, filenames, display IDs and parser messages never appear. Exit code: 0 when complete and conflict-free; 1 when incomplete or when a sync refuses at least one conflict; 2 when every conflict is already inside `HEAD` and no audited sync refuses it.

**Repair is manual.** Nothing is renumbered or rewritten automatically. The plan it prints: on the authoritative clone claim a fresh global block disjoint from every recorded range; keep every object UUID and give each conflicting object a new display ID from that block, keeping the old one as an alias and recording the mapping for review; correct overlapping range rows or conflicting node registrations by hand; then re-run `audit-ids` with the same refs until it lists nothing a sync refuses, and retry the sync. Display IDs already claimed twice inside `HEAD` do not block a sync; `aida db check --collisions` lists their claimants (matching IDs case-insensitively, as the audit does) so you can keep one and renumber the others by hand.

**Chains with** — `aida fetch` → `aida db audit-ids --against origin/aida-store` → repair → re-audit → `aida pull`.

---

### `aida db reconcile-status`

**One line** — the recovery verb for specs stranded at **Done** when a merge's auto-bump should have moved them to **Completed**.

**Mental model.** When a PR merges, `aida pull` scans the commits *it just brought in* for `(SPEC-ID)` references and bumps each referenced Done spec to Completed. That scan is narrow by design — only the new commits. So the bump **silently misses** in two cases: the spec's YAML was unreadable at pull time, or the spec flipped to Done *after* its referencing commit had already landed on main (so no future pull will ever re-see that commit). `reconcile-status` is the **manual replay** of the same scan over a *wider* window, sweeping up whatever the pull-time scan couldn't see. It's idempotent — only Done specs flip — so an over-broad window is safe.

**Reach for it when** — a spec you know merged is still showing **Done**, not Completed. This is the canonical "the auto-bump missed" recovery. (Don't hand-set `--status completed`; re-run the bump so it's earned by the same logic, not asserted.)

**Don't reach for it when** — the spec legitimately *isn't* merged yet (it's still on a branch — that's Done-and-correct, not a miss); or the spec is already Completed (the replay is a no-op, but you're solving a non-problem).

**Key options (rationale only).**
- `--spec <SPEC-ID>` — limit the replay to the one spec you know is stuck. Much faster than the full scan when you've already identified the culprit.
- `--since <REF>` — bound the scan range to a SHA/tag/ref. Without it, the default window is the recent default-branch history — wide enough to catch most strands, safe because the bump is idempotent. Narrow it when you know roughly when the merge happened.
- `--dry-run` — preview which specs *would* flip without writing. The right first move; pairs with `--spec`/`--since` to confirm before applying.

**Gotchas.** It only flips specs that are currently **Done** and whose referencing commit is on the **default branch** — those guards are what make it safe to run broadly. If a spec stays Done after a reconcile, the cause is usually that no commit on the default branch actually carries its `(SPEC-ID)` trailer (check the merge's commit message), not that reconcile failed.

**When evidence is unavailable.** Before completing anything, the replay asks the forge whether an open PR still references each candidate. If that check cannot give an answer — `gh` is missing, exits with an error, or returns output that is not a valid list of PRs, or the configured forge (GitLab, an unrecognized provider) has no supported query — the command names the matched commit and the failed check, leaves the status unchanged, and **exits nonzero**, in `--dry-run` as well. Retry once forge access is restored. One unavailable check holds back the whole Done→Completed batch; the other candidates are reported as checked but deferred. Draft→Done landings and review-story completions are separate steps: if they ran, the error says so. A pure-git project has no PRs, so its check always succeeds. Other outcomes still exit 0: no referencing commit (the output names the scanned `branch@sha` and range), an open PR, a reopened spec, or a closure hold. A failure of the "Completed specs still referenced by an open PR" count in the sweep header is only a warning, because that count does not affect completion. A spec that was reopened, newly blocked, or lost its covered spec between the scan and the write is reported as changed and is not completed. A closure hold found by the scan is checked again before anything is written: if it no longer applies, nothing is written and the spec is reported as changed; otherwise the note names the blockers that hold it now. A review story whose merge is held by a blocker or an unmet closure criterion is reported as held, not completed, in both `--dry-run` and the real run. <!-- trace:TASK-1335 | ai:claude -->

**Chains with** — the natural follow-up to a merge where `aida pull`'s auto-bump didn't promote the spec. Verify with `aida show <ID>` afterward.

---

### `aida db migrate-related-edges`

<!-- doc-intent: TASK-1426 TASK-1488 -->

**One line** — repair old custom edges whose spelling now resolves to a standard relationship type, so the graph follows them.

**Mental model.** Earlier versions of the CLI stored several relationship spellings — `related`, `depends-on`, `verified_by`, `replaced_by`, and others — as *custom* edges named after the literal spelling typed in. Graph traversals only follow standard edge types, so those links were invisible to `aida graph` even though `rel list` showed them. `rel add`/`rel remove` now resolve every one of those spellings to its standard type up front, and this command repairs the edges written before that resolution existed. It recognizes any custom spelling that the shared relationship-type parser resolves to a standard type, and treats each source/target/type triple on its own:

- **no edge of that standard type to that target yet** — the custom edge is converted to the standard type in place, keeping who created it and when;
- **an edge of that standard type to that target already exists** — the custom edge is deleted instead, because converting it would create a duplicate.

Every other custom edge type — for example `implements`, `implemented-by`, or a `sprint_*` label — is left alone, because none of those spellings resolve to a standard type. No reciprocal edge is added on the target side even for a paired type like `parent`/`child` or `supersedes`/`superseded_by`: the legacy edge was one-directional data, and this command repairs its type, not its topology. Add the reciprocal explicitly afterward with `aida rel add --type child` (or `-b`) if you want the canonical bidirectional pair.

**Reach for it when** — `rel list` shows a custom edge whose name looks like a standard relationship (`related`, `depends-on`, `verified_by`, `replaced_by`, and similar), or `aida graph` misses links you know you added.

**Don't reach for it when** — you want to change a single edge. Use `aida rel remove` and `aida rel add` for that.

**Key options (rationale only).**
- `--dry-run` — prints the counts and the action for every edge on every spec, and writes nothing. Run it first.
- `--json` — the same report as JSON, for scripts.

**Gotchas.** Each changed spec gets its own store commit; the store is never rewritten wholesale. The command checks the planned result before it writes anything, and it refuses to run if a spec it would change still ends up holding two edges of the same type to one target. It re-reads each spec after writing and checks it again. The plan is measured from the store on every run, so a second run after a successful one finds nothing to do.

**Chains with** — `aida db migrate-related-edges --dry-run` → review → `aida db migrate-related-edges` → `aida push` to publish the store commits.

---

### `aida db migrate-defer-conditions`

<!-- doc-intent: STORY-2402 -->

Convert legacy deferral text and `deferred:<x>` tags into typed revisit conditions.
The default invocation is a dry run; use `--apply` to write, and `--json` for a
structured report. The command runs only against a git-backed store.

Simple spec completion, shipping, landing or merging phrases (including past
tense) become spec-completion conditions; an ID followed by a recognized status
(such as `<ID> approved`) becomes a condition for that status. `#N merges`
becomes a PR-merged condition; versions become release thresholds; ISO dates
become date conditions. Inferred spec IDs (`<spec-id>`) must have numeric segments
and resolve unambiguously in the strict store snapshot; absent
or ambiguous targets fall back to manual review. Compound, conflicting or unknown
text becomes
`manual:<owner>`, falling back to `manual:operator` when the owner is empty
or cannot be expressed as a single token. Malformed typed input is identified
separately in the report and also falls back to manual review.

Valid typed conditions stay intact. Legacy tags are removed after recording
their exact originals, together with the original trigger, in an
`[aida:defer-migration]` comment. Tag-only deferrals gain the deferred flag;
missing timestamps on any migrated deferral use the spec's previous modification
time. Non-deferred rows with no legacy tags are skipped, including leftover prose.
Existing
deferral timestamps, reasons, holds and lifecycle statuses are preserved.
The migration never evaluates conditions or resurfaces work itself.

Each row is re-read and re-planned under the store writer lock, then written
individually. A successful re-apply changes nothing. Preview the report before
applying: inferred conditions can become eligible for the hourly resurfacing job.
Manual conditions older than the configured manual-age threshold (14 days by
default) route to `aida human` on the next hourly run, so migrating old deferrals
can add many human-queue entries at once. The report counts resulting active
manual conditions already past the default 14-day threshold, using the timestamp
that apply will preserve or backfill. A custom hourly-job threshold may differ.

```bash
aida db migrate-defer-conditions
aida db migrate-defer-conditions --apply
```

---

### `aida cache`

**One line** — view and rebuild the SQLite read-cache that makes `list`/`search` instant.

**Mental model.** The cache (`.aida/cache.db`) is a **derived, disposable** index over the git store — never a source of truth. The honest operations on a derived projection are to **look at its state** (`status`), **bring it current** (`refresh`), **cross-check it row by row** (`verify`), and **throw it away and recompute** (`rebuild`). You never *edit* the cache; writes flow through the spec commands and the cache updates itself write-through.

**Reach for it when** — you suspect the cache drifted from the store (a `list` that disagrees with `show`, or after a manual poke at the `.aida-store/` worktree): `cache status` to confirm, `cache rebuild` to fix. Read paths check store revisions within a bounded budget and may return stale/deferred/busy context. Those labels do not promise a synchronous rebuild or background progress. Use explicit cache maintenance when a strict rebuild is needed.

**Don't reach for it when** — `list`/`search` are simply *empty* and you assume the cache is broken. Empty results are far more often a *filter* (a role scope, an archive flag, the wrong `$USER` for the queue) than a stale cache. Diagnose the query before rebuilding.

**Key subcommands (rationale only).**
- `status` — shows the cache's recorded HEAD vs the store's actual HEAD, the requirement count, last build time, the refresh lock, and any pending background-refresh request (including when its worker has been failing and background refresh has stood down). The diagnostic: a HEAD mismatch that *isn't* auto-clearing is the signal to rebuild.
- `refresh` — brings the cache current now, and clears a pending background-refresh request. When a read finds the cache stale and cannot refresh it cheaply, it files that request and hands the work to a detached background worker (a scheduled `cache refresh --if-requested` tick retries one that died); `refresh` is the direct, foreground form of the same operation — the recovery verb when `status` reports background refresh has stood down after repeated worker failures.
- `refresh --history --if-behind` — the maintenance form for an existing history index. It runs inline with a 30-second chunk budget and only the index lock; a missing, disabled, current, or busy index is a successful no-op, and so is a checkout that is behind the shared index or whose indexed tip is live on another checkout. A verified replaced store root or rewritten history resets the index automatically and rebuilds within the same budget; later ticks continue unfinished backfill. `--if-behind` is only a marker for the scheduled job: `--history` alone runs the same tick. It never creates the index or spawns after a store commit. The scaffold schedules `history-index-tick` every 15 minutes. Use `cache rebuild --history` once to build the index; large gaps may need more than one tick. The scheduler records its own ledger after the job, so that later bookkeeping commit can leave a small gap for the existing bounded flow catch-up.

- `rebuild` — drops and recomputes the whole cache from the git store, then checkpoints and truncates its WAL (active readers may require a retry). Normal refreshes also attempt truncation when the WAL exceeds 16 MiB. The repair. It's cheap and side-effect-free (the store is untouched), so it's the safe thing to try when the cache is the suspect.
- `rebuild --history` — rebuilds the separate **history index** instead (`.aida/history-v<N>-<M>.db`), the derived copy of store events that makes `aida history`, `aida history events` and the MCP history tool fast. The default `aida history` status flow is served from this index alone. It catches up a small gap inline (up to 16 commits); when the index can't answer, the command shows the per-spec digest with a note naming the fix: `aida history events --limit 1` when the index is far behind the store; that refresh first and this rebuild as the all-at-once alternative when the index is not built yet or not filled in this far back; no rebuild when this checkout's store is behind an index another checkout moved on; this rebuild otherwise. Bare `aida history` catches up only gaps of up to 16 commits. `aida history events` and single-spec views do the full catch-up and fill the index in, newest history first and a little per query. Every view falls back to reading git directly whenever the index can't prove it holds the whole answer, so you only need this to build it all at once. Plain `rebuild` leaves it alone; `status` reports both, with a History section showing how far back the index reaches and whether it matches the store HEAD.
- `verify` — compares the cache with the store row by row, and first runs a full SQLite integrity check (including the search index). A corrupt cache is reported as corruption with the fix, `aida cache rebuild`, rather than as a raw SQLite error. A cache that is only locked by another aida process is not corrupt and is never reported as such.

**Obsolete files.** Doctor reports superseded history databases and sidecars, plus `cache.db.malformed-*` backups whose modification time is older than 14 days. Inspect with `aida doctor cache-retention` and remove with `aida doctor cache-retention --fix`. General healing does not delete these files. Cleanup preserves current and newer history versions, symlinks, recent backups, and indexes whose lock is held; permanent lock files remain.
<!-- trace:BUG-2598 | ai:codex -->

**Corrupt cache.** `rebuild` does not need the old `cache.db` to be readable. If it is damaged (malformed, not a database, or a broken search index), `rebuild` takes the cache refresh lock (`.aida/cache.db.refresh.lock`), re-checks the file, moves `cache.db` and its `-wal`/`-shm` files aside to `.aida/cache.db.corrupt-<UTC time>-<pid>` (same suffixes), prints where they went, and rebuilds from the git store. A read command that finds a malformed or not-a-database `cache.db` when opening it moves the files aside and starts a fresh cache automatically, if it can get the lock. Otherwise, and always for a broken search index, a read moves nothing and prints a one-line `Fix: aida cache rebuild` with the original SQLite error underneath. `aida cache verify --fix` also rebuilds a corrupt cache this way. Only the newest two quarantined sets are kept; older ones are deleted. If another aida process is refreshing the cache, `rebuild` waits briefly and then asks you to retry rather than moving the cache out from under it.

**Gotchas.** Rebuilding the cache **cannot lose data** — the store is canonical and the cache is regenerated from it — so it's a no-risk operation, unlike most "rebuild the database" commands. But it also *fixes nothing in the store itself*: if a spec is wrong in the YAML, rebuilding the cache faithfully re-projects the wrong value. The cache is only ever as right as the store it mirrors. (Also: `cache` is git-canonical-mode only; legacy centralized projects have no cache to rebuild.)

**Chains with** — `cache status` to diagnose, `cache rebuild` to fix; both sit *beneath* `list`/`search`/`findings`, which read the cache without you thinking about it.

---

### `aida export`

**One line** — dump requirements out to a file (a tree, a flat JSON, or an ID mapping).

**Mental model.** `export` is the **read-only egress** from the store — it serializes specs into a shareable artifact without changing anything. Its headline use is the **tree export**: pick a root spec with `--id` and it emits that spec *and all its descendants* as a JSON tree you can carry to another project and `import`. The other formats (`mapping`, `json`) are flatter dumps for tooling and ID cross-reference.

**Reach for it when** — you want to share a requirement hierarchy between projects (export a `FOLDER`/`EPIC` subtree here, import it there), feed specs to an external tool, or snapshot the graph in a portable form.

**Don't reach for it when** — you want the *canonical backup* of your specs: that's already the `aida-store` branch (push it). `export` is for *moving* or *reshaping* data, not for safekeeping — the git store is the durable copy.

**Key options (rationale only).**
- `--id <ID>` — the pivot for **tree** export: exports this spec and everything beneath it. Without it, a tree export has no root to walk from; this is what makes export → import a subtree-transplant tool.
- `--export-format <FORMAT>` (`-f`) — `tree` for the export/import round-trip, `json`/`mapping` for flatter tooling/ID-reference consumption. Pick `tree` whenever the destination is another AIDA project.
- `--output <OUTPUT>` — write to a file instead of stdout. Pipe-friendly either way; use a file when the consumer is `aida import`.

**Chains with** — the egress half of the cross-project transplant: `aida export --export-format tree --id <ID> -o file.json` here, then `aida import file.json` there.

---

### `aida import`

**One line** — pull a previously-exported requirement tree into this project.

**Mental model.** `import` is the **ingress** counterpart to `export`'s tree format: it reads a tree JSON and grafts those specs into the current store, optionally hanging the whole subtree under a `--parent` you name. The interesting decision is **what to do when an incoming spec collides** with one you already have — that's the `--on-conflict` strategy, and it's the difference between a clean graft and a silent clobber.

**Reach for it when** — you have a tree JSON (from `aida export`, a shared template, another project) and want its specs in *this* graph — seeding a new project from a template hierarchy, or copying a feature's spec subtree between repos.

**Don't reach for it when** — you want to sync with collaborators on the *same* project: that's `aida pull` (the store branch), not import/export. `import` is for moving specs *between distinct graphs*, not for keeping one graph in sync across machines.

**Key options (rationale only).**
- `--parent <ID>` — attach the imported tree *under* an existing spec, so it slots into your hierarchy instead of landing rootless. The grafting point; choose it deliberately.
- `--on-conflict <skip|rename|replace>` — the collision policy, and the option to get right. `skip` (default) leaves your existing spec untouched — the safe default; `rename` keeps both (incoming gets a fresh id); `replace` overwrites yours with the incoming version — the destructive one, use only when you mean it.

**Gotchas.** The default `skip` is conservative on purpose — an import won't silently overwrite work you already have. If an import seems to "do nothing," it likely *skipped* colliding specs; check whether you wanted `rename` (keep both) before reaching for the destructive `replace`.

**Chains with** — the ingress half of the transplant pattern with `aida export`; often run right after `aida init` to seed a fresh project from a template tree.

---

## Where to go next

You've seen the floor the whole system stands on — the git-canonical store and its self-managing cache — plus the recovery kit for the rare day it needs a hand. Where to go from here:
- **[Chapter 4 — Git & lifecycle](04-git-lifecycle.md)**: the everyday two-leg sync verbs (`fetch`/`pull`/`push`/`rebase`) that move this store *with* your code — and where the Done→Completed auto-bump (that `db reconcile-status` recovers) actually happens.
- **[Chapter 1 — Getting started](01-getting-started.md)**: `aida init`, which creates the store, cache, and worktree described here in the first place.
- **[Chapter 7 — Project setup](07-project-setup.md)**: `node` identity, remotes, and the rest of the per-clone setup the distributed store relies on.

### Short agreed IDs on one hub (the usual case)

<!-- trace:STORY-B6B1278890774EF993D2EBC327862470-164.acdcccc2 | ai:claude -->

Most projects sync their store through **one hub**: a single git server such as
GitHub, GitLab or a bare repository. A store mirror counts as the same hub. On
one hub, `git push` already orders every block claim, because the push is a
compare-and-swap on the hub's `aida-store` ref. No root clone and no enrollment
are needed.

Declare the hub in the tracked `.aida/config.toml`, commit it and push it to the
shared default branch:

```toml
[store.hubs]
github = { urls = ["https://github.com/acme/app.git", "git@github.com:acme/app.git"] }
```

A hub is identified by URL, because remote names are local to each clone. URLs
are compared without scheme, user, port or `.git`, so ssh and https forms of one
server count as one hub. The declaration takes effect only once it is on the
shared default branch, as the clone's remote-tracking copy records it (the
default branch's upstream, else `origin/<default>`). A declaration committed
only on a local branch does not count. If two clones each assumed their own
`origin` was the hub, or each committed a different hub locally, they could
mint on two different refs. Remotes listed in `[store.sync]
mirror_remotes` are never hubs. A remote that is both a mirror and a declared hub
is a config error, reported by `aida node show` and `aida doctor check
allocation`.

With exactly one hub declared and no root enrolled:

- Any clone with a remote that reaches the hub can run `aida db block claim`.
  The claim is pushed to that remote by compare-and-swap. If another clone
  claimed first, the push is rejected, and the claim is pulled, recomputed and
  retried. Every block is stamped with the pool `hub:<hub>:<TYPE>`. This pool is
  implicit: it is never written to `registry/pools.yaml`.
- `aida add` mints the agreed ID from the clone's block, beside its local ID.
- Specs filed before the clone held a block keep their node-local IDs. The
  agreed-ID backfill (`aida doctor --fix agreed-ids`) does not hold a hub claim
  back: a hub claim starts above the highest number any spec, block or counter
  of its type already holds.
- A block is spendable only while the identical claim is on the hub's store ref,
  as recorded by the clone's remote-tracking copy. A claim committed locally but
  never pushed, or one that only appears in an imported store, is not
  spendable. This holds for an authoritative (legacy root) clone too. `aida add` issues a node-local ID instead and says why.
- A remote reaches the hub only when every URL it fetches from and every URL
  it pushes to is one of the hub's URLs, and this clone's store push policy
  does not redirect or refuse store pushes to it. A push advances the
  remote-tracking ref whichever server accepted it, so a remote whose
  `pushurl` points elsewhere would make an off-hub claim look like it is on
  the hub.
- A clone with no remote that reaches the hub cannot claim. The refusal names
  the hub's URLs and why each remote that names one of them does not count.
- `aida node show` prints the mode, for example `Mode: single-hub (hub github →
  this clone reaches it as origin)`, followed by the hubs and mirrors.

With no hub declared, only an authoritative clone (below) claims blocks, as
before. Every other clone issues node-local IDs.

**More than one hub** means the store is pushed independently to separate git
servers, typically an air-gapped network with its own internal server. Claims
pushed to different hubs move different refs, so nothing orders them. That
case needs a root (next section). If a second non-mirror hub is declared with no
root enrolled, every claim is refused and the refusal names `aida node
enroll-root`. Blocks a clone already holds keep dispensing. Run `aida node
enroll-root --dry-run`, then `aida node enroll-root`, on the primary clone. Each
implicit `hub:` pool in use becomes a real root pool with the same id, so every
existing block and agreed ID stays valid and nothing is renumbered. A promoted
pool is homed on the hub, not on a remote name: every clone's existing block in
it stays spendable through whichever of its remotes reaches that hub, whatever
the remote is called. Then add the second hub with `aida node hub add`
(next section).

#### Adding a second hub: `aida node hub add`

<!-- trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude -->

Order: enroll the root first, then add the hub. On the root clone:

```bash
aida node hub add gitlab --url git@gitlab.example.com:team/project.git [--size 1000]
```

- It refuses on a store with no enrolled root and names `aida node
  enroll-root`. It also refuses on any clone other than the root.
- It declares the hub under `[store.hubs]` in `.aida/config.toml`. Commit that
  and push it to the default branch on every hub: a hub counts only once its
  declaration is there.
- The root grants the new hub one pool per ID type in use, `--size` IDs each
  (1000 by default). Each pool is `hub:<name>:<TYPE>`, a child of the root's
  pool for the type, homed on the new hub. It is carved from the root pool's
  free space above every number already issued for the type (every spec, block,
  counter and earlier grant), so no ID issued before the grant can appear in it.
  The grant goes into `registry/pools.yaml` and is pushed by compare-and-swap
  to the root's own hub, which orders it against that hub's claims.
- After a grant, the root's own claims and the agreed-ID backfill number above
  every granted pool.
- Re-running it is safe: a hub keeps its URLs and gets no second pool for a
  type. Adding the hub the root itself pushes to (its `origin`) only declares
  it.

The grant reaches the new hub by an ordinary store push or a bundle. On each
clone of the new hub, run `aida node upstream <remote>`, naming the remote that
reaches the new hub, then `aida db block claim --type <TYPE>`. The claim is
carved from the hub's pool and pushed to that hub only. `aida add` then mints
agreed IDs from it, and later refills claim from the same pool. When the pool
runs out, claims are refused; growing a hub's pool is not available yet. A clone whose
upstream reaches a hub with no grant is told to ask the root for one.

#### Across an air gap: grants and claims by git bundle

<!-- trace:STORY-B6B1278890774EF993D2EBC327862470-329 | ai:claude -->

A hub on an isolated network never needs to reach the outside hub. The
supported workflow is a **direct grant from the root to that hub**, carried
both ways by `git bundle`:

```bash
# Outside, on the root clone, after `aida node hub add inside --url <inside-url>`
# and pushing the declaration and the store:
git bundle create grant.bundle main aida-store

# Inside, into the inside hub's bare repository:
git --git-dir inside.git fetch grant.bundle \
  refs/heads/main:refs/heads/main refs/heads/aida-store:refs/heads/aida-store
```

Clones of the inside hub then run `aida node upstream origin` and claim as
above. The inside hub orders their claims: when two clones claim at once, one
push is rejected and that clone retries into a disjoint range. When the inside
pool is spent, further claims are refused, but `aida add` does not stop: each
block keeps dispensing to its last ID, and after that the clone issues
node-local IDs and says why.

To bring the work out, bundle the inside store and reconcile it on the root:

```bash
# Inside:
git --git-dir inside.git bundle create return.bundle aida-store
# Outside, on the root clone:
git remote add arrival return.bundle
aida remote push-hubs origin        # read the bundle, never push to it
aida remote reconcile --execute --yes
```

Reconcile unions the inside claims with claims the root made meanwhile. A
returned claim that overlaps another refuses the reconcile, and the store, its
refs and the hubs are left as they were. A clone can also take the bundle as an
ordinary `aida db sync --pull` source.

Only this one level is supported. A hub cannot grant part of its pool to
another hub or team (recursive delegation), and an exhausted hub pool cannot
be topped up (replenishment); neither is available. A stale or forged block
that appears only in carried-in history is still never spendable: the claim
must be on the inside hub's own store ref.

<!-- Proved by aida-cli/tests/story_164_single_hub.rs
a_claim_only_in_an_imported_store_is_never_spendable (a hub-stamped claim
merged in from a store that is not the hub is refused; add falls back to a
node-local ID) and a_claim_not_on_the_hub_ref_is_never_spendable.
trace:STORY-B6B1278890774EF993D2EBC327862470-329 | ai:claude -->

### Clone-local allocation authority

<!-- trace:BUG-2017 | ai:codex -->

On a single-hub store (above), push permission on the hub is the authority and
no clone-local setting is needed. This section covers the other two cases: a
store that declares no hub, and a store with an enrolled root.

There, global allocation requires an explicit local setting in the clone's
common Git directory, shared by its linked worktrees. `aida-allocation.toml`
version 1 holds an `authoritative` boolean. Version 2 holds a role and an
upstream (see
[Block delegation](#block-delegation-for-more-than-one-hub-root-upstream-and-lineage)),
and only the root is authoritative. Missing means non-authoritative; malformed
or unsafe files refuse allocation. A normal Git clone does not inherit this
file. Store contents, cached blocks, transport enrollment, forge URLs, user
preferences and environment variables do not grant authority.

`aida node team --format json` includes the
allocation scope and its clone-local source. Human output shows the same mode.
Inspection does not enroll or change a clone. The allocation guard is also
applied in core backend, bulk/import, repair, block persistence and canonical
promotion entry points.

On a store with no hub or with a root, a non-authoritative clone uses its
existing explicit node binding and persistent node-local dispenser, except for
blocks delegated to it through its upstream. New IDs have the existing
`<TYPE>-<node>-<n>` form; imported canonical IDs remain readable and editable by
UUID. Explicit global IDs, new global aliases, block claims, and `blocks-only`
allocation refuse. Other tracked block policies are effectively
node-aware-only on that clone. Missing/broken bindings or dispensers refuse
without internal-global-counter fallback.

A clone's node binding is a pseudonymous UUID with no host, user, email or path
field, and canonical promotion from a WORK clone to HOME keeps every UUID and old
ID as an alias. The operator enrolls HOME explicitly; nothing enrolls a clone
automatically. Do not create an authority setting merely to make an unproven
global allocation succeed. The writer checklist is in the
[allocation inventory](../plans/2026-10-24-bug-2017-allocation-writer-inventory.md).

#### Block delegation for more than one hub: root, upstream and lineage

<!-- trace:STORY-B6B1278890774EF993D2EBC327862470-095 | ai:claude -->

When the store has more than one hub, ID blocks are handed down a tree. Exactly one node per store is the **root**: it
owns the unallocated ID space. Every other clone declares one **upstream**, a
git remote it takes blocks from. The clone-local setting is now version 2:
`version = 2`, `role = "root"` or `"node"`, and for a node an optional
`upstream = "<remote>"`. A version 1 file with `authoritative = true` still
reads as the root.

- `aida node enroll-root [--dry-run]` makes this clone the root. Run it once, on
  the primary clone. It records the root in the store's `registry/root.yaml`
  (with an epoch that changes when the role is handed over) and marks the clone.
  It refuses when another node already holds the role. Re-running it on the root
  changes nothing.
- `aida node upstream [<remote>] [--clear]` shows, sets or clears the upstream.
  The root has none. A remote listed in `[store.sync] mirror_remotes` is
  refused, because a mirror copies records and never grants blocks.
- `aida node show` reports the clone's role, upstream and the store's root. It
  lists every pool with its free space, this node's blocks with whether each one
  is spendable (and if not, why), and any lineage conflict.

Lineage lives in `registry/pools.yaml`. Each pool is an append-only grant of one
type's range to a holder: `pool_id`, `type_prefix`, range, `parent_pool_id`
(empty only for a root pool), `holder_node`, and `home_ref`, the one remote ref
where claims against that pool are pushed. A block records the `pool_id` it was
carved from. Free space is derived (the parent's range minus its children) and
never stored, so stores merged from two hubs union cleanly. Overlapping
children, a child outside its parent, a type mismatch, an unknown parent, a
cycle, or a root pool not held by the root are listed as conflicts and never
resolved automatically. A clone may spend a block only when the block is bound
to its node and the block's pool chain reaches a root pool held by the root.
Off the root, the block's pool must also be homed on the declared upstream,
and the identical claim must be recorded on that pool's home ref (this clone's
remote-tracking copy, so a ref fetched from a bundle counts). The home is read
as a literal `<remote>/<branch>` name from exactly
`refs/remotes/<remote>/<branch>`: a home with revision syntax such as `~`, `^`,
`@{` or `:`, or one with no such ref, records no claims, so its blocks refuse.
A hub pool's claim
must be on its hub's store ref. Only that immediate parent pool's home is
checked for now; the home refs of pools further up the chain are not yet
matched against the upstream's own upstream. A claim that was never pushed to
its home, or that merely appears in an imported store, is never spendable. An
ID already dispensed from a block stays admitted when it is saved, including
the block's final ID. `aida add` holds the store write lock from the
dispense through the object's save, so no other writer dispenses in between,
and an ID whose save is refused is returned to the block before the lock is
released; the next add issues it again.

When blocks are configured but this clone cannot use one, `aida add` issues a
node-local ID and prints the reason once per session: no upstream, no block
from the upstream yet, no lineage, or an exhausted block. Each distinct reason
prints once; a new session prints them again. Claiming blocks from the
upstream (planned to run during `aida push` and on request), promoting a node's
own node-local IDs into a block, migrating existing blocks, and handing the
root role over are not available yet.

#### Allocation claims at every store sync

<!-- trace:BUG-2017 | ai:claude -->

Before any store sync AIDA runs merges, rebases or fast-forwards (the same syncs
listed under [Store sync and pre-registration](#store-sync-and-pre-registration),
including no-op and fast-forward exits), it reads the allocation claims of the
local tip, every incoming tip and all their merge bases, and refuses if any two
claims conflict or if it cannot read every claim. A refusal changes nothing:
counters, oplog, refs and `HEAD` stay as they were and nothing is pushed or reset.
There is no override flag. Use [`aida db audit-ids`](#aida-db-audit-ids) to see
the full report and the manual repair plan.
