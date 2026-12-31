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

### feedback_agy_dispatch_policy

**Policy (operator-approved 2026-05-30):** every AGY dispatch runs under three standing gates:

1. **Draft-for-review-only.** AGY output is never auto-merged. A master/advisor verdict is mandatory before any merge.
2. **Cross-validate every ship** against an existing spec's acceptance or another agent's implementation (substrate-as-bouncer at PR-open): check **provenance/novelty** and **verify factual/substrate claims against the store, not plausibility**.
3. **Constrain briefs to mechanical / bounded-acceptance work** — no design judgment, no substrate-property assertions, no docs that make factual claims about the system. The lever is verification intensity + scope, not task type.

**How to apply:** when routing work to AGY, keep briefs mechanical/bounded; at PR-open, run the cross-validation (provenance + fact-check) before any merge; never auto-merge AGY output.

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
- **Spread across vendors** — a single vendor/MCP outage must not stop everything. Honor per-vendor policy ([[feedback_agy_dispatch_policy]]: AGY = draft-for-review + cross-validate + mechanical/bounded; Codex sandbox posture).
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
