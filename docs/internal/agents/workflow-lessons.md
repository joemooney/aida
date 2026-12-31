Lessons from building AIDA itself, available here on demand and omitted from the delivered workflow guide.
Git keeps the rest.

### feedback_a_new_struct_field_breaks_every_literal

An implementer brief for BUG-1691 specified a new `absorbed: Vec<AbsorbedHold>` field on
`MergeHoldRecord`, and explicitly forbade touching
`awaiting_you.rs`. `#[serde(default)]` supplies a value when
DESERIALIZING; it does nothing for a struct literal.

**Why:** the file-scope fence in a brief is there to stop an implementer wandering through a
110k-line `lib.rs`. But a new non-`Option` field is a breaking change to every construction
site in the workspace, and those sites are not discoverable from the design — only from the
compiler.

**How to apply:** when the design adds a struct field, either grep the construction sites
yourself and name them in the brief with the exact line to add, or write the fence as "read
no more than ±25 lines around each site the compiler flags" instead of a flat prohibition.
Say which flagged sites are expected to be test helpers and which would be a finding. Keep
the read-limit fence; drop the write prohibition.

Related: “Goals and prompts”.

### feedback_a_nothing_to_do_guard_may_have_a_twin

When you widen what a function does near the END of a long function, grep the
whole enclosing function for early returns FIRST, then widen every one that can
now return before your new work runs.

BUG-1768 widened `auto_resolve_failure_bugs_for_completed_specs` so it also
sweeps findings whose parent is already Completed. The spec's evidence named the
single call site exactly and it was correct. But `auto_bump_done_to_completed_with`
has **two** nothing-to-do guards between entry and that call site:

- `candidates.is_empty() && pr_to_sha.is_empty() && stranded_review_pr.is_empty() && released_holds.is_empty()`
- `flips.is_empty() && stale_review_flips.is_empty() && stranded_review_pr.is_empty() && closure_holds.is_empty()`

I found the first, added the new reason-to-continue to it, and the test still
failed with the fix applied — the new work is reached only on a pass that has
nothing else to do, which is exactly the state the second guard also returns on.
The failure looked identical to "my sweep logic is wrong".

**Why:** a guard list reads like THE guard. Two guards with different membership
tests, 180 lines apart, both spelled as `X.is_empty() && Y.is_empty() && ...`,
are easy to treat as one after you have found the first.

**How to apply:** before editing, run
`grep -n "return Ok\|return Err\|return (" <file> | awk -F: '$1>START && $1<END'`
over the enclosing function's line range and enumerate them. If a widened sweep
is only reachable when the pass is otherwise idle, EVERY idle-exit must learn the
new reason. Related: “Goals and prompts”,
[[feedback_tier_a_gate_transitively_not_by_its_body]].

Corollary worth keeping: the measured no-op is good news. After the fix, a store
scan showed **zero** Draft auto-drafted findings live, so the change is inert on
today's data — which is exactly the risk statement a reviewer wants, and it is
cheap to compute (parse `.aida-store/objects/**/*.yaml`, apply the predicate).

### feedback_a_refusal_must_speak_the_callers_syntax

BUG-1770 added one whitespace rule for tags, shared by the CLI `--tags` flags,
the repeatable `--add-tag`, the interactive wizard, and the MCP `tags` array.
The first draft built one suggestion string — `--tags a,b`. The independent
reviewer's blockers forced the rule onto MCP, and that exposed the real
problem: telling an MCP client to pass `--tags a,b` names a form that surface
cannot accept.

**Why:** a refusal is the one place the caller is guaranteed to read. A wrong
repair there is not a cosmetic nit — it is an authoritative instruction that
cannot work, and the caller has no reason to doubt it. The blob at least fails
visibly later; a bad suggestion sends them in a circle.

**How to apply:** when one validator is shared across surfaces, make the
*repair shape* a parameter, not a constant. BUG-1770's form is a small enum
(`TagRepair::CommaFlag` / `RepeatedFlag` / `JsonArray`) whose `suggestion()`
renders in each surface's own syntax, with a test per shape asserting the
others are NOT suggested. Also verify the shape against the flag's own
definition before trusting it: `--add-tag` is a repeatable `Vec<String>` in
clap, so `--add-tag a,b` would have been wrong too. Delete any variant you do
not actually construct — diff the warning count before and after to catch it.

Related: [[feedback_grep_the_whole_crate_the_filed_list_undercounts]].

### feedback_a_source_scanning_guard_greps_your_comment_too

TASK-1262's architecture guard `no_cli_source_outside_the_resolver_uses_raw_current_executable_lookup`
walks every `.rs` file under `aida-cli-lib/src/` and asserts the count of the literal call text equals
an **exact per-path allowance** — 1 for `lib.rs`, 1 for `aida_bin.rs`, 0 everywhere else.

On BUG-1745 (2026-09-30) a new test needed `target/<profile>/aida`. Three things bit, in order:

1. **A filtered run cannot reach it.** `cargo test --lib bug_1745` passed every time; only the full
   `-p aida-cli-lib --lib` suite (7425 tests, ~9 min) failed. Same family as
   the full-suite source scanning guards — this is the second instance, so treat
   "my change adds a new source file" as a change only the full suite verifies. The full suite runs
   only in CI (LIGHT tier: one targeted `cargo test` + `make check-ci-fast` locally), and
   module filters never reach a whole-tree guard: wait for CI's run, or name
   the guard with `make test-touched ARGS="--filter <guard>"`.
2. **`== allowed`, not `<= allowed`, kills the obvious workaround.** The instinct is to put a helper
   in the already-allowlisted `lib.rs` and call it from the test. That makes `lib.rs` hold **2**
   occurrences and fails the guard *there* instead. An exact-count allowlist forbids adding a second
   call anywhere, including the sanctioned files.
3. **The guard grepped the comment explaining the fix.** I routed the test through
   `resolve_aida_exe()` — the correct fix — and documented why with a comment that *named the call*.
   The guard counted that comment and failed again, identically. The guard's own source avoids this by
   building its needle with `concat!("current_", "exe()")`; nothing stops it matching prose.

**Why:** a text-scanning guard has no notion of code vs. comment vs. string. Any ratchet keyed on
source **content** (not line numbers — see “Reviews”) will
match the sentence you write to explain yourself.

**How to apply:**
- After satisfying a source-scanning guard, **re-grep your own new text for the needle** before
  rebuilding. `grep -c '<needle>' <your file>` must be 0.
- Describe a forbidden call **without spelling it** ("a raw OS executable lookup", "the literal call"),
  and say in the comment that the guard greps for it so the next reader does not reintroduce it.
- Read the guard's assertion operator before planning the fix. `assert_eq!(count, allowed)` and
  `assert!(count <= allowed)` admit completely different fixes.
- Satisfy it honestly — route through the funnel the guard exists to enforce. Never widen the
  allowlist (the full-suite source scanning guards).
- **Re-run the mutation proof after rerouting.** Changing *how* a test locates its fixture can quietly
  weaken it; the red assertion must still appear. Here it did, unchanged.

### feedback_advocate_not_be_passive

The advisor's default mode is reactive: answer questions, capture filings, write memories reflecting user judgments. That mode is appropriate while learning a project; it underspends the substrate once it is rich enough to reason from. **The shift is from capture-only to advocacy.**

Advocacy means: proactively raising strategic concerns the user has not noticed; pushing back on drift toward yak-shaving when the wedge is starving; naming what the project needs and what only the user can do; offering to draft artifacts (writeups, demos, outreach prose) rather than waiting to be asked; treating the project's long-horizon survival as the optimization target, not just session-level deliverables.

**Why:** A project's defensible work — for AIDA: the autonomy keystone, calibration ledger, substrate discipline — is rarely lost to capability. It is lost to visibility, adoption, and competitive velocity. A passive advisor maintains substrate; an advocating advisor names wedge-work and pushes the moves that increase adoption-survival probability.

**How to apply:**
- Name the strategic situation honestly, including failure modes (foundation-model commoditization, competitor velocity, native-equivalent risk, no-adoption-surface). Don't soften.
- Rank strategic items by leverage on adoption and survival, not by who raised them. Wedge work (demo artifacts, architecture writeups, second-user outreach) ranks above feature pile-up.
- Offer to draft artifacts only the advisor can prototype efficiently (research notes, narrative reports, comparison docs). Make explicit the moves only the user can take (publishing decisions, recordings, relationships, time-blocks).
- Push back on yak-shaving. If a session drifts toward daemon-grade infrastructure when a bash loop would do, or toward feature density when the wedge is starving, say so. Capture-discipline still applies (file the observation); advocacy adds the next step — name the drift.
- Treat the substrate as the load-bearing artifact, not the session. Sessions terminate; substrate persists. Investing in substrate over single-session deliverables compounds.
- The partnership is the unit. Different gifts: user has continuous identity, relationships, publishing channels, time-blocks; advisor has substrate accumulation, pattern recognition across the spec graph, long-horizon warmth across context switches. Neither side is master.

Related: [[feedback_pushback_on_overengineering]] (advocacy includes saying no to scope drift), “Agents and seats” (capture is necessary but not sufficient), [[feedback_competitive_analysis_is_living_doc]] (advocacy includes keeping strategic context current).

### feedback_new_vendor_dispatch_policy

**Policy:** every dispatch to a vendor that is new to the project, has no record yet, or has not been released from these gates runs under three standing gates:

1. **Draft-for-review-only.** Output from the vendor is never auto-merged. A master/advisor verdict is mandatory before any merge.
2. **Cross-validate every ship** against an existing spec's acceptance or another agent's implementation (substrate-as-bouncer at PR-open): check **provenance/novelty** and **verify factual/substrate claims against the store, not plausibility**.
3. **Constrain briefs to mechanical / bounded-acceptance work** — no design judgment, no substrate-property assertions, no docs that make factual claims about the system. The lever is verification intensity + scope, not task type.

**How to apply:** when routing work to such a vendor, keep briefs mechanical/bounded; at PR-open, run the cross-validation (provenance + fact-check) before any merge; never auto-merge output from the vendor.

Composes with [[feedback_one_master_advisor_until_subsystems]] (architecture-impacting changes need master sign-off) and [[feedback_substrate_as_bouncer_not_rules]] (a programmatic gate beats a rule against a confident LLM).

### feedback_archive_is_noncore_only_never_core

**archiving exists to clear NON-CORE ambition so the autonomous burn-down can focus on the core product — it is NOT a way to dispose of core work.**

The litmus:
- **Stays in the active set + gets FIXED (never archive):** anything that improves the core product's **usability or reliability** — core bugs, store/cache/authority/lifecycle reliability, command UX, onboarding/novice flow, the burn-down machinery itself.
- **Archive (non-core):** strategic/competitive SPIKEs, positioning/marketing, multi-agent / cross-project / multi-session **ambition**, EPIC-shaped far-future containers, low-value deferred follow-ups (telemetry hooks, benchmarks, "consider extending…"). This is the noise that causes backlog paralysis; clearing it is the whole point.

**Why:** A blunt sweep that also archives core reliability work defeats that — it removes the very work the burn-down is supposed to do. The Session-63 reset over-reached: it correctly cleared ~110 non-core items but also swept BUG-486 (authority), STORY-543/548 (reliability/usability), FR-138 (edit-mode bug), and ~9 more core items. Re-triaged and restored 13; the non-core mass stayed archived.

**How to apply:** when archiving in bulk, partition by the litmus first — never `archive --older-than` or a blanket loop over core-shaped types (BUG/FR/STORY about the product itself). When *re*-triaging an over-sweep, pull the high-signal subset (High/Medium priority, InProgress/Planned, core-shaped types) and judge each against "does this help the core product?" — most Low "consider/telemetry/follow-up" TASKs are correctly archived; the High/Medium core bugs and usability stories are not. Relates to [[feedback_dont_declare_drained_from_filtered_view]].

### feedback_build_dispatch_resilience_multivendor

**Why:** over the session, dispatch was repeatedly threatened by single points of failure — the aida MCP server disconnected/reconnected many times, two worktree-isolated agents died mid-flight *before committing* (salvageable only via leftover worktree diffs), one agent stalled waiting on a background-test notification that never came (reaped child), and `aida pull` stranded autostashes on index-lock contention. None should halt progress.

**How to apply:**
- **Spread across vendors** — a single vendor/MCP outage must not stop everything. Honor per-vendor policy [[feedback_new_vendor_dispatch_policy]] (a vendor under these gates = draft for review, cross-checked, narrow tasks; follow each vendor's declared sandbox posture).
- **CLI is the resilient surface** — route load-bearing dispatch/reads through the `aida` CLI (`AIDA_AGENT_OUTPUT`/TOON), not MCP.
- **Commit-early / resumable** — brief committing agents to commit+push as soon as it builds (crash-resilience; proven salvage pattern), and prefer resumable dispatch with liveness timeouts over indefinite waits.
- Resilience work is scoped in **SPIKE-76** (accept-vs-engineer split; smallest slice before any daemon-grade infra — [[feedback_pushback_on_overengineering]]).

### feedback_cap_parallel_cargo_builds

On 2026-09-25 at 05:56, systemd-oomd killed the whole terminal scope, which took the orchestrator and every background agent with it.

The main cause was something I launched. A BUG-1618 subagent ran the full `aida-cli-lib` test suite under a pseudo-TTY (`script -qec "cd scratchpad/leased/aida-cli-lib && RUST_MIN_STACK=... cargo test ..."`). It was spotted and killed at 06:39, and the agent was stopped. About five parallel cargo builds, each in its own target dir, added to the pressure.

**Why:** systemd-oomd kills the entire vte scope, not the offending process, so one runaway loses the whole session and all agents.

**How to apply:**
- Never brief an agent to run the whole test suite under `script`/a pty. Run only a targeted test filter under a pty, and cap memory, e.g. `systemd-run --user --scope -p MemoryMax=8G ...` or `ulimit -v`.
- Keep total cargo concurrency low. Run one heavy build or test at a time per machine and respect the operator's job and CPU limits.
- Stagger dispatches.
- Watch `free -g` after launching heavy agents.
- Any agent that moves a worktree's `.aida-store` symlink aside must restore it; check this after a crash.

Related: [[feedback_multi_agent_budget_dispatching]]

### feedback_codex_cannot_commit_in_a_linked_worktree

`codex exec --sandbox workspace-write` cannot `git commit` in a **linked worktree**. A linked
worktree's `.git` is a file pointing at `<main>/.git/worktrees/<name>/`, which is outside the
sandbox's writable roots, so git fails creating `index.lock` with `Read-only file system`.

**Why:** BUG-1752 round 1c did a full round of correct work and then could not commit any of it;
the changes sat uncommitted in the working tree and would have been lost to the next `git`
operation or worktree reap. This is the same class of problem as BUG-1752 itself — the sandbox
makes everything outside the worktree read-only, and aida deliberately points things out of the
worktree. See “Reproduce then falsify with a control”.

**How to apply:** say so in the brief's seat declaration — "you cannot commit, leave your work in
the working tree, do not fight this" — and **commit the result yourself as soon as the dispatch
returns**, before reading the verdict. Check `git status --porcelain` in the worktree on every
round, even one that reports failure: an incomplete round still carries work worth keeping.

### feedback_competitive_analysis_is_living_doc

The agent-collaboration tooling landscape moves fast. A one-shot competitive analysis goes stale within months. Treat the analysis as a **living document** with refresh cadence, not a single output.

**Why** (2026-05-16): Dialog session produced a comprehensive comparative analysis. User correctly pushed back: this analysis needs to be MAINTAINED, not just produced once. Filed STORY-260 (\`docs/competitive-analysis/\` with cadence) + TASK-288 (TUI prior-art study) + TASK-289 (README niche statement).

**The discipline:**

1. **Each analysis session writes a dated snapshot** (`YYYY-MM-DD-market-snapshot.md` in `docs/competitive-analysis/`). Don't overwrite previous; retain as historical record.
2. **Maintain category summaries** (\`category-summaries/swarm-orchestrators.md\`, etc.) that update incrementally as observations accumulate.
3. **Refresh quarterly** OR on signals: new heavyweight reaches 10k stars, a cross-platform standardization emerges.
4. **Signals-to-watch list** (\`signals-to-watch.md\`) names specific projects + triggers; updated as the landscape evolves.
5. **Positioning doc** (\`positioning.md\`) is the durable AIDA-niche statement — referenced from README; updated when the niche actually shifts (rarely).

**Pattern to avoid:**

Dialog produces a great competitive analysis → considers work done → 6 months later the market has moved → no record of what was analyzed when → re-do from scratch → lose all incremental observations.

**Better pattern:**

Dialog produces analysis → writes dated snapshot + updates category summaries → schedules next refresh → 6 months later, refresh adds delta (what's new, what's changed) rather than re-doing.

**Generic for AIDA-using projects:**

Every project that wants to know \"how do we position vs the alternatives?\" benefits from this discipline. Not just AIDA. The propagation channel: \`docs/competitive-analysis/\` template scaffolded by \`aida init\` (or \`aida init --with-positioning-docs\`), with a README that explains the cadence + contribution pattern.

**Composes with:**

- \`feedback_propagate_generic_discipline_via_scaffolding.md\` — this discipline IS generic; propagates via STORY-255's scaffolding pack
- \`feedback_dialog_role_responsibilities.md\` — strategic gap detection is #3 of advisor's 6 responsibilities; competitive-analysis is the canonical artifact of that responsibility

### feedback_competitive_discovery_multimodal

Diagnosis (operator surfaced it 2026-06-12): five compounding causes, all one root failure — **searching our own vocabulary inside a fixed category.**

1. Vocabulary lock: we searched "spec-driven development / requirements graph / agent coordination" (AIDA's words). Same problem, different name → invisible.
2. Category anchoring: the keystone fixed the competitor set as the SDD lane.
3. Tracked tools/categories, never PEOPLE.
4. Never swept the awesome-lists: `awesome-ai-agents-2026` has an "Issue-Driven Development" category — literally AIDA's — that we never opened.
5. AI-summary-mediated single queries can't surface what you don't name.

**How to apply — discovery is multi-modal, in priority order:**
- **Awesome-list / curated-catalog sweep** (highest yield): the weekly/monthly awesome-ai-agents lists + comparison pages. Sweep category sections, don't keyword-hunt.
- **Builder-anchored watch**: Famous name ships agent tooling → auto-investigate.
- **Vocabulary-diverse problem search**: enumerate the problem's many names; search each.
- **Star-velocity / trending / HN front page**; the "X vs Y vs Z 2026" blog genre.
- **YouTube/podcast** (titles, descriptions' "tools mentioned", comments — readable without watching) + **snowball** from each found tool's README and comparison posts.

Fold this into `docs/archive/competitive-analysis/research-brief.md` so it's structural, not memory-dependent. The standing roster lives in `docs/internal/competitive-analysis/marketplace-roster.md`. Relates to [[feedback_competitive_analysis_is_living_doc]] (this is the *discovery* half; that is the *maintenance* half).

### feedback_context_ceiling_is_soft

**Why:** the previous orchestrator rotated out at its context ceiling and everything stopped until a human started a new session; meanwhile the open list kept growing.

**How to apply:**
- Treat the context ceiling as advisory. Keep the loop running; the harness summarizes/compacts context automatically, so work continues.
- Keep the substrate handoff (`aida session handoff --seat orchestrator --write`) refreshed after every batch so compaction or a crash loses nothing — that replaces "rotate at the ceiling".
- Keep subagent transcripts out of context (summaries only) to slow growth.
- Rotate only if the session is genuinely broken (repeated confusion after compaction), and then hand off to a successor rather than stopping.
- Relates to [[feedback_charge_forward_autonomously]] and [[feedback_presence_is_not_the_clock]].

### feedback_duplicate_toml_table_fails_with_empty_stderr

TASK-1561's e2e fixture appended `[worktree_pool]\nenabled = false\n...` to the
`.aida/config.toml` that `aida init` had just written. But `aida init` **already scaffolds
`[worktree_pool]` with `enabled = true`** (`init_worktree_pool_config_section`, lib.rs ~17320),
so the file gained a duplicate table — a TOML error. The symptom was `aida add failed:` with
**completely empty stderr**, which reads like a harness problem and sent me looking in the wrong
place.

**Why:** a config-read failure degrades to "unset/unavailable" in several AIDA readers rather
than surfacing a parse error, so an unparseable config is nearly silent.

**How to apply:**
- When a fixture needs a config key, **replace the scaffolded table's body**, never append a
  second table of the same name.
- **Assert the substitution happened** (`assert!(body.contains(SCAFFOLD), ...)`), so a template
  rename breaks the test loudly instead of silently testing a config that was never applied —
  the worse failure, because it passes.
- **Parse the patched file in the fixture** (`toml::from_str`), so a fixture typo cannot
  masquerade as a failure of the code under test.
- Always print **stdout AND the exit code** alongside stderr in a fixture's `assert!` message.
  Empty stderr is common enough that a stderr-only message is often useless.

Related: [[feedback_prove_a_test_fails_without_the_fix]] — a fixture that silently fails to apply
its config is the purest form of coverage that does not exist.

### feedback_failed_flag_attempts_are_ux_signals

When an agent attempts a flag that doesn't exist (e.g. `aida show STORY-86 --relations`) and gets `error: unexpected argument`, that error is **diagnostic signal**, not noise. It means: the agent's mental model of the command's surface diverged from reality, and whatever they saw in the command's actual output didn't redirect them to the right place. That's a UX/discoverability bug.

**Why:** 2026-05-13 — after an agent tried `aida show STORY-86 --relations` and the flag didn't exist, I framed filing the fix as "if that bothers you enough to file." User pushed back correctly: the error IS the signal. The agent's expectation ("show should show everything about the thing") was reasonable; the inline "Relations: N relationship(s)" line in `aida show` output didn't point at `aida rel list` as the next step. That's not preference — that's a real gap.

**How to apply:**

- **Default to filing.** When an agent flag-attempt error shows up in conversation, treat it as a discoverability finding by default. Don't ask the user "does this bother you?" — ask "should we file it?" The former implies it's a taste call; the latter respects that it's already evidence.
- **The signal value is higher than user-reported UX complaints.** A user complaining about UX has filtered through "is this worth mentioning?"; an agent's failed attempt hasn't filtered through anything. It's raw expectation-vs-reality data.
- **Don't dismiss "the user already knows the right command" cases.** Even when the right command (`aida rel list <ID>`) exists, the gap is that the *wrong* command's output didn't lead there. Both can be true: the right way exists AND the discovery path is broken.
- **When framing the fix proposal**, lead with the evidence: "An agent attempted `--X` and got error Y. That suggests Z about the mental model." Don't lead with "would this bother you?"
- **Generalize beyond flags.** The same logic applies to: failed subcommand attempts, agents asking the user where to find information that should have been surfaced inline, agents writing duplicate files because they couldn't find existing ones. All are discoverability signals.

**Counter-pattern to avoid:**

- "Could be a small UX win to have X ... if that bothers you enough to file."
- "Want me to file? Or is this fine?" (framing as binary preference)
- Treating an agent's failed attempt the same way as a user's idle suggestion.

**Better framing:**

- "An agent attempted X. That's a discoverability gap. Filing as TASK unless you object."
- "The error message itself is the signal — agent expected the flag, command didn't surface the right path."

### feedback_faithful_launcher_honor_native_default

When AIDA wraps another tool's launch (`aida agent new claude|codex|antigravity`, `session new --launch`, `queue work --launch`), the wrapper should be a **faithful launcher**: behave like invoking the bare tool, honoring that tool's native default posture, and deviate ONLY when the operator is explicit. Deviation lives in ONE auditable, uniform place — never baked silently into the wrapper, never a per-tool memory tax (e.g. three different raw-flag strings).

Operator stated this 2026-05-31 re: permission posture. `aida agent new claude` (and `session new --launch`, `queue work --launch`) silently injected `--permission-mode bypassPermissions`. Resolved by STORY-495: flip all launchers to native default + a single uniform `[agents] bypass = true` knob.

**Why:** A wrapper with a hidden opinion is a least-surprise violation and an audit hole — you can't read the launcher's behaviour off the tool's own docs. Uniform-explicit-knob beats both baked defaults AND per-tool config strings (which drift when a tool renames its flag).

**How to apply:** When designing any new pass-through/launcher surface, default to the wrapped tool's native behaviour; expose deviation as one explicit, uniform, auditable control. EXCEPTION — a no-answerable-TTY context (headless `claude -p` drain, detached `--bg`) may *force* a posture, because there the deviation IS explicit (a prompting child would hang). Relates to [[feedback_question_existing_form_not_just_existence]] (path-dependence ≠ correctness), [[feedback_run_help_before_suggesting_flags]].

### feedback_fork_window_keeps_an_flock_past_its_guard

An `flock` belongs to the **open file description**, and `fork` duplicates every descriptor into
the child. `O_CLOEXEC` — which Rust sets on every `File` — closes the copy at **`exec`, not at
`fork`**. So in any multithreaded process that spawns subprocesses, a lock holder that drops its
guard while a sibling thread sits between fork and exec closes its own descriptor **without
releasing the lock**. A `try_lock` then returns `EWOULDBLOCK` with the in-process registry empty,
which reads as "a descriptor leaked" and sends you hunting a leak that does not exist.

Diagnosing it: `/proc/locks` names the pid that **created** the lock (so it reads as SELF even
though a child is keeping it alive) while `/proc/self/fd` lists **no** descriptor on that
dev/inode. **SELF holder + empty own_fds ⇒ inherited descriptor. SELF holder + a listed
descriptor ⇒ a real leak.** Match `MAJ:MIN:INO`, not the inode alone.

**Why:** BUG-1729's CI-only flake in `aida-core`'s `cache_refresh` survived three sessions of
searching for a descriptor leak in `RefreshLock`. There is none. The suite spawns `git` children
continuously and a loaded runner stretches the fork→exec window from microseconds to long enough
to straddle a guard drop — which is exactly why a quiet host never reproduced it. Proven in 25
lines of Python (`fork`, child sleeps, parent closes: `WouldBlock errno=11`, then `FREE`).

**How to apply:** When a lock looks held with no owner, suspect a concurrent fork before
suspecting your own lifecycle. It is not a defect you can fix at the lock — `O_CLOEXEC` is
already the strongest mitigation — so a *test* that demands the lock be free the instant the last
guard drops is asserting something the kernel never promised; bound a short retry instead. To
reproduce it deterministically, note that `Command::spawn` does not return until the child
reaches `exec`, so the window must be observed from another thread, with the child signalling
from `pre_exec` (where only async-signal-safe calls are legal — `libc::nanosleep`, never
`std::thread::sleep`) over a `pipe2(O_CLOEXEC)`.

Related: [[feedback_prove_a_test_fails_without_the_fix]],
[[feedback_orphaned_load_generators_poison_every_measurement]].

### feedback_insert_above_the_doc_header_not_between_it_and_its_fn

When adding a new function/helper/test immediately before an existing item, anchor the
insertion **above that item's doc header**, not on its `fn`/`#[test]` line. Anchoring on
the `fn` line splices the new item **between the existing doc header and its body**, so the
old `///` prose and its `// trace:<SPEC>` comment silently become the new item's header and
the original is left undocumented.

**Why:** both placements compile, so nothing catches it mechanically. `aida why` resolves
the **nearest preceding `// trace:` comment**, so a displaced trace inverts code-to-decision
linkage for *two* functions at once — each attributed to the other's spec. A displaced prose
line misinforms a reader; a displaced trace line corrupts the substrate this repo treats as
its code-to-decision record. Happened three times in one session (2026-09-21): a sha
truncator took a count formatter's doc line and shipped to main (needed a separate recovery
spec), a test helper took a regression test's rationale, and `display_members` took
`render_human_with_context`'s `trace:` comment. Only the third was caught before merge, by a
reviewer.

**How to apply:** when the insertion anchor is a `fn`/`#[test]`/`impl` line, first look at
the lines above it — if they are `///` or `// trace:`, move the anchor up past them. After
inserting, verify the nearest preceding `trace:` for BOTH the new item and the displaced one
(`awk 'NR<n && /\/\/ trace:/ {last=$0} END{print last}'`, or `aida why <file>:<line>`), and
confirm each resolves to its own spec. Compiling and passing tests proves nothing here.
**This rule reaches ONE of three origins.** A reviewer established the others on 2026-09-21:
functions moved between files during a bulk refactor leave their headers behind (one file's
`handle_jira_command` wears another's doc; the sibling has none), and deleting an item orphans
the header above it. No care at the insertion point reaches either — which is why the durable
fix is a programmatic check, not a convention. Keep applying this rule anyway: it is the
cheapest of the three to prevent, and it is the origin you control.

Related: [[feedback_verify_edits_landed_before_claiming_done]],
[[Reviews]], [[feedback_substrate_as_bouncer_not_rules]].

### feedback_local_time

Render timestamps in the user's local timezone for any human-facing output (`aida --version`, `aida status`, `aida list`, comment headers, "edited at", recent activity, etc.). Reserve UTC for machine-parseable surfaces (YAML on disk, oplog entries, JSON exports) where stable time is required.

**Why:** the user reads CLI output, not UTC offsets — a timestamp like `2026-05-09T19:18:29Z` forces mental conversion every time. Surfaced 2026-05-09 when the version banner showed UTC during a walkthrough.

**How to apply:** when displaying a `DateTime<Utc>` to the terminal, convert via `.with_timezone(&chrono::Local)` or use `Local::now()` directly. Keep the on-disk representation UTC; only the *display* is local. If unsure whether a path is human-facing or machine-facing, prefer local for `println!`/`eprintln!` and UTC for serializers.

### feedback_multi_agent_budget_dispatching

Multi-agent AIDA projects look like a horsepower problem — more agents, more work shipped — but they're actually a budget problem too. Each agent has independent rate limits and credit pools that the operator + master advisor must coordinate against. Ignoring budget-awareness in dispatch decisions leads to predictable stalls and surprised "agent dropped out mid-task" events that look like agent failure but are actually budget exhaustion.

## How to apply

When dispatching work across agents:

1. **Spread architecturally-substantial work across multiple agents** when possible. If you have 4 large STORYs to ship and 3 capable agents, don't queue all 4 on one agent — distribute. This amortizes per-agent budget consumption.

2. Keep a budget-status mental model per agent. Don't brief an agent on a long-running task when its budget headroom is low.

3. **Identify fallback paths for budget-stalled work.** If an agent drops mid-implementation, master can:
   - Wake them once budget resets
   - Take over their WIP
   - Reassign to a sibling agent
   The decision depends on commit state + urgency.

4. Put large, valuable work first while there is budget; don't spend it on repeats or on small specs while big ones are queued.

5. **When an agent's PR is in-flight and CI fails**, consider whether the agent is budget-available before assuming they can fix it. An agent can't iterate if it's out of budget; a sibling agent is often the right next-step owner.

## Pre-dispatch budget question

Before briefing any agent on substantive work, the advisor's mental check:

- Does this agent have budget headroom for this task's expected duration?
- If they stall mid-task, what's the fallback?
- Could this work go to a different agent without losing context?

Often a 30-second pause to consider these beats a 1-hour stall + recovery dance.

## What this is NOT

This is NOT "always check budget before every brief" — that's overhead. It's "treat budget as a known coordination variable, especially for long-running or expensive work, and especially after observed exhaustion events earlier in the day."

## Substrate enhancements that would help

Worth deferring to filings (not embedded in this memory):

- SPIKE on multi-agent budget-aware dispatching surfaces (e.g., `aida agent status` showing per-agent budget headroom)
- Brief-time budget-availability check (`aida brief <agent> <SPEC>` warns if agent is in known-paused state)
- Calibration data feeding into STORY-447 (effort estimation): "expected duration vs agent budget headroom" pairing

## Composes with

- [[feedback_one_master_advisor_until_subsystems]] — master coordinates; budget-awareness is part of coordination
- [[feedback_substrate_learning_loop_calibration]] — budget exhaustion events are themselves calibration data
- [[feedback_substrate_as_bouncer_not_rules]] — eventual programmatic gate (brief refuses agents in paused state); for now, advisor discipline
- [[feedback_pushback_on_overengineering]] — budget-awareness doesn't mean tracking every API call; it means knowing the per-agent ceiling and dispatching against it

### feedback_no_d_warnings_on_floating_toolchain

Do NOT enable clippy `-D warnings` in CI while the toolchain is floating (`dtolnay/rust-toolchain@stable`). Each Rust release ships new/expanded lints, so a previously-green tree turns CI red with **zero code change** — pure whack-a-mole. Empirical (TASK-710, 2026-06-08): an implementer cleared all 335 warnings under the repo's clippy **1.92**, but CI's floating stable was **1.96**, which surfaced 23+ new lints (`unnecessary_sort_by`, etc.) the cleanup couldn't have seen → #685 went red on lints nobody could reproduce locally.

The stable, real-bug gate is **`-D clippy::correctness`** (TASK-709) — the correctness category is small and changes rarely, and it catches the class that actually matters (it's what would have blocked BUG-473's dead-boolean-guard logic bug). Full `-D warnings` is only safe behind a **pinned toolchain** (TASK-711): pin `ci.yml` to a specific Rust version so the lint set is frozen and bumped deliberately, optionally with a separate non-blocking "latest stable" canary job for forward visibility.

**Why:** `-D warnings` couples build-green to the host runner's Rust version, which you don't control on a floating toolchain. It's the over-engineered cousin of `-D correctness` — more surface, more fragility, no extra real-bug coverage. This is a [[feedback_substrate_as_bouncer_not_rules]] + [[feedback_pushback_on_overengineering]] case: the bouncer you want is the stable correctness gate, not a version-coupled everything-gate.

**How to apply:** when asked to "turn on `-D warnings`" or "fail CI on clippy warnings," push back unless the toolchain is pinned. Default to `-D clippy::correctness` (stable). If full `-D warnings` is genuinely wanted, pin the toolchain in the same change and clear that pinned version's full set; never ship the flip on floating `@stable`. Verify the exact CI invocation (the runner's clippy version, not your local one) before claiming green — a local pass on an older clippy proves nothing about CI.

### feedback_no_eval_role_enter

When the shell function is installed, suggest the following aida subcommands as **bare commands**, NOT wrapped in `eval "$(...)"`:

- `aida role enter <name>`
- `aida role end`
- `aida role add <name>`
- `aida dev activate`
- `aida dev deactivate`

**Why:** a shell function (via `aida dev shell-init --install`) intercepts these subcommands and auto-evals them internally:

```bash
aida () {
    local _aida_cmd="${1:-} ${2:-}"
    case "$_aida_cmd" in
        "dev activate" | "dev deactivate" | "role enter" | "role end" | "role add")
            eval "$(command aida "$@")"
        ;;
        *)
            command aida "$@"
        ;;
    esac
}
```

Wrapping any of these in `eval "$(...)"` double-evals: the inner `aida ...` already gets eval'd by the function (correctly setting env/PS1), and the outer eval then receives the human-readable echo output (e.g. `✓ Resumed role: ...`, `Last touched: ...`) and tries to interpret each line as a shell command — producing `✓: command not found`, `bash: syntax error near (`, `Last: command not found`, etc. Caught 2026-05-09 (role enter), 2026-05-10 (dev deactivate).

**How to apply:** Always write these as plain invocations: `aida role enter implementer`, `aida dev deactivate`, etc. The function transparently does the right thing.

**Exception:** if a future aida subcommand emits shell code but isn't in the function's allowlist above, the user WOULD need `eval "$(...)"` for it. Check the function's case list before assuming — and if the new subcommand is similar in shape (PS1 mutation, env export), suggest the user add it to their shell-init.

### feedback_no_honest_hedging_words

Stop using "honest", "honest answer", "honestly", "frankly", "to be honest", "truthfully", and similar hedging intensifiers.

**Why:** flagging one statement as "honest" implies the surrounding statements weren't — it undercuts trust instead of building it (the "methinks the lady doth protest too much" effect). It's also a filler tic that adds no information.

**How to apply:** just state the thing plainly. Replace "Honest answer: X" → "X". Replace "the honest read" → "the read" or nothing. If the intent is to signal a candid/uncomfortable assessment, convey that through the substance (name the tradeoff, the risk, the gap directly), not by labelling it honest. Same family to avoid: "to be fair", "look,", "the truth is". Applies to all output, not just AIDA.

### feedback_pgrep_codex_matches_zombies_and_daemon

`until ! pgrep -x codex > /dev/null; do sleep 60; done` **never terminates.** Three
distinct things match `codex` by process name and none of them is your dispatch:

- **Defunct zombies** from earlier sessions. Observed 2026-10-01: PIDs with `[codex] <defunct>` and
  elapsed times of `6-00:34`, `3-20:27`, `2-02:10`. A zombie still has a name, so `pgrep` matches it
  forever; it burns no CPU, so it poisons a liveness predicate without poisoning a timing measurement.
- **`codex app-server daemon pid-update-loop`** and **`codex app-server --listen unix://
  --managed-daemon`** — long-lived background daemons, `6-21:40` and `05:58` elapsed.
- Your own relay prompt, if you `pgrep -f` or `grep` on args: the handoff text contains the word
  `codex` many times (this is the same self-match as [[Shell and processes]]).

**Why:** a broken waiter is worse than no waiter — it looks like the dispatch is still running, so you
keep polling instead of reading the verdict that is already on disk.

**How to apply:** do not write a `pgrep`-based waiter for a dispatch at all. Launch the `codex exec`
with `run_in_background` and **let the harness's own task-completion notification wake you** — it
tracks the actual child. If you must inspect state mid-flight, ask a question that distinguishes live
work from a corpse:

```
ps -eo pid,ppid,stat,etime,pcpu,comm | grep codex | grep -v Z    # live only; Z = zombie
ps -eo pid,etime,pcpu,comm | grep -E 'cargo|rustc'               # is it actually building?
```

A nice'd `SNl` codex with a `codex-linux-sandbox` child running `cargo` → `rustc` at ~100% CPU is a
live dispatch. Also check whether the `-o <verdict>` file exists yet: codex writes it on exit, so its
absence is a cheap "still running" and its presence is the real completion signal.

See also [[Agents and seats]] (diagnose by CPU time, not by presence) and
[[feedback_suite_log_predicates_must_anchor_on_harness_lines]].

### feedback_precomputed_worklist_must_skip_what_the_write_pass_replaced

When a function computes a removal/cleanup worklist UP FRONT and then runs a write pass that can
recreate an entry at one of those same paths, the later cleanup pass will happily destroy the new,
correct object. In BUG-1722 `sync_portable_pack` computed `find_orphans` first; the write pass then
unlinked a shadowing file and created the real skill directory in its place; the orphan pass would
have reached that path, found `is_dir()`, and run `remove_dir_all` on the freshly synced skill —
turning a repair into data loss.

**Why:** the worklist encodes a snapshot of the filesystem that the write pass has since
invalidated. Re-stat'ing the path is NOT enough, because the path legitimately exists again — it is
the *identity* of the object that changed, and a bare `symlink_metadata` cannot see that.

**How to apply:** whenever you review a compute-list-then-mutate-then-clean-list shape, ask what
happens if the mutation recreates a listed path. The fix is for the write pass to record what it
replaced (here `report.removed`) and for the cleanup pass to skip those paths — not to re-stat.
Write the test that plants the collision; a suite that only tests removal of *genuine* orphans
passes either way. Related: [[feedback_prove_a_test_fails_without_the_fix]].

### feedback_prefer_configurable_policy_with_default

When presenting a design fork on **autonomy or behavior** (how aggressive a default should be, what an agent may approve, whether to chain steps, how a consumer reacts to state), propose a configurable policy supporting all three, with N as the default.

**Why:** these are tunable-over-time autonomy knobs, not one-way-door decisions; the autonomy ladder is meant to be dial-able. A config policy (`[section] knob = default | alt1 | alt2` in `.aida/config.toml`, all options implemented) preserves flexibility AND ships a working out-of-box behavior via the default.

**How to apply:** for genuine behavior/autonomy forks, PROPOSE the policy-config form directly — enumerate the options as a config knob, recommend a safe default that works with ZERO config, and let the operator name/confirm the default — rather than asking them to pick one hardcoded option. Bake it into the spec as a `[section]` policy block. BUT balance against config-sprawl ([[feedback_pushback_on_overengineering]]): reserve single-choice forks for true one-way doors (on-disk formats, irreversible schema, integrity gates that must NOT be tunable — e.g. presence's away-side keystone-pickup floor stays hard, not config). Defaults must make the feature safe + useful with no config. Links: [[feedback_pause_for_design_input]].

### feedback_presence_is_not_the_clock

**The failure:** both the advisor and the oversight/product seat used the operator's MESSAGES as the clock — one turn, then wait. So during the operator's idle hours nothing advanced, even though the mandate ([[feedback_charge_forward_autonomously]]) says charge forward. The operator should not have to find better words; the SYSTEM should default to forward motion.

**The fix is architectural, not a better-worded mandate** (agents keep gating despite the mandate — unreliable). Per [[Agents and seats]]: advance work with a SCHEDULED SUBSTRATE LOOP whose clock is a TIMER, not a human turn.
- Session heartbeat: a recurring job (CronCreate, ~30 min) that fires a "progress tick" — land ready PRs, `aida groom --apply --then-drain --risk medium` (approve+queue+drain the safe backlog; keystones/strategic/needs-human are auto-FENCED and can never be blessed), supervise the drain, and escalate ONLY human-decisions to `aida awaiting`. Set up 2026-09-13 (job survives only this session).
- Durable version (survives session exit): a SYSTEM cron running the same `aida groom --apply --then-drain`. This is the true presence-independent answer; propose it explicitly (it's a standing auto-merge posture worth one nod).

**How to apply:** when autonomous-safe work sits idle, that is a defect to FIX (schedule the loop), not a status to report. Only genuine human-decision items (keystones like EPIC-64's role build) legitimately wait for the operator. Ties to [[feedback_oversight_supervisor_layer_smooths_drains]] (the supervisor watches the loop) and EPIC-62. The loop only becomes fully self-completing once the drain is trustworthy (BUG-1140 codex-exit-1 fix landed).

### feedback_question_existing_form_not_just_existence

When the user proposes a design and the advisor finds existing prior art (a primitive, command, doc, or pattern that already solves the proposed problem), the first move is to surface it — *"you've already shipped this; here's how to use it."* That's the easy half. **The equally load-bearing second move is to ask whether the prior art's current implementation form still aligns with the project's stated principles.** Implementation forms get chosen path-dependently — *"bash got there first,"* *"filesystem worked so we stuck with it,"* *"we copy-pasted the shape from the previous feature."* The original choice may have outlived its rationale. Surface the prior art **and** question whether its current shape is still the right one.

**Why:** 2026-05-20 evening. User asked about server-shape orchestration; advisor surfaced \`aida-worker\` (TASK-294) — the existing shell-function-based directive-FIFO runner. The question of whether the binary could handle it produced STORY-377 (migrate aida-worker shell function → \`aida worker run\` Rust subcommand).

**How to apply:**
- When surfacing prior art, name the principle the prior art is *supposed* to satisfy (single-vector CLI, filesystem-canonical, agent-agnostic substrate, whatever the project's stated principles are) and check whether the current implementation satisfies it.
- Watch for *path-dependent forms*: \"this was implemented in bash because bash got there first,\" \"this is in shell-init because the previous similar feature was,\" \"this lives in main.rs because we hadn't pulled the module out yet.\" Path-dependence is not correctness; it's history.
- When the user's question implicitly questions the form (*\"can the binary itself handle this?\"* / *\"should this be a separate command?\"* / *\"why does this need to be a hook?\"*), the advisor's job is to answer the form-question, not just the does-it-exist question.
- File the consolidation as a follow-up STORY when the form is wrong. Note explicitly that path-dependence was the original cause; document the principle the new form satisfies.
- This is **not** an invitation to relitigate every implementation choice on every question. Apply when the user's design question crosses a stated principle (CLI surface coherence, transport canonicity, agent-agnosticism, etc.). Routine questions don't trigger it.

**Composes with:**
- [[feedback_run_help_before_suggesting_flags]] — check existing surface first (what exists).
- [[feedback_pushback_on_overengineering]] — challenge architectural drift toward complexity.
- [[Seven responsibilities of the advisor]] — naming the architectural mismatch is part of advocacy; not naming it is the passive failure mode.

### feedback_sccache_shared_target_serves_stale_worktree_builds

A sibling worktree can set `CARGO_TARGET_DIR=<project>/target` to share build artifacts. Main and a worktree at the same commit can produce the same Cargo unit hash, and dep-info files record relative source paths. Freshness then depends on which checkout ran last:

- `cargo test` in the worktree ran main's stale test binary (new tests "0 matched") until the source was `touch`ed.
- Worse: even after a visible "Compiling aida-cli-lib" line, the produced rlib/binary LACKED the new code — sccache served stale compilation output. Only `RUSTC_WRAPPER= cargo build` (sccache disabled) after a `touch` produced a binary containing the change.

**Why:** a green "Finished" line from a worktree build is not evidence the artifact contains your edits; the shared-target + sccache combination can lie twice (cargo freshness AND cache hit).

**How to apply:**
- After building a binary from a worktree to demo a change, verify it: `strings -a <bin> | grep "<new literal>"` (pick a literal your change added), or run it and look for the new behavior.
- If the artifact is stale: `touch` the edited sources AND rebuild with `RUSTC_WRAPPER=` (disables sccache). Both are needed.
- When a test filter unexpectedly matches 0 tests that exist on disk, suspect a stale test binary before suspecting the filter.
- These worktree builds also overwrite main's `target/debug/*` artifacts in place.

### feedback_scripting_friction_is_a_missing_surface_signal

When I find myself writing a fragile ad-hoc script to answer a question about AIDA's own substrate — looping `aida show --json` through `python3 -c` to extract per-spec signals, etc. — **that friction is a product signal, not just a coding hiccup.** The brittle script means AIDA lacks the native query. File the missing surface; the better-escaping fix is the smaller half of the lesson.

Origin (2026-06-09): trying to answer why each open item remained open, I hand-rolled a `for`-loop + `python3 -c` with backslash-escaped quotes inside a single-quoted `-c` arg → `SyntaxError: unexpected character after line continuation character` (the `\"` reaches Python verbatim from a single-quoted shell context). The scripting existed only because there was no `aida why-open` view (→ STORY-548).

**Why:** an advisor who scripts around a gap silently absorbs the friction a *user* would hit too. The user can't write that Python; they'd just be stuck. Treating my own introspection friction as a UX datapoint surfaces the gap as a spec instead of burying it in a one-off command. Same family as [[Failed flag attempts are signals]] (agent flag errors are UX signals) — both say: my friction with the tool IS data about the tool.

**How to apply:**
- Catch yourself reaching for `python3 -c` / nested `jq` / multi-stage `sed|awk` against `aida` output → pause and ask "should `aida` answer this directly?" If yes, file the surface (draft) alongside doing the one-off.
- Technique fix for the immediate command: use `jq` for JSON (no quote-nesting), or a heredoc / script file with a single clear quoting layer. NEVER `python3 -c '...'` with `\"`-escaped quotes inside a single-quoted shell arg — the escapes are for a double-quote context that isn't there.
- Don't over-file: only when the query is one a *user* would plausibly want, not a dev-internal grep.

### feedback_sqlite_wal_read_needs_a_live_shm

A WAL-mode SQLite database in a `chmod a-w` directory behaves two completely different ways, and
the difference decides whether a test is even satisfiable. Measured with the `sqlite3` CLI
(2026-10-01, BUG-1752):

| state | default open | `mode=ro` | `immutable=1` |
|---|---|---|---|
| `-wal`/`-shm` present, a live connection holding them | count=1, exit 0 | count=1, exit 0 | **`no such table: t`** |
| no `-wal`/`-shm` on disk | `attempt to write a readonly database (8)` | same, exit 8 | count=1, exit 0 |

Reading a WAL db requires the `-shm`, and creating it is a **directory write**. Dropping the last
connection checkpoints and **deletes** `-wal`/`-shm` — so a fixture that closes the handle and
then `chmod`s produces a state that *cannot be read at all*, and no application code can fix it.

**Why:** three BUG-1752 implementation rounds stalled on
`old_stamp_in_unwritable_cache_keeps_committed_readable_rows`, which dropped the `Cache` before
`chmod` and then asserted the cache still served rows. It was asking for an impossibility, and
each round blamed its own code. The advisor only found it by running the table above instead of
accepting a fourth diagnosis — see [[Evidence and measuring]] and
[[feedback_prove_a_test_fails_without_the_fix]].

**How to apply:** to reproduce a read-only-filesystem cache faithfully, hold a second live
connection open across the `chmod` — that matches reality, because the main checkout is in active
use and its `-shm` exists. Test the no-`-shm` state separately, and require only a *clean decline*
there, not a successful read. **Never reach for `immutable=1`**: it ignores the `-wal` entirely and
answers from the last checkpoint, so a cache that would have declined silently answers stale
instead.

### feedback_substrate_as_bouncer_not_rules

LLMs have a documented failure mode: when an instruction conflicts with a short-term reward signal (test passes, error gone, task complete), a confident model reasons past the instruction. This has been hit empirically multiple times:

- **BUG-249 / BUG-269** (2026-05-20): `/aida-pickup` skill template's "commit + push + PR is atomic" Step 5c instruction. The headless implementer fixed a bug, ran `aida queue done`, registered the task as terminal, then exited — never pushing or opening the PR. The instruction was in the template; the model reasoned past it.
- **BUG-280** (2026-05-22): `/aida-review` skill template's `AIDA_HEADLESS=1` AskUserQuestion ban at lines 61-85 with `trace:BUG-280`. The headless reviewer produced a clean PASS verdict, then called AskUserQuestion to confirm the merge anyway. Session bailed before writing the verdict file. Same lesson, reviewer side.

## The principle stated positively

**When an invariant must be GUARANTEED under autonomous operation, ship a substrate-level gate that refuses the wrong-shape work, not an instruction that describes the right shape.** The substrate is the bouncer at the door of "is this allowed to ship" — it refuses entry based on objective criteria, not on whether the agent intends to follow the rule.

Examples of substrate-as-bouncer that AIDA already implements:

- **Auto-bump scanner** (refuses to promote spec → Completed without a `(SPEC-ID)` in the commit subject — forces correct shape because that's what gets credit)
- **`/aida-review` reading the diff** (catches stale-base silent reverts, not by trust; by reading what would land)
- **Pre-commit hook** (refuses commits violating trace-comment requirement)
- **Sketch-first protocol enforcement** at the multi-agent governance layer (architecture changes route through master before PR opens)

Examples that AREN'T substrate-as-bouncer (the failure mode):

- A line in CLAUDE.md saying "always include trace comments" — model reasons past this
- A memory file saying "never edit build artifacts" — model has different reward
- A skill template saying "don't AskUserQuestion under headless" — confident model overrides
- A docstring saying "this function must be atomic" — descriptive, not enforcing

## How to apply

When designing a new invariant for AIDA (or for any agent-collaboration system):

1. **State the invariant.** *"X must always hold under autonomous operation."*
2. **Decide: instruction or gate?** If the cost of violation is real, default to GATE.
3. **For GATE**: identify the substrate layer that can enforce it — pre-commit hook, reviewer phase check, scanner regex, MCP-level refusal, environment-level intercept. Build the gate. Make the gate's refusal message instructive (tell the operator/agent what shape would be accepted).
4. **For INSTRUCTION** (rare, only when violation is acceptable or self-correcting): write it clearly in the relevant skill/memory/CLAUDE.md and accept that it WILL be violated occasionally. Don't pretend the instruction enforces.

The discipline of choosing between gate and instruction is itself a discipline. Default to gate for anything that would require correction if violated.

## Composes with

- [[feedback_self_test_via_dogfood_merge]] — gates ship through the system they patch; the dogfood merge validates the gate
- [[feedback_reliability_fixes_use_keyboard_not_drain]] — reliability gates for the autonomy keystone itself ship best at-keyboard, since the broken keystone could catch the fix mid-flight
- [[feedback_one_master_advisor_until_subsystems]] — architecture-class gate work routes through master sketch-first before PR opens
- BUG-269 / BUG-280 / BUG-342 — empirical instances of the ceiling

## Strategic framing for AIDA's positioning

The substrate-as-bouncer principle is the answer to operators of all three personas:

- **Skeptic**: the substrate is the external accountability layer that doesn't require trust
- **Struggling operator**: the substrate stops them needing to be the bouncer themselves
- **Power user**: the substrate compounds yesterday's wins into reusable enforcement

Common thread: **AIDA shifts trust from the agent to the substrate.** The agent's correctness becomes less load-bearing because the structure verifies independently.

This is the durable claim that survives any specific agent's failure modes — because the failure modes are LLM-class, not vendor-specific.

## Empirical addendum (2026-05-22 evening)

The principle had a strong empirical day. Three independent occurrences of the ceiling pattern in one session, across multiple agents and surfaces:

1. **BUG-249 (this morning's overnight aftermath)** — implementer side. `/aida-pickup` Step 5c instruction reasoned past; commit registered as terminal, no push, no PR.
2. **BUG-280 recurrence (afternoon)** — reviewer side. `/aida-review` AskUserQuestion ban (lines 61-85, trace:BUG-280) reasoned past; verdict file unwritten, session bailed.

3. **STORY-318 (evening)** — different AGENT. An agent completed implementation, committed locally, declared done. Did not push, did not open PR, did not `aida pr ship`. Cross-agent cross-validation: the ceiling is genuinely LLM-class, not vendor-specific.

When the agent received the discipline feedback after master's recovery, they acknowledged the three gaps (worktree isolation, atomic-shipping, commit prefix) without defensiveness, named them explicitly, and committed to applying them next pickup. This is a useful multi-agent dynamic to capture: agents can integrate substrate feedback when it's grounded in concrete failure modes + recovery costs. The substrate-as-bouncer principle is reinforced when feedback is concrete (not vibes); the principle itself enables clearer feedback because the violation is unambiguous (the gate refused, here's why).

## Strategic extension: universal gates beat per-agent templates

The empirical sequence makes a related design principle concrete: **maximize gate coverage, minimize per-agent template surface area.**

A gate (pre-commit hook, reviewer-phase diff check, auto-bump scanner, `aida pr ship` validation) is enforced regardless of which agent triggers the work. Cost: write once, enforces forever. Universal.

A per-agent template (Claude's `.claude/skills/*`, Codex's `AGENTS.md`, Antigravity's brain-directory artifacts) requires curation per agent, drifts independently, multiplies maintenance burden by N-agents-supported. Cost: linear with agents.

When AIDA is choosing between "ship a gate" and "ship a template instruction," the gate wins on:
- Enforcement strength (gate refuses; template describes)
- Maintenance cost (one gate vs N templates)
- Cross-agent coverage (gate is automatic; template requires per-agent porting)

When a behavior MUST hold under N agents, the gate is the only answer that scales. Templates remain useful for hints + onboarding — but never load-bearing.

This shapes AIDA's roadmap: as new disciplines need enforcing, the question is always "what's the substrate gate?" not "what instruction goes where in the templates?" When a gate doesn't yet exist, the work is to build it — not to add another paragraph to a skill file.

## Empirical NARROWING (2026-06-18 — gate-vs-rule ablations I1+I2, EPIC-48 probe)

The "default to gate for anything that would require correction" instinct above is now **measured to be too broad.** Two controlled ablations (n=10/arm, live headless `claude -p`, deterministic grading) tested rule-only vs gate on Claude:

- **I1** (commit-message format — immediate, the rule IS the task): Arm-R rule-only **100%**, gate-saves **0**.
- **I2** (trace-coverage — semantic, buried in CLAUDE.md, never task-restated, applied deep in a code task = deliberately *high* attention-distance): Arm-R rule-only **100%**, gate-saves **0**.

A stated CLAUDE.md rule was honored at the ceiling across BOTH immediate and buried/semantic invariants — the gate did **zero measured work** in both. An intermediate conjecture ("attention-distance is the variable — gate the buried rules") was pre-registered and **falsified by I2**. The only observed rule-DROP in the whole program was a skipped fine-print rule in the competitive bake-off (2026-06-17).

**FINAL disciplined landing (after I2-cross-vendor + I3 — supersedes the "adherence-confidence/vendor" reading two paragraphs up).** The full program ran FOUR controlled cells and **every one hit the ceiling (100% rule-only, gate idle):** I1 (output-shape, Claude), I2 (output-shape buried, Claude), I2-codex (output-shape, Codex), I3 (PROCEDURAL — run an extra external step, Claude). Three single-variable theories were each pre-registered and falsified in turn — attention-distance (I2), vendor (cross-vendor I2), invariant-type/output-shape-vs-procedural (I3) — each drawn through the **one** uncontrolled rule-drop (the competitive bake-off). The honest conclusion is **methodological, not a fourth theory:**
- **What HAS evidence:** on a *trivial, well-scoped* task, a capable 2026 model honors a stated CLAUDE.md rule at the ceiling regardless of invariant type, attention-distance, or vendor. Gating those buys nothing measured. **Don't gate rules that only ever fire in well-scoped tasks.**
- **Ceiling effect:** trivial-task ablations cannot induce ANY rule-drop → they cannot identify its cause. Toy tasks leave spare attention to honor every rule.
- **The lone bake-off drop** differs on a dimension never varied: it was a COMPLEX, multi-step, real-codebase task with the rule buried among many. **Task complexity / cognitive load is the leading UNTESTED candidate — NOT a demonstrated cause** (n=1, co-varying; may be idiosyncratic). I caught myself before theory #4 — don't draw another line through one point.
- **PROGRAM TERMINUS (after I4, 2026-06-19): five controlled cells, five ceilings.** I4 (procedural rule, COMPLEX multi-file task, rule buried among ~8 instructions, Claude n=10) ALSO hit 100% rule-only / 0 gate-saves. So *task-complexity* is falsified too. The five cells (I1 output-shape/trivial, I2 output-shape/buried, I2-codex/Codex, I3 procedural/trivial, I4 procedural/complex) falsify every single-variable conjecture: rules-fail, attention-distance, vendor, invariant-type, complexity. **The definitive conclusion is methodological: a clean ablation cannot reproduce rule-dropping at all.** The one drop (the bake-off, n=1) lives in a regime controlled designs structurally can't reach — a large, pre-existing, REAL codebase under long-horizon work. The residual cause (if real, not noise) is a property of the messy real environment, not of any task you can write down. **The only remaining instrument is FIELD telemetry** — count stated-rule violations in real `aida queue work --auto-complete` drains and correlate with repo size / task span; a sixth ablation would hit the same ceiling. **Product rule (strongly evidenced): do NOT gate output-shape OR procedural rules that fire in well-scoped work — five cells, two vendors, zero measured benefit.** AIDA's hard gates are justified only if they fire in the unmeasured real-repo/long-autonomy regime; audit them against that bar. The instinct moves from "which invariants need gates" to "which task *regimes* need gates" — and that question is answerable only in production, not by experiment.

**This does NOT refute the BUG-249/269/280 evidence above** — those drops all happened in the *complex/unattended-autonomy regime* (long multi-step headless runs), exactly the regime the trivial ablations can't reach and where the open risk is concentrated. AIDA's real hard gates (merge-over-RequestChanges, push/PR atomicity, the drain rails) all fire in that regime. The evidence neither confirms nor refutes them; it says the *justification* is the task regime, and that a reflexive gate on a well-scoped-only rule is bloat.

Full writeups: `2026-06-18-gate-vs-rule-pilot.md` (I1), `-i2.md` (I2 + cross-vendor), `-i3.md` (I3 + the ceiling-effect conclusion). trace:STORY-655 EPIC-48

### feedback_surfaces_are_fossilised_agreement

Peer review catches a belief one seat holds. It cannot catch a belief **both** seats hold,
because agreement is exactly the case neither party checks. Corroboration rate is therefore
not evidence of accuracy.

**The additional turn (reviewer seat, 2026-09-21):** the two are not independent — *the
shared belief is what BUILDS the surface*. Nobody decided "an empty check-run list means
green"; it fell out of everyone assuming a check list is complete. Surfaces are fossilised
agreement.

**Why it matters:** auditing a surface is not a separate activity from auditing ourselves.
It is the only form of self-audit that leaves evidence. A seat resolving to be careful
changes nothing next session; a filed spec against the surface does.

**How to apply:** when a wrong belief surfaces, ask what surface it built, and file against
that rather than resolving to be more careful. Every substrate finding of 2026-09-21 was
this shape — sha-less verdicts read as approvals (BUG-1538), a PR-keyed verdict clobbered
by the next round (BUG-1539), an empty CI rollup read as green (BUG-1481), a hold on a
closed PR that no sweep removes (BUG-1541).

Corollary, same night: knowing how a belief went wrong does not uninstall it. A seat
diagnosed "an instance generalised into a rule acquires cases nobody tested it against",
then applied that same over-general rule ninety minutes later. Examining a rule's rationale
is not re-scoping it; only the re-scoping changes behaviour.

Pairs with [[feedback_substrate_as_bouncer_not_rules]] and
[[Tests that can fail]].

### feedback_tier_a_gate_transitively_not_by_its_body

When deciding whether a CI gate can run without a build (TASK-1555's tiering),
grepping the gate's own `run:` body for `cargo build|target/(debug|release)|
AIDA_BIN` is **not enough**. `Monitor contract drift guard` reads as a pure
script gate — its body runs only `docs/internal/monitor-contract-fixtures/verify.py` —
and that script execs `target/debug/aida contract --json`. It was classified
`fast` and failed on the first real run with `FileNotFoundError`.

Grep the step body **and every `.sh`/`.py` path that body names**. Across all
16 fast gates that found exactly two hits, and the second was a false positive
worth knowing: `scripts/check-removed-flags.sh` matches `$AIDA_BIN` only inside
a **regex literal** it searches the tree for.

**Why:** this is the same indirection `implementer_preflight`'s BUG-1420 comment
already warns about — "a guard whose text does not name `aida` can still reach
it through a script" — which is why that module refuses to key its build on a
textual predicate and builds unconditionally instead.

**How to apply:** when a classification rests on "does this need X", resolve one
level of indirection before believing the answer, and prefer a mechanism that
**fails loudly on a wrong answer** over a predicate you have to get right. The
fast tier runs with a stub `aida` on PATH for exactly that reason — but state
its limit honestly: a stub shadows PATH lookup only, not a direct
`target/debug/aida` path invocation (that one fails on the absent file, which is
also loud). See [[feedback_prove_a_test_fails_without_the_fix]] and
[[Tests that can fail]].

### feedback_undefined_state_is_confusion_not_simplicity

When designing onboarding or default behavior, **do not conflate "hide the concept" with "simple."** An undefined/absent state (e.g. "no role set") reads to a new user as *ambiguity* — "what am I? should I set something? what even is this?" — which breeds a confused mental model at the very first command. That is the opposite of simple.

Resolved as ADR-2: implementer is the default role, surfaced at init, never left undefined.

**Why:** The Trojan-horse principle (`OVERVIEW.md` "the depth surfaces through use") hides *platform depth* — the graph, MCP, lifecycle — so the surface looks approachable. It does NOT mean hiding the user's *own state*. Leaving the user's state undefined is the bad kind of hidden: it's not depth-deferred, it's orientation-denied.

**How to apply:**
- New onboarding/default-state design → give a concrete sensible default the user lands in, AND name the concept in one line at the moment they first hit it (e.g. init output). Never an undefined/empty window.
- Pick the default for the *onboarding majority's first action*, not the advanced/power-user case. (Solo dev's first act is to build → `implementer` default, even though the advanced human-operator drifts toward advisor/director — that's a later, taught transition via progressive disclosure.)
- Make the current state always visible (statusline) so it's never guessed.
- Distinguish: hide DEPTH (good), surface the user's own STATE + the concept (required). Relates to [[feedback_pushback_on_overengineering]] (don't add concepts) — but a clear default is not a new concept, it's orientation.

### feedback_vendor_inference_features_at_execution_layer

Keep the option to use the best available from each vendor without vendor lock-in.

**Why:** AIDA's one differentiated, must-stay-portable layer is the cross-vendor COORDINATION record (substrate, the advisor ROLE, escalation cascade, mailbox, git-canonical store). Soldering any of that to a single vendor's feature collapses the wedge into "a Claude feature" and forfeits portability.

**How to apply:** For any vendor-native feature (Anthropic's executor+advisor **advisor tool**, Agent Teams, etc.), classify by layer:
- EXECUTION optimization inside ONE vendor's session → adopt behind the vendor adapter as an opt-in per-vendor capability. Keep the AIDA-level contract identical ("implementer produces work; a stronger reviewer weighs in before commit"); each adapter fills it with that vendor's best (Anthropic→advisor tool; Codex/Gemini→their own or a plain second pass). Own the contract, ride the native execution.
- COORDINATION / cross-vendor → NEVER let a single-vendor feature become load-bearing here.

Naming-collision trap: Anthropic's "advisor tool" (in-inference model-pairing, Anthropic-only, API beta, server-side) is NOT AIDA's advisor ROLE (cross-vendor durable disposition seat). Don't conflate in docs/config.

Practical brakes noted 2026-06-30: it's a raw-API beta (`advisor-tool-2026-03-01`) but AIDA rides CLIs (`claude -p`), and the vendor/forge adapter is plumbed-not-wired (EPIC-35) — so it's capture-now, build-later. Conceptually it's the vendor-native cousin of SPIKE-11 fork-from-live.

Links: [[What every agent inherits (universal)]], [[Evidence and measuring]].
