# Chapter 1 — Getting started & the daily drivers

A command reference for agents and operators: initialize the project, then capture, inspect and update its graph. People can begin with the [conversational getting-started guide](../getting-started.md); they do not need to memorize these mutation commands.

> Reminder on the manual's contract: this chapter explains *when and why*. For the exact flag list and defaults, `aida <command> --help` is the source of truth — we don't copy it here (that's how reference docs rot). We cover only the options whose *rationale* isn't obvious from their name.

---

### `aida init`

**One line** — turns a git repo into an AIDA project.

**Mental model.** `init` establishes the default git-canonical store and rebuildable cache, then scaffolds selected agent profiles according to the chosen footprint. CLI-capable agents use the CLI by default; MCP registration is explicit opt-in with `--with-mcp`. First-machine setup can offer role and permission-posture configuration at a terminal. Adopted projects project their existing adoption plane instead of writing ordinary product scaffolding; see the [operator guide](../operator-setup.md).

**Reach for it when** — you're starting AIDA in a repo for the first time, *after* `git init` (AIDA's store needs a git repo to live in).

From a workspace containing multiple projects, run `aida init my-project --git-init` to create a new project subdirectory and initialize there. The positional directory bootstrap creates the directory if absent, initializes its own Git repository and first commit, and runs AIDA setup inside it; it also accepts an existing empty directory. The workspace parent and neighboring projects are left alone. The positional bootstrap already implies Git initialization; `--git-init` also supports initialization in place when no directory is supplied. <!-- trace:STORY-2700 | ai:codex -->

**Don't reach for it when** — you only want to inspect existing state or refresh installed template packs. Use the relevant read command or documented `--refresh` workflow. Before running setup in an existing clone, inspect its attachment and adoption mode; `--force` can overwrite files. The deprecated `--centralized` path is for legacy SQLite-canonical projects, not the default route.

**Key options (rationale only).**
- `--sibling` — use a separate store repository; useful for multi-repository workspaces or an independently managed store.
- `--attach` / `--store-path` — join an existing sibling store at the intended path without reseeding its contents.
- `--agent` — explicitly choose supported profiles (Claude, Codex, Antigravity, combinations or all); omitted selection uses PATH detection. `both` means Claude and Codex, not every vendor.
- `--with-mcp` — explicitly scaffold MCP registrations for selected supported profiles.
- `--footprint` — choose full, minimal or memory-lane adoption; the separate `--minimal` demonstration flag is a different workflow.
- `--name` — set the project display name; defaults to the directory basename.
- `--with-memories` — opt into the starter memory pack.
- `--no-skills` / `--no-hooks` / `--no-roles` / `--no-agent-config` — skip the documented setup categories. Inspect help for the exact footprint interaction.

**Gotchas.** Non-interactive init does not prompt for first-machine permission posture. Inspect `aida config permissions show` afterward rather than assuming a prompt was answered. Initialization refuses a parent directory containing unmanaged nested repositories unless `--force` is explicit. Re-initializing an existing project also refuses without `--force`; overwriting a populated store has an additional confirmation guard. Use deliberate store attachment when joining existing history.

**Outside a project.** Run from a directory that isn't inside an AIDA project, `add`, `list`, `edit` and the other store commands refuse with setup guidance instead of guessing a store. A legacy `default_project` entry in the old project registry (`~/.aida.config` / `~/.requirements.config`) is no longer used implicitly, because it could point at an unrelated project. To target a store on purpose, pass `--file <path>` or `-p <project>`, or set `AIDA_STORE` or `REQ_DB_NAME`.

**Chains with** — followed by `aida add` (your first spec) and, if the repo has no remote, an offer to wire one. Once a day later, `aida doctor` checks the init stayed healthy.

---

### `aida add`

**One line** — captures an idea as a spec.

**Mental model.** `add` is *capture*, not *commitment*. A fresh spec lands as **Draft** by default — written down, not blessed. The cost of capturing is near-zero and the value is high (a thought you didn't file is a thought you lost), so the right discipline is **capture freely**; the gate that decides whether it gets built comes later (approval), not here. The newcomer form is just `aida add "Some title"`; the full form adds type, description, links.

**Reach for it when** — *any* time an idea, bug, or task surfaces and isn't already a spec. Mid-conversation, mid-debugging, mid-review. The bar for filing is low on purpose.

**Don't reach for it when** — the work is already a spec (search first if unsure — `aida search`); or you're tempted to *pre-approve* your own captures by passing `--status approved`. That's allowed but it's the front gate, and on a multi-person/multi-agent project approval is authority-gated — a non-advisor capture should stay Draft and let the disposing seat approve it. Self-blessing every capture defeats the gate that is AIDA's whole point.

**Key options (rationale only).**
- `--type` — the single most consequential field. `task` is the catch-all for chores/docs/tooling; `bug` records a defect; `epic`/`story` for agile hierarchy; the ADR family (`decision`/`principle`/`constraint`/`vision`/`term`) drives the docs projection. Picking the right type is what makes the graph queryable later.
- `--parent` / `--blocked-by` (alias `--depends-on`) — wire the spec into the graph *at creation* rather than with a follow-up `rel add`. Cheap to do now, easy to forget later.
- `--description-from-file` / `--description-stdin` — for descriptions too long or too structured to fit on a command line (acceptance criteria, code blocks). Prefer these over wrestling shell quoting.
- `--status approved` — see "don't reach for it when." Legitimate when *you are* the disposing authority and this capture is genuinely blessed.
- `--prefix` — override the ID prefix (e.g. `SEC`, `PERF`). Rarely needed; the type-derived prefix is usually right.

**Gotchas.** The positional title and `--title` both exist; if you pass both, `--title` wins. Tags are comma-separated, and a tag may not contain whitespace — `--tags "a b"` is refused with the comma form it meant, because a space-separated value would be stored as one tag that *renders identically* to the two it looks like. If you mean to *add* a tag to an existing spec later, that's `edit --add-tag`, not `edit --tags` (which *replaces*).

**Chains with** — the returned SPEC-ID is what you then `trace:` in code, reference in a commit `(SPEC-ID)` trailer, and feed to `edit` / `queue add` / `show`. **File the spec first, then write the trace** — guessing the next ID is off-by-one.

---

### `aida list` (alias `aida ls`)

**One line** — the everyday "what's in the graph" view.

**Mental model.** `list` is a **lens** — pure sight, no state change — over the *cache*, so it's instant even on a large store. By default it shows the *open, non-archived, non-meta* set: the work that's actually live. Everything else (`--archived`, `--all`, `--include-meta`) is an explicit opt-in to widen the view.

**Reach for it when** — you want the current picture, or a filtered slice of it (`aida list approved`, `aida list --type bug`, `aida list --parent <epic-id>`). The positional status shortcut (`aida list open`) is the fast path.

**Don't reach for it when** — you want to know *why* a specific spec is in some state (that's `aida show` / `aida why`), or you want full-text search (that's `aida search` / `aida grep`). And don't conclude a backlog is "empty" from a *filtered* list — scan the open set across all types before declaring done; a filter that returns nothing often means the filter, not the backlog, is empty.

**Key options (rationale only).**
- the positional `[STATUS]` — `aida list open` / `closed` are aliases (`open` = Draft/Approved/Planned/InProgress/NeedsAttention). The fastest way to "what's live."
- `--tags 'prefix:*'` — the trailing-`*` prefix-glob is how you query a whole namespace (`aida list --tags 'aida:queue:*'`). Without it you're matching an exact tag.
- `--status shelved` / `--status needs-decision` — two **lenses over the parked set**, not statuses. Everything paused sits at the single `needs-attention` status, which conflates two different asks: *a run hit a wall* (shelved — it carries a failure reason, triage it with `aida findings`) and *a human has to choose* (needs-decision — it carries an attention reason, answer it with `aida human`). Filtering by lens is how you get one queue instead of both. They compose in a comma set (`--status shelved,approved`), which keeps the Approved rows and narrows the parked ones.
- `--status deferred` — the **deferred shelf**, which is a view flag rather than a status: `aida defer` parks a spec as primed/conditional work with a revisit trigger and deliberately leaves its status alone, so there is no status to filter on. The token is a spelling of `--deferred`, and because the two axes are independent it composes as an AND (`--status deferred,approved` = deferred work that is also Approved). A deferred spec reports `Deferred (<trigger>)` from `aida show` rather than the status it was deferred out of; its stored status is unchanged and readable as `stored_status`, and `aida undefer` restores it.
- `--all` vs `--archived` — `--all` is *both* archived and live; `--archived` is *only* archived (for auditing the archive itself). They're different questions.
- `--sync` — pull the store from origin before listing. Opt-in because the fast local path is the common case; reach for it when collaborating or when another machine/session may have written.
- `--parent <ID>` — "what's still open under this EPIC" — composes with the other filters, the everyday rollup query.
- `--no-scope` — bypass your role's scope filter. Needed when a subsystem-scoped role is hiding specs you actually want to see.
- `--sort <ORDER>` — `id` (default: natural numeric ID order, so within a type number 2 comes before 11 and 2 before 1000; types group by prefix, the agreed ID is the key, and unpromoted node-aware IDs (`<prefix>-<node>-<seq>`) follow the agreed IDs of their type), `modified` (freshest-first), `heft` (most graph-connected first), `weight` (heaviest user-set numeric weight first), `created` (newest-created first), or `completed` (most-recently-completed first — specs that were never `Completed` sort deterministically last). Change the default with `[list] default_sort` in `.aida/config.toml`; an explicit `--sort` always wins. The order is the same for humans and agents.
- `--driver <kind>` — narrow to in-progress specs by who is working them: `relay`, `drain`, `agent`, `queued` or `idle`. Every in-progress row already shows its driver beside the status (`In Progress · relay:lib-split`, `In Progress · idle 26h`); `--driver idle` is the "in progress but nothing is working it" sweep. The driver is derived on each read from the registered drivers and session leases (see `aida driver` in [Chapter 6](06-roles-sessions.md)), never stored on the spec.
- Needs Attention rows say whether anything is happening. When the spec's rework hold has a newer PR head that lane-liveness saw pass CI and wait for review, the row reads `Needs Attention · in review: PR-2638 @c0bad0b0, round 3`; any other Needs Attention row shows how long ago it last changed (`· last activity 5h ago`). The status itself stays Needs Attention until a reviewer or the advisor moves it, so a new refusal needs no undo. JSON rows carry it as `review_lens` and every row's `modified_at`; TOON adds a `review_lens` column. <!-- trace:TASK-1951 trace:TASK-2003 | ai:claude -->
- `--limit N` — the first N rows after sorting; `--limit 0` = no cap. In agent mode (piped / non-TTY) a bare `aida list` is capped at 100 rows, and the `count:` header says what was cut and how to see it. Change the cap with `[list] agent_limit` (0 = unbounded) or the `AIDA_LIST_LIMIT` env var; `--limit` / `--all` beat the env var, which beats the config.

**Gotchas.** Archived ≠ a status — it's a *view flag* orthogonal to status, so a freshly-Completed spec is still visible (not archived) until someone archives it. If a queued spec is mysteriously absent from `list`, check whether it got archived (it'll still show in `queue list`, which ignores the archive flag — that split surprises people). Also note the default view says **nothing** about how many archived or deferred specs it is hiding — you asked for open work, so you get open work. The tiers are always one flag away (`--archived`, `--deferred`, `--all`, each of which prints its own count); if you want the running hidden-count footer back on every listing, set `[list] show_hidden_hints = true` in `.aida/config.toml`.

**Chains with** — you `list` to find an ID, then `show` it, `edit` it, or `queue work` it.

**Focused views.** A persisted focus also scopes bare and status-filtered listings.
The focus note names the scope, the number of matching specs hidden, and
`aida focus clear` plus `--no-focus` / `--all` escape hatches, even
when the focused result is empty. Human and TOON output show the note on stdout;
JSON and `--short` send it to stderr so their stdout remains machine-readable.
An empty focused subtree does not mean the project has no open work.
<!-- trace:BUG-2190 | ai:codex -->

**Personal-view shortcuts.** `aida mylist` is a discoverable alias for `aida list me` — the specs you own or are assigned (resolved from your shell identity). It forwards any further flags, so `aida mylist --status open` works exactly like `aida list me --status open`. Its companion `aida myqueue` is an alias for `aida queue list`, which is already scoped to your shell identity. Both are listed in `aida alias`. Note these shortcuts do **not** change what plain `aida list` shows — `aida list` still shows the whole open set, not just yours.

---

### `aida show`

**One line** — the full detail view of one spec.

**Mental model.** Where `list` is breadth, `show` is depth on a single spec: its fields, description, acceptance criteria, relationships, and — with `--full`, `--verbose` or JSON output — its **git linkage** (the commits, files, branch, and PR that reference it). That git section is what makes `show` more than a database dump: it answers "what code actually serves this spec."

**Reach for it when** — you're about to work, review, or reason about a specific spec and need its full contract; or you want to see what's already shipped against it.

**Don't reach for it when** — you need a broad list of specs — use `aida list`. Default detail reads skip Git linkage; `--no-git` also suppresses it in expanded views. Or you want the whole subtree, not one node — that's `--tree`.

**Key options (rationale only).**
- `--card` (+ `--brief` / `--full`) — renders a boxed "spec card" instead of the linear view. The pickup skill prints this at session start so the spec's contract stays in scrollback. `--brief` is the one-liner for scripts; `--full` is the no-truncation deep dive.
- `--no-git` — suppress the git-linkage scan in full, verbose and JSON views when only the fields are needed.
- `--tree` (+ `--depth`) — show the spec *and its descendants* as an indented hierarchy. The quick "what's under this EPIC" without leaving `show`.
- `--rels` / `--relations` — force every relationship edge to print. Without it, `show` summarizes (lists edges when few, otherwise a count + pointer to `rel list`) to keep the view readable on hub specs.
- `-c/--comments` — inline the comment bodies (design discussion, doc seeds) rather than just the count.
- `--raw` — print the description and comments as their markdown source. At an interactive terminal, human output renders that markdown: styled headings and emphasis, indented lists and code blocks, and tables drawn as aligned boxes that fit the terminal width. `AIDA_MARKDOWN=raw` does the same for every run.

**Latency and caching.** `show` reads the requested spec from canonical YAML without opening the ID
allocator. Its derived context comes from a pinned, read-only cache snapshot;
it never refreshes, migrates, heals, or queues refresh work. Stale context is
labelled `deferred`. Missing, incompatible or unreadable caches use an empty
in-memory index. On an index miss, origin IDs read their named canonical
object directly. After literal and node-alias lookups miss, a stale or unavailable
projection uses a bounded canonical scan for agreed IDs. Fresh snapshot misses
return without scanning. If a fallback scan runs out of time, the result carries an incomplete-scan warning and may be not found.
Relationship targets share one bounded fallback scan; targets not reached are
shown as unknown. Use `aida cache refresh` to update the projection explicitly.

Default human, TOON and card views skip Git linkage and run no Git history
walk. Request `--full`, `--verbose`, `--json` or `--format json` for linkage;
`--no-git` suppresses it in those views too. Optional Git linkage has a shared
1.2-second deadline and reports partial or unknown evidence when it expires.
Usage events split backend opening into `open.backend`, `open.location` and
`open.cache` sub-spans for diagnosing remaining latency.
<!-- trace:BUG-2466 | ai:codex -->

**The `linkage:` line (agent/TOON output).** With `--full` or `--verbose` under `--format toon` (the agent surface), `show` carries one cheap `linkage:` line that checks only the default branch — `origin/<default>` first, then the local `<default>` (skipped when it is the same commit as, or behind, the remote). It is whitespace-separated `key=value` tokens, for example `linkage: shipped=true shipped_pr=53 commit=1a2b3c4 commits=1 files=2 on=origin/main`, or for nothing shipped yet `linkage: shipped=false commits=0 files=0 checked=origin/main+main detail=--format=json`. `shipped` is true when the spec is in a trailing ID group in a commit subject or a body line beginning with `* ` or `- `, or when a tracked file on that ref carries a `trace:<ID>` comment. For a spec whose status is other than Completed, a complete scan with one or more landing commits and only Ref or Refs groups naming the spec reports `shipped=partial`. If the scan finishes and finds only mentions elsewhere in commit messages, it reports `shipped=unknown reason=only-mentioned`. `detail=--format=json` points at the full linkage scan. The JSON view uses a broader match and can report a spec as shipped based on a mention alone. `--no-git` drops the line. A complete trace read can still corroborate shipping when history is incomplete, for example `linkage: shipped=true commits=unknown files=1 reason=scan-timeout on=origin/main`.

**Gotchas.** Default `show` skips linkage. Expanded `--full`, `--verbose` and JSON views request it; add `--no-git` to suppress that work when only requirement fields are needed. Markdown is rendered only for a person at a terminal: piped output, `--format toon` and `--format json` always carry the source text unchanged, so scripts and agents never see the rendered form. Under `NO_COLOR` the layout stays and the styling goes.

**Chains with** — the natural stop between `list` (found it) and acting (`edit` / `queue work` / `comment add`).

---

### `aida done`

**One line** — the newcomer-friendly "I finished it."

**Mental model.** `done` exists for one reason: so a new user doesn't have to learn `edit --status completed` (and the done-vs-completed subtlety) on day one. It's a deliberate *on-ramp* — the simple verb that does the obvious thing.

**Reach for it when** — you're early in your AIDA fluency and just want to mark a task finished without the lifecycle vocabulary.

**Don't reach for it when** — you're inside the real lifecycle. On a project with branches, PRs, and review, "finished" is a sequence (`queue done` → branch/PR → review → **merge auto-bumps to Completed**), and reaching for `done` short-circuits the precise vocabulary that the rest of the system relies on. As you gain fluency you'll stop using `done` and use the precise verbs — that's expected, not a failure of `done`.

**Gotchas.** Finishing a task is the owner's decision: `done` asks for the advisor role. Enter it with `eval "$(command aida role enter advisor)"` and leave it with `eval "$(command aida role end)"` before the next commit with code, which is refused in the advisor seat. Both forms work with the `aida` shell helper loaded and without it. <!-- trace:BUG-3023 | ai:claude --> Because it's the simple shortcut, it doesn't carry the nuance of *where* in the lifecycle you are. On a real pipeline, prefer `aida queue done` (work finished on a branch → **Done**) and let the merge earn **Completed**. Like `edit --status completed`, `done` and `aida queue advance` closing a parent print a **completion warning** (they never refuse) when a code spec reaches Completed but no commit naming it and no `trace:<ID>` comment is on the default branch — see `aida edit` below for what it checks and how to opt out.

**Chains with** — for fluent users, superseded by `aida queue done` + the merge auto-bump (Chapter 4).

---

### `aida edit`

**One line** — change a spec's fields after creation.

**Mental model.** `edit` is the general-purpose mutator for everything `add` set: title, description, type, priority, tags, status, links. The one field with real semantics is **`--status`** — moving a spec along the lifecycle — and the one ergonomic trap is **tags**.

**Reach for it when** — refining a spec (sharpen the description, fix the type), re-linking it, or — for the disposing seat — moving it through the lifecycle (`--status approved`).

**Don't reach for it when** — you want to *add or remove* a tag: use `--add-tag` / `--remove-tag`, **never** `--tags` (which *replaces the whole set* — a classic way to silently wipe a spec's tags). And don't use `edit --status` for the states that have dedicated verbs: **NeedsAttention** is set via `aida punt` (with a reason), not `edit`; **Completed** is normally *earned* by a merge, not hand-set. Hand-setting `completed` is the override for when the auto-bump missed (then prefer `aida db reconcile-status`).

**Key options (rationale only).**
- `--add-tag` / `--remove-tag` (repeatable) — the *safe* tag edit. Adding a present tag or removing an absent one is a harmless no-op, so they're scripting-safe.
- `--tags` — **replaces** the entire tag set. Use only when you genuinely mean "these are now the tags, forget the rest." It conflicts with `--add-tag`/`--remove-tag` precisely to stop you mixing the two mental models.
- `--status` — the lifecycle mover. Approval (Draft→Approved) is authority-gated on multi-agent projects; status transitions are where the governance lives.
- `--blocked-by` (repeatable) — add dependency edges after creation. Same edge `add --blocked-by` makes, just later.

**The completion warning.** When `edit --status completed` (or `aida done` or `aida queue advance` closing a parent) moves a code spec into Completed, AIDA checks the default branch — `origin/<default>` and the local `<default>` — for a commit whose message names the spec or a tracked file carrying a `trace:<ID>` comment. If neither is found it prints a warning to stderr naming the refs it checked; the status change still goes through. If the PR merged on the remote, `git fetch` and re-check with `aida show <ID> --full`. In a shallow clone the warning says `(shallow clone)`, because an older shipping commit may sit below the history cut. Decisions, docs and other non-code types are never warned about; for code-typed work that legitimately landed outside this repo, opt out with `aida edit <ID> --add-tag doctor:no-code`. `aida doctor --category completed-without-commit` checks the whole store, but does not find commits that name a spec by its node label.

**Gotchas.** Refinements you make in a *comment* do **not** bind an implementer — only the description / acceptance criteria do. If a design decision must be honored, `edit` it into the acceptance criteria; don't leave it in a comment and assume it'll be followed.

**Chains with** — the disposing seat's `edit --status approved` is step 2 of the journey (capture → **approve**). Everyone's everyday refinement tool.

---

## Where to go next

You now have the floor: set up, capture, view, refine, finish. The next layers:
- **[Chapter 2 — Specs](02-specs.md)**: the graph itself — relationships, traces, search, archive, the quality lens.
- **[Chapter 3 — Work & autonomy](03-work-autonomy.md)**: the queue, backlog grooming, and letting agents drain work for you.
- **[Chapter 4 — Git & lifecycle](04-git-lifecycle.md)**: PRs, review, merge, and the done-vs-completed-vs-released distinctions in full.
