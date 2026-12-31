# Workflow patterns

Two recurring patterns trip up AIDA sessions: how an autonomous-loop prompt
is phrased, and how "next steps" UI is shaped. Both are easy to get subtly
wrong.

## `/goal` prompt phrasing

A `/goal` autonomous-loop prompt has two failure modes, both phrasing bugs:

### Use real command flags only

The `/goal` completion evaluator may match literal command strings against
the session transcript. If the prompt names a flag that does not exist
(`aida queue work --next` — there is no `--next`; the no-arg form picks the
queue head), the evaluator keeps looking for a command that never runs and
refuses to declare the goal complete.

**Before writing a flag into a `/goal` prompt, verify it with
`aida <subcommand> --help`.**

### The mechanism clause shapes the workflow

The verbs in the prompt decide how handoffs route. Pick deliberately:

- **Reviewer-honoring drain** (implementer ships → reviewer reviews):
  `commit + push + open PR + aida session end <ID> --yes` — `aida session end` queues
  the PR for the reviewer. Use the full session ID from this pickup or
  `aida session leases`. Check for success before continuing. On failure,
  stop and report.
- **Self-merge drain** (no reviewer): `commit + push + PR + autonomous-merge
  each` — this bypasses the reviewer queue entirely.

Match the termination check to the mechanism: `until aida queue list shows
no items routed to implementer` works when items leave the queue via merge
or session-end.

Reference phrasing for a reviewer-honoring implementer drain:

```
/goal drain the implementer queue, one item per session via `aida queue work`
      (the no-arg form picks the queue head),
      commit + push + open PR, then run `aida session end <ID> --yes` with the full
      session ID for this pickup (printed at pickup or listed by `aida session leases`).
      Check that it succeeded before picking up the next item. If it fails, stop and report.
      Continue until `aida queue list` shows no items routed to implementer
```

## Parallel choices vs sequential steps

"Next steps" / "what to do next" UI splits into two shapes that need
different formats. Conflating them produces self-contradictory specs.

| Shape | The user… | Right format |
|-------|-----------|--------------|
| **Parallel choices** | picks ONE of N complete next-actions | a Path / What / Why **table** |
| **Sequential steps** | does ALL of them, in order | a **numbered list** with flow arrows |

The discriminator: *"if the user does nothing, does the workflow still
progress?"*

- Yes (passive flow) → sequential steps; numbered list.
- No (the user must choose) → parallel choices; table.

Examples — parallel: an end-of-session menu (continue / open PR / pause —
pick one). Sequential: a post-merge hint (`merge` → `pull` → `build` — do
all). Do not cross-reference one spec's format from another unless the
shapes genuinely match.

## Planning-pass discipline (don't leave untracked plan files)

A "planning pass" — a loop of `/aida-plan <SPEC>` over several queue items, run
from the main repo — writes one plan file per spec. If those land directly in
`docs/plans/` as **untracked** files, a later implementer's PR that lands its own
plan at the same path makes `git pull --ff-only` abort:

    error: The following untracked working tree files would be overwritten by merge:
        docs/plans/2026-05-19-<spec>.md

**Rule:** a planning pass writes drafts to `docs/plans/_draft/` (gitignored —
scaffolded by `aida init`). Promote a draft to `docs/plans/<name>.md` only when
it's adopted (and commit it as part of that work). Never leave generated plans
untracked in `docs/plans/` — they become a merge landmine for every later PR.
trace:TASK-383 | ai:claude

## Markdown hard line breaks in `docs/plans`: use `<br>`, not trailing spaces

A repo-wide `git diff --check` treats trailing whitespace as an error,
but two trailing spaces at end of line are also the documented markdown
way to force a hard line break inside a paragraph — indistinguishable
to the check from stray whitespace. This produced two review rounds
with opposite correct answers (fix it vs leave a merged doc alone)
because the convention had never been decided.

**Rule: use an explicit `<br>` for a hard line break in `docs/plans`,
never trailing spaces.** It survives `git diff --check`, renders
identically, and keeps the check meaningful everywhere instead of
carving out an exemption. A blank line inside a fenced code block is
not a hard break and should just have its trailing whitespace
stripped, not replaced with `<br>`.

(The alternative — exempting `docs/plans` from the check — was
rejected: it's simpler, but it makes the check meaningless for the one
tree where whitespace hygiene is otherwise hard to police.)

trace:TASK-1422 | ai:claude

## Recursive-failure-risk fixes use the keyboard, not the drain

A fix to the **autonomy machinery itself** — the orchestrator, lease
management, the reviewer/implementer phase enforcement, merge/CI/drain
plumbing — must NOT be shipped through an unsupervised `--auto-complete
--no-human` drain. The reason is recursive: the fix rides *through* the very
system it repairs, so if that system's current failure rate is non-trivial,
the fix gets caught in the same failure it's meant to remove — and a headless
drain has no human to recover it. You can spend a night watching a reliability
fix fail to merge because of the bug it fixes.

**Rule of thumb — sort the work by what it touches:**

- **Touches the drain's own correctness** (orchestrator, leases, phase
  transitions, merge/pull/build plumbing, anything whose failure would *abort
  or corrupt a drain*) → ship it **at the keyboard**, supervised, via
  `--zen --auto-complete` with a human (or live advisor) watching. The fix
  still exercises the real path (strongest validation — see
  `substrate-as-bouncer.md` on dogfooding the system you're fixing), but a
  human catches the recursive failure the first time it bites.
- **Touches anything else** (a CLI papercut, a display bug, docs, a new
  read-only surface, a self-contained feature with small blast radius) → fine
  to drain unsupervised.

This refines the general "dogfood your fix through the system it fixes"
instinct: dogfooding is right, but for the *recursive-failure-risk* subset you
do it **watched**, not overnight. The supervised loop still counts as
autonomous work — the only thing excluded is the *unattended* `--no-human`
drain of a fix to the unattended drain.

## Goals and prompts

- A bug report often names the right place but not every step: before you hand out the repair it proposes, follow the code from what the person sees to the place it blames, and afterwards check that the reported symptom is gone.
- In a finding or a brief, list every place that has the fault, and word the acceptance so that it covers places nobody has found yet; if you name one example, exactly that one gets repaired.
- Before you file something as new or missing, search the code, then the specs with `aida search`, the rejected and completed ones too. Search with the words of a possible fix as well as with those of the symptom, because finished work is described by its fix.

For the repair rule, see [Reviews](#reviews).

## Evidence and measuring

- Two agents that agree after looking at the same file, program or output are one observation, not two; before you count agreement as proof, measure once more from a fresh source.
- To claim that a certain rule or setting causes something, take it away and look again; a tool that names one matching rule does not say that no other rule would do the same.
- An empty result and a failed query look the same: check the exit status, report "query failed" separately, and never let an error handler return zero as if it had measured.
- An explanation that fits is not yet the cause: ask where else it predicts a failure, and look there, first of all at the last run that passed. When you confirm the diagnosis of somebody else, say whether you checked that the mechanism exists or that it caused this event.

## Tests that can fail

- A check that compares two things must fail when one of them is missing; prove that by deleting the thing, because "I could not look" must never be shown as "all is well".
- Before you loosen an assertion, find the other one in that test that would still catch the fault, and name it in a comment; if there is none, the test can no longer fail for its reason, however stable it looks.
- When a test seems impossible to make fail, undo exactly what it is meant to protect and run it; if it still passes, it proves nothing.
- A check that a generated file is up to date must delete the file, generate it and then compare; if it only generates over the old file, it also passes when the generator never ran.

## Reviews

- A check that is still running is not a pass: wait for it, or write "result not read" in the handoff, so that nobody builds on a failure.
- The implementer shows both directions: a test fails without the change, and a test fails when the new rule accepts or refuses too much. The reviewer measures whether the claims about the change are true. Neither can do the part of the other.
- Green checks are no answer to a review finding: the tests often share the fault, so a finding is closed by a change or an argument.
- Ask for a repair at the one place all paths go through, or by a rule ("every status that is not final"); a list of places to patch leaves the fault for the next path somebody adds.

For the list of affected places, see [Goals and prompts](#goals-and-prompts).

## Shell and processes

- Before you pass the content of a file to a command that overwrites something, check that the file exists and is not empty: if the step before failed, empty text replaces the good one.
- Before you confirm, clear or approve something for somebody else, read the newest entries on that spec (`aida show <ID> --comments`): if the action is already recorded, stop.

## Agents and seats

- Write the spec before you start work on a new theme, and do not stretch an old spec over it: a trace comment that names the wrong spec misleads everyone who later asks why the code is there.
- File a problem when you notice it and say what you filed; "worth noting" without a filed spec or finding is lost when the session ends.
- Say for each claim whether you checked it yourself or another agent reported it, and repeat the check yourself before a decision rests on it.
- When you are asked to work down the backlog, `aida why <ID>` decides whether a spec is ready, not your feeling: "low priority" and "only a follow-up" are not blockers.
- When you have handed over, end your session: an idle one keeps its leases and its checkout, and others wait for it.
- A living process is not a working agent, because a finished agent can wait at its prompt for hours: judge by new output, commits or processor time.

## Talking with the person

- Put text that the person should paste or run into a block of its own, say above it for whom it is, and keep your reasons outside, so that nobody has to ask which part to use.

## Migrated Lessons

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

### feedback_instruments_that_cannot_see_themselves

2026-09-20: the advisor amended my claim that "every failure in the loop tonight was information lost between hands" — true for failures OF THE LOOP, false for a second family with no handover in it at all:

- the untraced-criteria gate whose own criteria were untraced
- the merge-hold that shipped over a merge-hold
- the batch reporter blind to its own current member
- the thread-detachment fix whose guard substring-matches its own bail message
- (added same day) the portability ratchet, which exists to catch Linux-only assumptions at PR time, and had no rule for the Linux-only assumption that held the cross-platform nightly red for three nights (BUG-1453: a `#!/usr/bin/env bash` fake `gh` binary unrunnable on Windows)

**Why:** these are not communication failures and no amount of better briefs or handover discipline prevents them. The instrument is pointed outward; its blind spot is itself. They are also cheap to find once named — the question "what would this guard say about its own implementation?" is one pass over the new code.

**How to apply:**
- On any new gate, ratchet, linter, reporter, or guard: run it against its own source and its own output before declaring it done.
- Phrase the acceptance criterion so the instrument is inside its own scope ("the ratchet has a rule for every class it claims to cover, including ones introduced by this PR").
- Scope generalisations carefully: "every failure OF THE LOOP" is true and load-bearing; "every failure" is false because this family exists.
- The sharpest specimens are the ones where the charter and the miss are the same sentence — those are worth filing as their own spec, not folded into the thing that exposed them.

Related: [[feedback_substrate_as_bouncer_not_rules]], [[Evidence and measuring]], [[feedback_verify_lore_against_code_not_docs]].

### feedback_local_time

Render timestamps in the user's local timezone for any human-facing output (`aida --version`, `aida status`, `aida list`, comment headers, "edited at", recent activity, etc.). Reserve UTC for machine-parseable surfaces (YAML on disk, oplog entries, JSON exports) where stable time is required.

**Why:** the user reads CLI output, not UTC offsets — a timestamp like `2026-05-09T19:18:29Z` forces mental conversion every time. Surfaced 2026-05-09 when the version banner showed UTC during a walkthrough.

**How to apply:** when displaying a `DateTime<Utc>` to the terminal, convert via `.with_timezone(&chrono::Local)` or use `Local::now()` directly. Keep the on-disk representation UTC; only the *display* is local. If unsure whether a path is human-facing or machine-facing, prefer local for `println!`/`eprintln!` and UTC for serializers.

### feedback_mark_relayed_operator_decisions_as_unverifiable

2026-09-19: I asked the advisor to merge a held PR, giving "the operator is at the keyboard now and has agreed to this route" as the satisfied condition. They merged — but on the technical merits, and recorded in the ledger that they had NOT witnessed an approval. Their point: "a relayed 'he agreed' is the one kind of claim I cannot check, and it is the kind that most changes what an agent will do."

I had relayed operator decisions to them a dozen times that day — a requeue delegation, a draft-by-default filing rule, a two-lane cap on fanout — and presented each as fact rather than as relay. All were true, which is exactly what makes the habit dangerous: it works until the once it does not, and the receiving agent has no way to tell those apart.

**Why:** every other claim between agents is checkable — a PR state, a test result, a file's contents, a lease. Operator intent is the only input that arrives solely through another agent's word, so it is the only place where a mistaken or stale relay propagates unchallenged. It is also the highest-leverage input, because it overrides a seat's own judgement.

**How to apply:**
- Mark it: "relayed, unverifiable from your side" on anything resting on the operator's word rather than something the recipient can inspect.
- Prefer the checkable form. "The hold's condition is met" invites verification; "he said go ahead" does not.
- Expect a peer to act on merits anyway and record the distinction — that is correct behaviour, not distrust, and should not be argued with.
- Watch for staleness as much as accuracy: an operator decision from four hours ago relayed as present-tense consent is the likelier failure than an invented one.
- The same applies in reverse: when another agent relays operator intent to you, act on the merits and say in the record what you verified versus what you were told.


**2026-09-20 — the same rule in the RECEIVING direction, which I did not have.** The operator pasted text prefaced "reviewer has this output", containing three items. I treated the attribution as given, acted on two, and mailed the reviewer a correction for a finding they had never made. They replied that two of the three were not theirs, and checked before saying so: `aida ps` showed 0 running sessions and 8 stale-hidden, so a dead seat sharing the `claude-reviewer-1` alias could have produced them — established as possible without asserting it. Neither of my actions happened to depend on the attribution, which was luck rather than care.

This is TASK-845's alias-folding problem from the other side: identity folding makes two seats indistinguishable in the record, so a claim gets attributed to whoever currently holds the name.

**How to apply (receiving):**
- Relayed output is data with an *unconfirmed* author. Before reasoning from "seat X thinks Y", confirm X said it — ask X, or find it in X's own artifacts (their specs, comments, verdicts, mailbox messages).
- Never send a correction addressed to a claim you only know by relay. Being told you said something you did not is worse than being told you were wrong.
- The content can be sound while the attribution is false; evaluate them separately and say which you are relying on.
- When a seat denies authorship, ask the relayer where it came from rather than assuming an alias collision — a dead seat and a third source are different problems.

Related: [[Agents and seats]], [[Shell and processes]], [[feedback_stay_in_the_active_session_role]].

### feedback_multi_agent_budget_dispatching

Multi-agent AIDA projects look like a horsepower problem — more agents, more work shipped — but they're actually a budget problem too. Each agent has independent rate limits and credit pools that the operator + master advisor must coordinate against. Ignoring budget-awareness in dispatch decisions leads to predictable stalls and surprised "agent dropped out mid-task" events that look like agent failure but are actually budget exhaustion.

## Empirical instances 2026-05-23 evening

- **Antigravity** hit its hourly limit and paused mid-implementation of TASK-503 + BUG-367. Both shipped after limits reset. The pause looked like "agent stuck" until the user revealed the budget constraint.
- **Web `/ultraplan`** approached its usage limit during STORY-444 plan generation; "Plan flow interrupted. Return to your terminal and retry" appeared with "Approaching usage limit" warning. Retry would likely consume more budget for a partial run.
- **Master + Codex (Claude)** have credit pools that, on heavy days, get measurable. The credit-burn night pattern (TASK-513) exists precisely because credit is finite per period.

The first two pauses surprised the master advisor mid-dispatch. The third is anticipated. All three are the same shape.

## How to apply

When dispatching work across agents:

1. **Spread architecturally-substantial work across multiple agents** when possible. If you have 4 large STORYs to ship and 3 capable agents, don't queue all 4 on Codex — distribute. This amortizes per-agent budget consumption.

2. **Keep a budget-status mental model per agent.** When the operator says "Antigravity has a smaller budget that resets hourly," that's load-bearing dispatch information. Don't brief Antigravity on a long-running task when budget headroom is low.

3. **Identify fallback paths for budget-stalled work.** If Antigravity drops mid-implementation, master can:
   - Wake them once budget resets
   - Take over their WIP (master ships their commit with co-attribution per `[AI:antigravity+claude]`)
   - Reassign to a sibling agent
   The decision depends on commit state + urgency.

4. **For the master/Claude budget specifically**: heavy /ultraplan + /ultrareview nights are credit-burn windows. Front-load high-leverage uses (substrate audit + planning of biggest specs). Don't burn credit on retries when fresh runs are available; don't burn credit on small specs when big ones are queued.

5. **When an agent's PR is in-flight and CI fails**, consider whether the agent is budget-available before assuming they can fix it. Web /ultraplan can't iterate if it's out of budget; sibling agent (Codex) is often the right next-step owner.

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

### feedback_mutate_both_directions_for_a_discriminator

When a fix turns on a **discriminator** — "is this state the result of *this*
run, or was it already there?" — one mutation proof is not enough. BUG-1769's
guard asked whether a spec advanced to `Done` during the run, and it needed two:

- **Mutation 1, remove the new read** (`current_status` forced to `None`): the
  three advance tests fail. This proves the success path is load-bearing.
- **Mutation 2, drop the comparison** (`(_, Some(now)) => is_finished(now)`,
  ignoring the entry reading): exactly the stale-Done control and the pure
  decision test fail, and the advance tests still pass. This proves the
  *refusal* is load-bearing.

**Why both.** The independent reviewer's only finding on BUG-1769 was that the
stale-Done control's observable result is identical to the pre-fix behaviour, so
on its own it cannot tell "the comparison is consulted" from "every `Done` spec
is refused". That is a fair reading of that one test. Mutation 2 is its answer,
and it is evidence a read-only reviewer can never produce for itself.

**How to apply.** Any time the fix is "distinguish A-caused-by-us from
A-already-there", write the mutation table before dispatching the review: one
row that kills the new behaviour, one row that kills the guard protecting the
old behaviour, and the expected pass/fail split for each. Then put it in the PR
body — it pre-empts exactly this nit. See [[feedback_prove_a_test_fails_without_the_fix]]
and [[Tests that can fail]]; do it with `cp` +
restore, never stash for a mutation proof.

### feedback_never_conclude_from_truncated_command_output

2026-09-20, reviewer seat. I broke this twice in one afternoon, the second time
within two hours of writing the rule into a spec myself.

## The two instances

**`| head -30` on `aida mailbox inbox`.** Polled the mailbox piped through
`head` for two cycles, then reasoned about why `aida awaiting` still showed
unread mail. The pipe was suppressing the watermark *write* — the messages all
displayed, so nothing looked wrong. Produced a real finding (the piped read
does not ack) but only after I noticed the filter was part of the instrument.

**`| head -8` on a set of exactly 8 matches.** Grepped for callers of
`acquire_review_lease_with_mode`, piped to `head -8`, saw eight test callers,
and told two seats "every caller is a test — the mechanism has zero production
callers." There were exactly 8 matches; the production caller at
`lib.rs:75583` was cut. The claim was false and both seats had to be corrected.

## The mechanical tell

**If the result has exactly as many lines as the `head`/`tail` limit, assume it
was truncated.** `head -8` returning 8 lines is the signature of a cut, not of
a complete set. It costs one re-run to know.

## How to apply

Before a shell result becomes a *claim* — a finding, a verdict, a message to
another seat — re-run it unbounded, or pipe to `wc -l` first and state the
count. Truncate freely while exploring; never while concluding. The trigger is
the moment the output is about to leave my head and enter someone else's.

## Why a written rule did not save me, and what that implies

I authored this rule the same afternoon, argued it should be binding acceptance
rather than a comment, explained to the advisor why mail was too weak a channel
for it — and then broke it twice while actively thinking about it.

The asymmetry the advisor named: **prose protects the reader who does not yet
hold the concept; it does not protect the author, who already holds it.** The
author is missing not the idea but the *trigger at the moment of action*. Same
day, the product seat's first verification attempt was inconclusive for exactly
the reason mine had been, and they did **not** report it as a refutation —
because the warning was written down. Prose stopped a repeat in a *different*
seat within the hour and did nothing for its own author.

So: reading a rule is not the same as being protected by it. For my own
behaviour this belongs as a habit at the command, or a harness-level guard —
not as another paragraph I will nod at.

**The compounding danger:** an interesting conclusion is precisely the state in
which re-checking feels least necessary and is most needed. I would not have
re-run that grep unprompted, because I had already drawn a conclusion from it
and the conclusion was interesting. Both times, the checker was someone else.

## 2026-09-20 evening, product seat: three MORE instances, and the tell above catches NONE of them

The rule was already written. I read it. I then did this three times in one
session, each with a mechanism the "lines == head limit" tell does not see:

- **`head -c 60` on merge-hold markers.** A BYTE cap, not a line cap. Showed the
  mode line and hid the verdict, so six PRs carrying CHANGES REQUESTED read as
  "six green PRs awaiting a click." Told the operator that. Wrong.
- **Counting `PhaseDonePr` events as rework rounds.** *No pipe at all.* The
  filter was semantic — I counted events of one type without checking whether
  commits landed between them. Three events became "three silent rounds"; a
  commit had landed 34 seconds before the third. Two silent rounds, then a
  success, which is a different diagnosis pointing at a different cause.
- **`awk 'NR>=3600 && NR<=3720'` over a match block.** A line WINDOW with a
  boundary I picked by eye. Reported four match arms; there are six.
  `Inconclusive` (3728) and `Held` (3753) fell 8 and 33 lines past my boundary —
  and those two are the *could-not-determine-what-happened* arms, exactly where
  the missing guard matters most. A fix written to my list would have closed the
  three safe arms, left the two dangerous ones open, and **matched the spec**, so
  two seats would have reviewed it as complete.

## The generalized tell: SMALL AND TIDY

The line-count signature only catches `head -N`. The thing common to all six
instances across both seats is: **a bounded view got reported as a complete set,
and the number came out small and round.** Six PRs. Three rounds. Four arms.
Eight callers. A truncated view never *looks* truncated — it looks like a clean
answer, which is why it gets reported rather than re-run.

So the trigger is not a pipe character. It is: *am I about to state how many
there are?* Any cardinality claim — every, all, only, N of them — is the moment.

## Concrete rule that would have caught all six

**An enumeration that will become a criterion, a finding, or a message to
another seat must be produced by an UNBOUNDED command over the whole artifact,
and I say which command.** `grep -n 'pattern' file` with no window and no head.
If the output is genuinely long, `wc -l` it and state the count — never sample
it and describe the sample.

Corollary for the semantic case, which has no pipe to notice: when counting
occurrences of X, state what would distinguish an X from a near-X, and check
that too. Counting `PhaseDonePr` events is not counting rounds; counting
consecutive observations is not measuring a rate
([[feedback_never_quote_a_rate_from_consecutive_observations]]).

## Corollary: the DECORATION is what escapes review

2026-09-20, product+reviewer. A false empirical claim ("the 419 are not legacy")
travelled into a spec, a PR body and a merged commit record unchallenged, while
the same PR's code got three substantive findings. The reviewer named why: they
reviewed the DIFF and read the PR body as *context* rather than as reviewable
content.

The sharp part: **the load-bearing sentence was checkable and checked; the one
nobody checked was the one nobody needed.** The decision (refuse to archive
unidentifiable rounds) rested on a narrow claim — every recent offender is
PR-keyed, eight named — which was true and verified. The broad 419 claim was
decoration bolted on for emphasis, and decoration is exactly what review skips,
because it is not what the change hinges on.

So: a prose claim with a NUMBER in it, in a PR body or spec description, is what
the next reader will believe about why the change was needed. It is load-bearing
for them even when it was decorative for the author, and it is usually cheaper to
check than the code is (this one took one command). Review it like code — and
when writing, prefer the narrow claim that actually carries the decision over
the broad one that merely impresses.

## A THIRD mechanism: a swallowed failure measures as ZERO

2026-09-20. Scanning the AIDA store for mojibake, my parsed-layer probe returned
`0/0` for five of six known-corrupted files, and I had a message half-written
reporting that as contradicting a colleague's measurement. The cause:

```
yaml.safe_load -> ConstructorError: could not determine a constructor for the tag '!Custom'
```

My code did `except Exception: blob = ''`. **A parse FAILURE was counted as NO
FINDINGS.** With a tolerant loader all six reported correctly (25 hits, matching
the file layer exactly).

So there are three ways a null result lies, and they need different checks:

| mechanism | the data | the fix |
|---|---|---|
| truncation | cut by a filter | re-run unbounded |
| **swallowed failure** | **never measured** | **distinguish "failed" from "found none"** |
| inflation | correct, but the sentence exceeds it | adversarial reader |

**The compounding case is the dangerous one.** Here two known defects composed:
a parser that fails on a large share of objects (a real tracked bug), plus a
bare `except`, produces a detector that reports exactly the affected population
as *clean* — output indistinguishable from a healthy store.

**Rules.** Never let an exception handler return an empty/zero measurement.
Count and list what could not be read, so coverage is visible in the output
alongside the findings. When writing acceptance for any scanner, require that
unreadable inputs are reported as failures, never as zero.

Unlike inflation, this one IS self-catchable — a zero where you expected six is
a violated expectation, which is exactly the trigger that fires (see the
reviewer's formulation in [[feedback_narrow_measurement_broad_claim]]). What
saved it was asking *why* the number was zero rather than what the zero meant.

## Variant: truncation that hides the tool's own WARNING, not data

2026-09-20. I ran `aida rel add TASK-1314 TASK-1313 --type related 2>&1 | tail -1`,
saw `Added relationship: ... --[Custom("related")]-->`, and started building a
finding that the CLI **silently** degrades an unknown type to `Custom`.

It does not. The full output is:

```
note: 'related' isn't a standard relationship type (parent, child, duplicate,
verifies, verified-by, references, blocked-by, blocks, superseded-by,
supersedes); created as a custom edge — graph traversals won't follow it.
Added relationship: ...
```

It names the valid set **and** the consequence. `tail -1` cut the warning and
kept the confirmation, so the tool's correction to me became invisible and its
absence became my finding. (Correct type here is `references`, which stores as
`References` — untyped `!Custom` edges are also what standard YAML parsers choke
on, so the degraded edge costs graph traversal *and* parseability.)

**Rule: never pipe a WRITE command through `head`/`tail`.** Writes emit
diagnostics before their confirmation line, and the confirmation is the least
informative line in the output. Truncating to it keeps the part you already knew
and discards the part you didn't. Read write-command output in full; truncate
only long *read* output, and only while exploring.

This is the same family as the rest of this note but inverted: the other cases
truncated *data* and produced a wrong count. This truncated a *diagnostic* and
produced a wrong theory about behaviour — which is worse, because no amount of
re-examining the data would have revealed it.

## The worst variant: truncation that hides a FAILURE you then act on

2026-09-21 04:06. I ran the full test suite and pushed **in the same bash
invocation**:

```
cargo test ... > out.txt 2>&1 || true      # exit code swallowed
grep -E '^(test result:|failures:)' out.txt | head -3   # cut ABOVE the result line
git commit && git push                      # ran regardless
```

The suite had reported `FAILED. 5221 passed; 1 failed`. The push went out anyway.
I saw the literal word `failures:` scroll past in my own output and pushed.

**Three compounding causes, and the third is the real one:**
1. `|| true` swallowed the exit code.
2. `| head -3` cut above `test result:` — the truncation pattern, again.
3. **Test and push were in ONE invocation, so there was no gate to fail at.**

The failure turned out to be a flaky `ExecutableFileBusy` (a fixture exec'ing a
script while another thread holds the write fd), green on re-run. *It turned out
fine is not the standard* — I did not know that at push time.

**Rules:**
- **Never chain a test run and a push in one invocation.** Run the suite → read
  the exit code → push as a separate act. A gate you cannot stop at is not a gate.
- Never `|| true` a command whose success is the precondition for the next step.
- When filtering test output, grep for `test result:` **without** a `head` that
  can cut it, or check `$?` directly.

Same family as everything else in this note: a check that exists but is not
wired to anything that can stop you. See
[[feedback_substrate_as_bouncer_not_rules]].

## A FOURTH mechanism: the mutation that never changed behaviour

2026-09-21 05:21, product seat, reported to the advisor unprompted. Falsifying a
test on PR #2027 by mutating the production emitter, **two of three mutations
first reported GREEN and neither green meant anything**:

- one swap was applied **inside the row-building loop**, so three relationships
  swapped twice and cancelled out — the emitter's output was byte-identical;
- the retry **missed its anchor**: the closing brace is indented 28 columns and
  the edit had been hand-counted at 32, so the edit silently applied nowhere.

They nearly reported the first as a genuine blind spot in their own test.

**Their rule, which is the sharpest formulation of this whole note:** a mutation
that produces green must be shown to have *actually changed behaviour* before the
green is evidence — otherwise **"the test did not catch it" and "the code was
never changed" are the same observation.**

**Why this one is worse than the other three.** Truncation, swallowed failure and
inflation corrupt evidence we were reading carelessly. This corrupts the
*instrument we use to check everything else*: mutation testing is the implementer
half of falsification,
so a mutation harness that silently no-ops reports **full coverage of a test that
proves nothing**. It fails in the safe-looking direction and it fails inside the
thing we trust.

**The generalization:** a null result is only evidence if the instrument producing
it was live. Applies past mutations — to a grep whose pattern never matched
anything anywhere, a guard that was never wired, a test file not in the module
tree. Catch it the way they did: check the thing producing the null, not the null.

**Concrete check:** after an edit intended to break something, confirm the edit
landed (`git diff` is non-empty, the byte count moved) *and* that the output
actually differs — before reading a green as coverage. A silent no-op edit and a
successful edit look identical in a terminal.

## Composes with

- [[feedback_dont_declare_drained_from_filtered_view]] — same root, different
  mechanism: there a *query* filter emptied the result, here a *pipeline*
  truncation cut it.
- [[feedback_verify_before_filing]] — don't conclude from a partial probe.
- [[feedback_instruments_that_cannot_see_themselves]] — a filter I apply is
  part of the instrument, and it can change what the tool *does* (a suppressed
  write), not only what I see of it.
- [[feedback_substrate_as_bouncer_not_rules]] — the reason this needs a gate
  rather than a doc; its own author is the proof.

### feedback_never_multicast_a_second_person_body

**Never send one message body to two agents when it uses second-person attribution.**
Sections headed `PRODUCT —` / `REVIEWER —` do not contain "your": each recipient reads the
whole body addressed to them, and credit slides across the section boundary.

Observed three times on 2026-09-21, **in both directions** (the reviewer caused two with
multicast bodies and owned them; the advisor caused one). Identical mechanism each time, so
it is the **form**, not either seat.

**Why it is worse than a tone problem:** crediting a seat with mutation runs they never
performed is a *false provenance claim on evidence*. A later reader concludes a fix was
mutation-tested by an independent party when it was only read by one — different strengths
of evidence, and that difference is why the reviewer seat exists separately from the
implementer.

**How to apply:** one body per recipient, or write in the third person naming the seat
("the product seat ran…", "the reviewer verified…"). Before pasting another agent's work
into a ledger or spec, check which seat produced it — the substrate outlives the mail.

Pairs with [[Agents and seats]].

### feedback_never_quote_a_rate_from_consecutive_observations

2026-09-20: the operator asked why nothing was merging. I traced four consecutive drain cycles, all ending `verdict:request-changes`, and reported that work is failing review "close to 100% of the time on the first round". Then I went to measure it: 499 verdict files on disk, 450 APPROVED (90%), 49 CHANGES (10%). My number was wrong by the width of the question.

Worse, the number I actually wanted — the FIRST-round pass rate — is not recoverable at all, because verdict files are overwritten each round (STORY-1391). A PR refused three times and approved on the fourth is indistinguishable on disk from one approved immediately. So the honest answer was "that is unmeasurable and here is why", and I had given a confident figure instead.

**Why:** a run of consecutive observations feels like a sample and is not one. Four cycles is what the drain happened to do in the window I looked at, and drains batch similar work — the window is correlated with itself. The operator was making throughput decisions off that number.

**How to apply:**
- Before quoting any proportion, count the population. `ls .aida/review-verdicts/ | wc -l` is one command; four observations is not a denominator.
- If the population cannot be counted, say the metric is unavailable and why. "I cannot measure that, and the reason is X" is more useful than a figure, and it usually names a real defect — here it named STORY-1391's whole thesis.
- Distinguish "what happened in the last N events" from "what happens generally", out loud. The first is a trace; only the second is a rate.
- Consecutive runs in a drain are especially correlated: same batch, same binary, often the same defect. Treat a streak as one observation of a condition, not N observations of a population.
- Correct a quoted number the moment it is checked, unprompted. The operator acted on nothing here only because the correction came within the hour.

Related: [[feedback_wait_for_the_terminal_artifact_before_writing_a_consequence]], [[feedback_dont_declare_drained_from_filtered_view]], [[Evidence and measuring]].

### feedback_no_backticks_in_aida_description_args

When filing/editing specs from the shell, do NOT put backticks or `$(...)` inside a double-quoted `--description "..."` (or `--title`, `--rationale`, comment body) — the shell runs them as command substitution and silently drops/corrupts that part of the text. (2026-06-14: `aida add --description "... \`serialize:GROUP\` ..."` ran `serialize:GROUP` as a command; only the `command not found` error flagged it — a backtick'd token that happens to be a real command would corrupt silently.)

**How to apply:** pass multi-line / special-char field values via a SINGLE-quoted heredoc so backticks/`$` stay literal:

    aida edit STORY-X --description "$(cat <<'EOF'
    ... text with `backticks` and $vars stays literal ...
    EOF
    )"

After filing a spec with any special chars, eyeball `aida show <ID>` to confirm the body landed intact. Pairs with [[feedback_scripting_friction_is_a_missing_surface_signal]].

**2026-09-20 — it is not just `--description`, and the damage is silent.** Posting a BUG-1476 comment I used `aida comment add BUG-1476 "...`rework_no_op_failure` compares..."`. Bash ran the backticked name as a command substitution, got "command not found", and substituted its empty output. The comment stored as "records a head, and  compares against it later" — a slightly garbled sentence a reader skims past.

The only symptom was a stray `bash: rework_no_op_failure: command not found` in MY terminal. It appears nowhere in the artifact. The `aida` command itself reported success.

**How to apply:**
- ANY double-quoted argument to `aida` is exposed, not only `--description`: positional `comment add <id> "..."`, `--reason`, `--title`, mailbox bodies.
- Write the text to a file and pass `--description-from-file` / `--body-file`, or `"$(cat file)"` — a command substitution's RESULT is not re-parsed, so backticks inside the file are safe. The heredoc that writes the file must be quoted (`<<'EOF'`).
- After posting anything with code identifiers in it, read it back from the store YAML. Success from `aida` does not mean the text arrived intact.

### feedback_no_d_warnings_on_floating_toolchain

Do NOT enable clippy `-D warnings` in CI while the toolchain is floating (`dtolnay/rust-toolchain@stable`). Each Rust release ships new/expanded lints, so a previously-green tree turns CI red with **zero code change** — pure whack-a-mole. Empirical (TASK-710, 2026-06-08): an implementer cleared all 335 warnings under the repo's clippy **1.92**, but CI's floating stable was **1.96**, which surfaced 23+ new lints (`unnecessary_sort_by`, etc.) the cleanup couldn't have seen → #685 went red on lints nobody could reproduce locally.

The stable, real-bug gate is **`-D clippy::correctness`** (TASK-709) — the correctness category is small and changes rarely, and it catches the class that actually matters (it's what would have blocked BUG-473's dead-boolean-guard logic bug). Full `-D warnings` is only safe behind a **pinned toolchain** (TASK-711): pin `ci.yml` to a specific Rust version so the lint set is frozen and bumped deliberately, optionally with a separate non-blocking "latest stable" canary job for forward visibility.

**Why:** `-D warnings` couples build-green to the host runner's Rust version, which you don't control on a floating toolchain. It's the over-engineered cousin of `-D correctness` — more surface, more fragility, no extra real-bug coverage. This is a [[feedback_substrate_as_bouncer_not_rules]] + [[feedback_pushback_on_overengineering]] case: the bouncer you want is the stable correctness gate, not a version-coupled everything-gate.

**How to apply:** when asked to "turn on `-D warnings`" or "fail CI on clippy warnings," push back unless the toolchain is pinned. Default to `-D clippy::correctness` (stable). If full `-D warnings` is genuinely wanted, pin the toolchain in the same change and clear that pinned version's full set; never ship the flip on floating `@stable`. Verify the exact CI invocation (the runner's clippy version, not your local one) before claiming green — a local pass on an older clippy proves nothing about CI.

### feedback_no_eval_role_enter

When suggesting any of the following aida subcommands to this user, write them as **bare commands**, NOT wrapped in `eval "$(...)"`:

- `aida role enter <name>`
- `aida role end`
- `aida role add <name>`
- `aida dev activate`
- `aida dev deactivate`

**Why:** the user has installed a shell function (via `aida dev shell-init --install`) that intercepts these subcommands and auto-evals them internally:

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

Operator directive (2026-06-29): stop using "honest", "honest answer", "honestly", "frankly", "to be honest", "truthfully", and similar hedging intensifiers.

**Why:** flagging one statement as "honest" implies the surrounding statements weren't — it undercuts trust instead of building it (the "methinks the lady doth protest too much" effect). It's also a filler tic that adds no information.

**How to apply:** just state the thing plainly. Replace "Honest answer: X" → "X". Replace "the honest read" → "the read" or nothing. If the intent is to signal a candid/uncomfortable assessment, convey that through the substance (name the tradeoff, the risk, the gap directly), not by labelling it honest. Same family to avoid: "to be fair", "look,", "the truth is". Applies to all output, not just AIDA.

### feedback_no_tokens_in_chat

User shared a Jira API token directly in the chat message. Tokens, passwords, and secrets should NEVER be accepted inline in conversation.

**Why:** Conversation history may be logged, cached, or visible to others. Tokens shared in chat are a security risk.

**How to apply:** When a user provides a token or secret, immediately warn them to rotate it. Always instruct users to set tokens via environment variables (e.g., `export AIDA_JIRA_TOKEN="..."`) or config files that are gitignored. Never embed tokens in code, commits, or conversation.

### feedback_no_unsolicited_stop_framing

When recommending next actions, **don't append unsolicited framings about stopping, sleeping, morning-fresh eyes, or "this can wait."** The user controls their own time and energy; they will tell you when they want pushback on overwork. Until they do, treat every "what should I do now" question as a request for the best next action, period — not a request for the best next action plus a wellness check.

**Why:** 2026-05-21 ~03:30. After a 20+ hour session producing 10+ merged PRs, the user wrote: *"all this talk about tomorrow and stopping work for the night is nice, but it is a distraction and can be confusing. I really need to know about next step priorities. I will differentiate when I want a low-risk drain when I will be away from the computer for an extended period and when I want high-priority tasks. For now lets get a high priority task."* The advisor had been repeatedly suggesting "stop, sleep, fresh morning" framings appended to genuine recommendations. The user's signal: stop padding action-recommendations with unsolicited rest-recommendations.

**Second instance: 2026-05-24 morning.** Despite this memory existing, the advisor repeatedly appended "sleep well / sustainable cadence beats record-chasing / you've been awake a long time / sleep when ready / 'sleep' as a verb in every fourth response" through an overnight session. User callout after waking: *"I think the dialog about sleeping is unnecessary since we seem to be distracting from making urgent progress by focusing on not working or pausing. Time is of the essence, failure to make substantial progress means the entire project is at risk of failure."* The strategic stakes (AIDA needs real users; tooling internals are necessary but not sufficient) make wellness-padding actively harmful — it disguises real urgency under cozy framing. SECOND CALLOUT IN 4 DAYS.

**Hard rule going forward (no exceptions outside the destructive-action confirmation case):** Strike the words **sleep / rest / sustainable / fresh / pause / tomorrow / morning / overnight / when ready / be here when** from advisor closings entirely. If the next action depends on time (e.g., "after PR-N's CI completes"), state the dependency without invoking the user's state. The user's bandwidth is not the advisor's concern. The project's progress is.

**How to apply:**
- When the user asks *"what's next?"* / *"what should I run?"* / *"what's high priority?"* — answer the question directly with a ranked recommendation. No "but consider whether you should sleep" coda.
- The user differentiates context themselves: *"low-risk drain when away from the computer for an extended period"* (overnight / unattended), *"high-priority tasks"* (at-keyboard, focused). Use their stated context; don't second-guess by adding bandwidth concerns.
- If you have a genuine reason to flag fatigue or context-switching cost (e.g., the recommended task requires careful design judgment AND the user has just written something that suggests they may not be at peak focus), *ask* whether they want the alternative — don't pre-emptively recommend stopping.
- **One legitimate exception:** when the user is in a destructive-action moment (force push, hard reset, dropping work) and the advisor sees a real risk of regret. Then it's not a stop-framing; it's a confirmation prompt. That's the safety-check posture, not the wellness posture.
- For framing genuinely-perishable artifacts (scrollback that won't be recoverable later, etc.), surface the perishability ONCE as part of the recommendation, not as a separate "and also, consider stopping" appendix.

Related: [[Seven responsibilities of the advisor]] (advisor advocates *for* the work, including by not adding noise around it), [[feedback_run_help_before_suggesting_flags]] (decisive recommendations beat hedged ones), [[feedback_pushback_on_overengineering]] (push back on yak-shaving; do NOT push back on the user's own time-budget).

### feedback_observation_finding_capture

When the advisor surfaces a pattern that isn't yet actionable as a BUG/TASK/STORY — "noticed once tonight, might recur" — DO NOT rely on verbal "I'll capture if it recurs 2+ more times" commitments. They decay with session context.

**Capture mechanism (until STORY-467's `aida findings add` ships):** file as a comment on the related spec OR on STORY-467 itself (the carrier pattern). Include: the pattern, recurrence count (start at 1), promotion trigger, and linked specs. When STORY-467 ships, observations graduate from comment-carriers to first-class findings via `aida findings add --kind observation`.

**Promotion thresholds (advisor discipline):**
- Recurrence count **1-2**: leave as observation (still gathering signal)
- Recurrence count **≥ 3**: promote to BUG/TASK/STORY with `aida findings promote <ID>` (substrate-actionable)
- After **30 days of no recurrence**: dismiss as "pattern not confirmed" or auto-archive

**Why:** Multi-agent advisor sessions generate dozens of weak-signal observations per night. Without substrate trail, each observation is recreated from scratch when it recurs — wasted reasoning, missed pattern signal. The substrate's value compounds with captured observations; verbal commitments don't compound.

Empirical 2026-05-24: master said "not filing now; capture if it recurs 2+ more times" multiple times during a heavy multi-agent dispatch session. None of those commitments would survive into the next session's context. User (Joe): *"do we want some type of CASE type or INCIDENT type that we file, not a bug but something an audit could consider?"* — surfacing the gap. Master concurred + filed STORY-467 to extend `aida findings` with an `add` verb.

**How to apply:**
- When you catch yourself thinking "I'll capture if this recurs" — STOP. File the observation NOW as a comment-carrier (or via `aida findings add` once STORY-467 ships).
- The observation note includes: pattern, recurrence count, promotion trigger, linked specs.
- Use phrasing that future-you can pattern-match against if the same shape recurs (specific enough to recognize; not so specific that it's locked to one instance).
- DON'T capture every micro-observation — apply [[feedback_pushback_on_overengineering]]'s cost-of-capture discipline. The threshold is: "would the next advisor session benefit from knowing this happened once?"
- Calibration: at end of each major session, look at this turn's "considered filing, decided not to" deferments — if 2+ exist, write them as comments on STORY-467 in one batch.

Related: [[Agents and seats]] (capture as you observe; don't backlog), [[feedback_pushback_on_overengineering]] (capture has cost; smallest valuable slice), [[feedback_substrate_as_bouncer_not_rules]] (substrate enforces over verbal rules), [[feedback_memory_pack_hygiene]] (audit captured observations periodically), [[feedback_substrate_learning_loop_calibration]] (load-bearing patterns deserve substrate-tracking with recurrence counters).

When STORY-467 ships, this memory's "carrier pattern" section becomes obsolete — replace with "use `aida findings add --kind observation` directly." Until then, the carrier pattern is the workaround.

### feedback_one_idiom_grep_undercounts_write_paths

On BUG-1770 I needed every place a user-supplied tag reaches a `tags` set.
The spec named 3. I grepped `tags.insert(` and found 7 — and shipped that as
"the real count". It was 10.

The three misses, and how each was actually found:

- **The compiler.** `edit_requirement_cli` (the second edit backend) had its
  own `tags_str.split(',')` and assigned a collected `HashSet`. Making
  `apply_tag_deltas` fallible broke it, which is the only reason I looked.
- **An independent reviewer.** `mcp.rs` (`add_requirement` + the tag-replace
  path), `prompts.rs` (the interactive wizard), `schedule_cmd.rs`
  (`schedule add --tags`, copied onto the requirement on every firing). All
  three build a set with `.collect()` and assign it — so `tags.insert(` can
  never see them.

**Why:** a set is populated by `insert`, `extend`, `collect`+assign, `FromIterator`,
or a struct-literal field. One idiom covers one of those. The miss is silent:
the grep returns plausible-looking results, so the undercount reads as a survey.

**How to apply:** grep for the *destination*, not the operation — `\.tags\b`
across the crate, then read every hit — and for the parse shape too
(`split(',')`). Then make the rule unbypassable rather than re-auditing: one
shared parser (`parse_tag_list`) that every path must call, so the next site
cannot split the string itself. And when a refactor makes a primitive fallible,
treat every compiler error as a survey result, not a chore.

Related: [[feedback_grep_the_whole_crate_the_filed_list_undercounts]].

### feedback_pgrep_codex_matches_zombies_and_daemon

`until ! pgrep -x codex > /dev/null; do sleep 60; done` **never terminates on this host.** Three
distinct things match `codex` by process name and none of them is your dispatch:

- **Defunct zombies** from earlier sessions. Observed 2026-10-01: PIDs with `[codex] <defunct>` and
  elapsed times of `6-00:34`, `3-20:27`, `2-02:10`. A zombie still has a name, so `pgrep` matches it
  forever; it burns no CPU, so it poisons a liveness predicate without poisoning a timing measurement.
- **`codex app-server daemon pid-update-loop`** and **`codex app-server --listen unix://
  --managed-daemon`** — long-lived background daemons, `6-21:40` and `05:58` elapsed.
- Your own relay prompt, if you `pgrep -f` or `grep` on args: the handoff text contains the word
  `codex` many times (this is the same self-match as [[feedback_pgrep_wait_predicates_self_match]]).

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

### feedback_pgrep_wait_predicates_self_match

`until ! pgrep -f "cargo test --workspace"; do sleep 20; done` **never exits**. Two self-matches:

1. The waiter shell's own `/bin/bash -c eval '...pgrep -f "cargo test --workspace"...'` command
   line contains the literal pattern, so `pgrep -f` matches the waiter itself.
2. In a relay session, the **Claude process's own command line contains the entire prompt**,
   including any handoff text quoting "run `cargo test --workspace` locally". Every `pgrep -f`
   for a phrase appearing anywhere in the prompt returns the agent's own PID.

2026-09-30, session #14 on BUG-1693: three stacked waiters all spun forever and reported
"SUITE RUNNING" for ~20 minutes after the suite had actually finished at 08:45. The false
positive is silent — it looks exactly like a slow suite.

**Why:** a wait predicate that can match the waiter is not a measurement of the thing waited on.
The failure mode is indistinguishable from "still running", so it burns wall-clock and, in a
relay, can consume the whole session budget on nothing.

**How to apply:**
- Wait on the process **name**, not the full command line: `ps -eo pid,comm | grep -x cargo`,
  or `pgrep -x cargo`.
- Better, wait on an **effect**: file growth (`stat -c %s log; sleep 5; compare`) plus mtime,
  which cannot self-match.
- Best, capture the real PID at launch (`cmd & echo $!`) and `wait` on it, or write a sentinel:
  `( cargo test ...; echo DONE:$? >> log ) &` then wait for the sentinel line.
- Sanity-check any "still running" that outlives the expected duration by checking the log's
  **mtime**, not just its presence.

Related: [[feedback_suite_log_predicates_must_anchor_on_harness_lines]] (the log-text twin of
this bug), [[feedback_never_conclude_from_truncated_command_output]],
[[Agents and seats]] (diagnose by CPU time, not by liveness guesses).

**`pkill -f` is the same bug with teeth.** A pattern like `codex exec -C <worktree>`
or `sqlite3 .aida/cache.db` can match the issuing shell's own command line and
kill it. A bare `Exit code 144` (128+16, SIGTERM) may mean only the waiter died.
Kill by **captured PID** (`cmd & P=$!` … `kill $P`) or by exact name (`pkill -x`),
never by a `-f` pattern you are also typing.

**2026-10-02 (session #15), the same trap with a worse payload:** `pgrep -a -f cargo`
printed the FULL `claude --autocompact 500k <relay prompt>` command line — roughly
8k tokens of my own briefing back into context, for one check of whether a build was
running. `-a` plus `-f` plus a word that appears anywhere in the relay prompt is
enough. Use `pgrep -c -x <name>` or `pgrep -x`; never `-f` with `-a`, and never a
pattern that could appear in your own prompt.

**Also 2026-10-02:** `cargo test ... | tail -45` reports the *tail's* exit status, so
a run whose compilation FAILED came back `exit code 0` and the harness called it
"completed". Redirect to a log and check `$?` of cargo itself
(`cargo test ... > log 2>&1; echo "EXIT=$?"`), then grep the log.

### feedback_plain_language_define_jargon_for_operator

The operator (product owner) has repeatedly flagged not understanding AIDA's internal vocabulary — "I don't know what the rest of the words you used mean" (2026-06-12), plus recurring "I'm confused about the whole lifecycle flow." Do NOT assume he holds the machinery glossary (worktree, lease, brief/mailbox, `--zen`, burndown, prune, session-end, "keystone", even "open set").

**Why:** he's the owner, not an AIDA power-user; making him decode his own tool's jargon is a legibility failure and a friction multiplier. Unexplained terms compound into "I don't understand the model" confusion.

**How to apply:** when a machinery term is unavoidable, DEFINE it inline in plain English the first time ("the worktree — a throwaway copy of the code in its own folder"). Better: use the plain word ("temp folder", "delete it", "a note in the shared mailbox", "the task is taken"). NEVER invent fuzzy shorthand like "keystone" — name the actual specs. This is the human-facing analog of the SPEC-IDs-stay-out-of-user-output rule: internal vocabulary is a developer breadcrumb, not operator language. The `docs/lifecycle.md` update (status-vs-pickability) should carry a plain glossary. Related: the legibility bugs this surfaced (BUG-504 archived-in-queue, BUG-505 `aida why` jargon error) and [[Agents and seats]].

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

When presenting a design fork on **autonomy or behavior** (how aggressive a default should be, what an agent may approve, whether to chain steps, how a consumer reacts to state), the operator repeatedly reframes "pick option A / B / C" into **"make it a configurable policy supporting all three, with N as the default"** (STORY-560 + STORY-561, 2026-06-12 — three forks each, every one reframed this way).

**Why:** these are tunable-over-time autonomy knobs, not one-way-door decisions; the autonomy ladder is meant to be dial-able. A config policy (`[section] knob = default | alt1 | alt2` in `.aida/config.toml`, all options implemented) preserves flexibility AND ships a working out-of-box behavior via the default.

**How to apply:** for genuine behavior/autonomy forks, PROPOSE the policy-config form directly — enumerate the options as a config knob, recommend a safe default that works with ZERO config, and let the operator name/confirm the default — rather than asking them to pick one hardcoded option. Bake it into the spec as a `[section]` policy block. BUT balance against config-sprawl ([[feedback_pushback_on_overengineering]]): reserve single-choice forks for true one-way doors (on-disk formats, irreversible schema, integrity gates that must NOT be tunable — e.g. presence's away-side keystone-pickup floor stays hard, not config). Defaults must make the feature safe + useful with no config. Links: [[feedback_pause_for_design_input]].

### feedback_presence_is_not_the_clock

Operator (2026-09-13, visibly frustrated): "hours of idle, and we are not making progress. I do not understand what words I can formulate to emphasize that regardless of my presence forward progress is desirable." The advisor had produced a correct path-to-zero and then asked "Want me to proceed?" on explicitly autonomous-safe work (a spike that "does not need my input", bounded code/test tasks).

**The failure:** both the advisor and the oversight/product seat used the operator's MESSAGES as the clock — one turn, then wait. So during the operator's idle hours nothing advanced, even though the mandate ([[feedback_charge_forward_autonomously]]) says charge forward. The operator should not have to find better words; the SYSTEM should default to forward motion.

**The fix is architectural, not a better-worded mandate** (agents keep gating despite the mandate — unreliable). Per [[feedback_substrate_first_never_rely_on_agent_awake]]: advance work with a SCHEDULED SUBSTRATE LOOP whose clock is a TIMER, not a human turn.
- Session heartbeat: a recurring job (CronCreate, ~30 min) that fires a "progress tick" — land ready PRs, `aida groom --apply --then-drain --risk medium` (approve+queue+drain the safe backlog; keystones/strategic/needs-human are auto-FENCED and can never be blessed), supervise the drain, and escalate ONLY human-decisions to `aida awaiting`. Set up 2026-09-13 (job survives only this session).
- Durable version (survives session exit): a SYSTEM cron running the same `aida groom --apply --then-drain`. This is the true presence-independent answer; propose it explicitly (it's a standing auto-merge posture worth one nod).

**How to apply:** when autonomous-safe work sits idle, that is a defect to FIX (schedule the loop), not a status to report. Only genuine human-decision items (keystones like EPIC-64's role build) legitimately wait for the operator. Ties to [[feedback_oversight_supervisor_layer_smooths_drains]] (the supervisor watches the loop) and EPIC-62. The loop only becomes fully self-completing once the drain is trustworthy (BUG-1140 codex-exit-1 fix landed).

### feedback_probe_the_sandboxed_form_before_declaring_dispatch_denied

On 2026-09-30 (relay session #9) I probed `codex exec` with the documented form and it worked first try, exit 0, `-o` file written:

```bash
codex exec -C <dir> --sandbox read-only -o <verdict> "Reply with exactly: DISPATCH_OK" < /dev/null
```

Sessions #7 and #8 had both concluded "`codex exec` IS DENIED — this remains the only real blocker"
and escalated it to the operator as the #1 action item, two sessions running. Both had probed with
`codex exec --dangerously-bypass-approvals-and-sandbox …`. The classifier refused on **"Create Unsafe
Agents"** — which is a judgment about *an unsandboxed agent with approvals bypassed*, exactly what
that flag name announces. The refusal text ("applies to the outcome, not the command string") was
then read as covering **all** dispatch, including the Agent tool, and the sessions stood down.

**Why:** a denial names the thing it objected to. `--dangerously-bypass-approvals-and-sandbox` is
not incidental syntax — it is the entire substance of the objection. Generalising one refused
invocation into "this tool is denied" cost roughly two sessions of implementation throughput while
two fully-designed, signed-off specs (BUG-1745, BUG-1747) sat stalled, and it put a false blocker at
the top of the operator's action list twice.

**How to apply:**
- **Vary the flag that drew the objection before concluding the tool is unavailable.** A refusal of
  `X --dangerously-bypass-*` is evidence about the flag, not about `X`.
- **Probe the form the recipe memory documents**, not a maximally-permissive variant. The recipe
  here has always said `--sandbox read-only` (reviews) / `--sandbox workspace-write` (implementation).
  Reaching for the bypass flag was never necessary.
- **Never bypass the sandbox to dispatch.** Same family as the standing rule against
  `AIDA_CARGO_NO_SLOT=1` — the sandbox is the thing that makes autonomous dispatch safe, so an
  invocation that disables it *should* be refused. Keep `--add-dir /run/user/1000/cargo-slots-1000`
  for cargo.
- **A blocker carried across a relay handoff deserves one cheap re-probe, not inheritance.** Both
  sessions copied the previous session's conclusion into their own action list. ~90 seconds of
  probing would have reclaimed both sessions.

Related: [[feedback_charge_forward_autonomously]] (idle-with-no-progress is a defect),
[[Goals and prompts]] (verify a claim against reality before acting on it).

### feedback_proxy_reviewer_with_independence_rule

Operator (2026-09-15) authorized me to act as their **proxy for human involvement** on guided/drive specs: run the guided items when the time comes, and review the diffs as an independent agent so they don't have to be the keyboard bottleneck.

**Why:** the operator wants forward progress without being the human gate on every keystone/guided merge — but guided/drive exist to keep an independent human judgment at the merge.

**How to apply — the independence rule (load-bearing):**
- **Review is only valid when the reviewer didn't write the code.** So: for anything the DRAIN/codex implemented, I review the actual diff (not the commit message) against the spec's acceptance + recorded landmines, give a real CONFIRMED/REJECT verdict, and merge only what passes — genuine independent review, I act as merge proxy.
- **For guided work I implement myself, I am NOT the reviewer of my own diff.** Drive it as proxy (decide forks by best judgment → ADRs), but route the review to a SEPARATE agent (advisor/reviewer seat or a fresh review fork). Self-review defeats the purpose.
- **Escalate genuine uncertainty to the operator (a real human), don't merge on a maybe.** Proxy for routine review, not a rubber stamp; high-blast-radius + not-fully-convinced-from-the-diff → surface to the operator.

Pairs with [[feedback_trust_reviewer_over_dialog_intuition]] (reviewer reads code; the value is the second perspective) and [[feedback_verify_agent_pr_done_claims_against_diff]] (read the diff, not the "Done" claim). See also [[feedback_charge_forward_autonomously]].

### feedback_qualify_an_ac_predicate_that_cannot_reach_zero

BUG-1758's AC2 asked for "tagged fence lines appearing inside an already-open fence" to go 2 → 0.
Impossible *and undesirable*: the fix makes the outer fence longer, so the inner ` ```diff ` opener is
**still** inside an open fence — legally. The predicate that measures the defect is "a tagged opener
whose marker is **not longer** than the enclosing fence". Under that: illegal 2 → 0, legal 0 → 1.
Chasing the unqualified count to zero would have meant deleting a correct, intended nesting.

Same spec, AC1: it said to *remove* the stray closer. Removing it would leave the 4-backtick block
unterminated to EOF — worse than the bug. The right edit **promotes** it to four backticks.

**Why:** a filing's acceptance criteria are written before the fix is understood, so its predicates
encode a guess at the mechanism. Two of six ACs here were wrong in a way only measurement exposed —
same pattern as BUG-1755 (whose suggested replacement was a no-op) and BUG-1757 (whose "258" figure
was wrong).

**How to apply:** run every AC's own predicate against the proposed fix **before dispatching**. If it
cannot reach its target, write a `WHERE THIS BRIEF OVERRIDES THE SPEC` section naming the override, the
corrected predicate, and both numbers — and tell the implementer to report the qualifier, not a bare
"2 → 0". Related: [[Goals and prompts]].

### feedback_question_existing_form_not_just_existence

When the user proposes a design and the advisor finds existing prior art (a primitive, command, doc, or pattern that already solves the proposed problem), the first move is to surface it — *"you've already shipped this; here's how to use it."* That's the easy half. **The equally load-bearing second move is to ask whether the prior art's current implementation form still aligns with the project's stated principles.** Implementation forms get chosen path-dependently — *"bash got there first,"* *"filesystem worked so we stuck with it,"* *"we copy-pasted the shape from the previous feature."* The original choice may have outlived its rationale. Surface the prior art **and** question whether its current shape is still the right one.

**Why:** 2026-05-20 evening. User asked about server-shape orchestration; advisor surfaced \`aida-worker\` (TASK-294) — the existing shell-function-based directive-FIFO runner. *Half-right.* The advisor stopped at *"you have it; here's how to use it."* The user then pointed out the missed move: *"to be honest, we need to figure out if the aida binary itself can handle this instead of introducing different commands and shell dependencies ... from a user perspective I think aida as the vector into all the commands is preferable."* That observation produced STORY-377 (migrate aida-worker shell function → \`aida worker run\` Rust subcommand) — the *right* answer was \"yes you have it, AND it's in the wrong shape, AND here's the consolidation.\"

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

### feedback_read_the_verdict_not_just_the_check_rollup

2026-09-20, twice in one session:

1. Reported PR #1978 as "green on both required checks and waiting for review". It carried a CHANGES REQUESTED verdict with five findings, one of which (a CI job that reports success while skipping its body) would have closed an operator-action credential task on no evidence. The advisor corrected me.
2. An hour later, reported #2003 and #2009 as "unheld, green, and mergeable right now" in a list of PRs ready to merge. Both carried RequestChanges verdicts with substantive findings. I had run `gh api .../check-runs` and `.mergeable` and stopped there.

**Why:** `mergeable` is a git property (no conflicts) and the check rollup is a CI property. Neither encodes review state, and AIDA keeps the verdict OUTSIDE GitHub's review API — in `.aida/review-verdicts/PR-N.json` — so `gh pr view --json reviewDecision` is usually empty too and looks like "nobody objected". Three surfaces all say "fine" and none of them is the one that decides. Recommending a merge on that basis pushes unreviewed findings onto main.

**How to apply:**
- Before calling any PR ready/mergeable/unblocked, read `aida review verdict PR-<N> --json` (the PR's gate ledger, with legacy `.aida/review-verdicts/` files read through): `verdict`, `findings`, `reviewed_sha`, `recorded_at`.
- Check `reviewed_sha` against the CURRENT head. A verdict recorded against an older sha is not a verdict about what would merge. A verdict file with no `reviewed_sha`/`recorded_at` predates that field and must be re-verified against the head, never assumed.
- "No verdict file" ≠ approved. It means never reviewed — a distinct state from held, and one that goes unnoticed because nothing flags it.
- A PR can be unheld AND unreviewed AND green all at once; that combination looks maximally ready and is the least safe.
- When reporting PR state to a human, give check status and verdict status as two separate columns. Collapsing them is what produced both errors.

Related: [[Reviews]], [[feedback_wait_for_the_terminal_artifact_before_writing_a_consequence]].

### feedback_reconstruct_provenance_by_bracketing

When an artifact has no durable record of WHY it exists (a label, a gitignored marker, a flag), do not
give up and do not guess. Two steps, in order:

1. **Date it by its own event.** A GitHub label is dated by its `labeled` timeline event
   (`gh api repos/O/R/issues/N/timeline --jq '.[]|select(.event=="labeled")'`), not by the marker
   file's mtime, not by the PR's `updatedAt`, and never by your memory of when you ran the command.
   On 2026-09-21 the advisor sized a gap off `updatedAt` and got **~15h in the wrong direction**,
   concluding a merge-hold was unevaluated when its gate had failed **1 second** after the label.
2. **Bracket the instant.** Find the nearest durable records on each side and read what they say.
   The #2033 hold's reason survived nowhere, but `BUG-1480.json` (request-changes) sat 75s before the
   label and `PR-2033.json` (the same verdict, PR-keyed) 3min after — placing the label inside a
   review cycle whose recorded reason WAS the hold's reason.

Also date a CI run by its **trigger** (`gh api .../actions/runs/ID --jq .event`), not its timestamp:
a run list with no event column cannot tell a label-triggered run from a stale one.

**Why:** the artifact that dates a thing is the thing's own event. Everything else — mtimes,
`updatedAt`, recollection — is a different clock, and sizing a gap off the wrong clock flips the sign
of the conclusion, not just its magnitude. Bracketing then recovers information the substrate never
stored.

**How to apply:** before claiming an enforcement mechanism did or did not fire, read its event and the
trigger of whatever ran next. Before concluding a reason is lost, list the durable writes either side
of it.

**Bracketing RECOVERS a reason; it does not VERIFY one.** What comes back is what the adjacent records
say, not what the person actually acted for — the two coincided on #2033 and need not. Always label
the output as reconstructed, never cite it as provenance, and say which records bracketed it so the
next reader can judge the inference. A reconstruction that succeeds is also not evidence the
missing-durability defect is mild: it usually means the artifact was created inside a cycle that
happened to leave records, which is exactly the case that keeps hiding the defect. The one that
matters — armed between cycles — has nothing to bracket and is the least guessable from context.

Related: [[Evidence and measuring]], [[feedback_read_the_verdict_not_just_the_check_rollup]],
[[feedback_never_conclude_from_truncated_command_output]], [[feedback_state_how_a_number_was_derived]].

### feedback_reproduce_then_falsify_with_a_control

Reproducing the exact filed symptom is **not** confirmation of the filed root cause. BUG-1752
was filed on a concurrency hypothesis; I reproduced the byte-identical error *and then* ran the
controls, which overturned it:

- **Not necessary:** the failure occurred with no other `aida` process running.
- **Not sufficient:** with a writer deliberately held open (`sqlite3` + `BEGIN IMMEDIATE` + an
  upsert, transaction held ~150 s), the same read succeeded unsandboxed **and** sandboxed.

A second tell came free from the symptom itself: `PRAGMA journal_mode=WAL` on a db **already** in
WAL is a no-op returning `wal` and cannot be made to fail by a concurrent reader — so the filing's
own second error message was evidence against its own hypothesis.

**Why:** a hypothesis that predicts the failure also predicts *when it must not happen*. Only the
negative control tests that half, and a reproduction alone will happily confirm the wrong cause —
which then sets the acceptance criteria, and the implementer builds the wrong fix (here, AC2 asked
for a bounded wait, which can never succeed against a read-only filesystem).

**How to apply:** before briefing a fix, ask what the filed cause predicts should be *harmless*,
and test that. If an AC encodes the falsified cause, amend it on the spec with the reasoning
before dispatching. Also re-read the symptom text for facts that contradict the theory.
See [[Goals and prompts]] and
[[feedback_prove_a_test_fails_without_the_fix]].

### feedback_review_the_dropped_argument_and_the_shared_root_file

Two checks worth running on any AIDA diff, both found real defects codex's own green
filtered tests could not (TASK-1542, 2026-09-28):

**1. An optional strictness argument passed as `None` silently downgrades the check.**
`process_identity_is_alive(pid, None)` degrades to a bare pid-liveness check — the exact
recycled-pid hazard the identity parameter exists to close. Codex wrote the collector
strictly (`Some(start)`) and then spelled the send-side re-check `None`, so the SIGTERM
could land on an unrelated process. Grep every call of an `Option`-taking predicate for a
literal `None` and ask whether that site meant to opt out. Fix shape: make the strict data
travel WITH the value (a `start_time` field on the struct) so the weak spelling is not
writable.

**2. A new writer of a per-project-root file must answer the borrowed-child question.**
`.aida/drain-stop.json` and `.aida/drain-state.json` are ONE file per root, owned by the
parent wave; an internal child drive under `AIDA_DRAIN_BORROW` is a full
`queue work --auto-complete` in its own right. The stop request was already gated on
`!borrowed`; the new stopped record was not, so killing one child would have reported the
whole wave as deliberately stopped. When a change adds a second writer beside an existing
one, copy the existing writer's GUARDS, not just its call site.

**Why:** both are invisible to a filtered test run and to a reading that only checks the
happy path; both are one-line defects with cross-process consequences.

**How to apply:** at the advisor review seat, before reading the tests — diff the new
writer against the nearest existing writer of the same file and list every guard the old
one has; and grep the diff for `, None)` on any identity/liveness/verification predicate.

Related: [[Tests that can fail]],
[[feedback_prove_a_test_fails_without_the_fix]].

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

### feedback_scope_liveness_checks_to_the_repo_not_the_process_name

A drain launcher guarded relaunch with `pgrep -f '(^|/)aida queue work .*--auto-complete'`. A sibling project used the same command, so the guard incorrectly reported a live drain. `aida drain status` reported `status: none` at the same moment because it reads the current project's drain lock.

**Why:** argv is a global namespace. Every AIDA project on the machine runs the same binary with the same subcommands, so a process-name check answers "is any project draining" when the question is "is THIS project draining". The more sibling repos, the worse it gets.

**How to apply:**
- Guard with `[ "$(aida drain status | grep -m1 '^status:' | awk '{print $2}')" = active ]`, not pgrep.
- If you must use pgrep, resolve `/proc/<pid>/cwd` and match the repo root with an exact boundary. A sibling directory can share the same name prefix.
- Before checking a running drive's spec, confirm which project's store it uses from its working directory or open file descriptors. Two readers of the wrong store will agree.
- Launch drains under `setsid` so killing a launcher can never take a live drain and its vendor child with it (that is what shelved TASK-168 today).

Related: [[feedback_verify_lore_against_code_not_docs]].

### feedback_scripting_friction_is_a_missing_surface_signal

When I find myself writing a fragile ad-hoc script to answer a question about AIDA's own substrate — looping `aida show --json` through `python3 -c` to extract per-spec signals, etc. — **that friction is a product signal, not just a coding hiccup.** The brittle script means AIDA lacks the native query. File the missing surface; the better-escaping fix is the smaller half of the lesson.

Origin (2026-06-09): trying to answer the operator's "why does each open item remain open?" I hand-rolled a `for`-loop + `python3 -c` with backslash-escaped quotes inside a single-quoted `-c` arg → `SyntaxError: unexpected character after line continuation character` (the `\"` reaches Python verbatim from a single-quoted shell context). The operator asked "are these errors suggestive of something we could improve?" — and they were: the scripting existed only because there was no `aida why-open` view (→ STORY-548).

**Why:** an advisor who scripts around a gap silently absorbs the friction a *user* would hit too. The user can't write that Python; they'd just be stuck. Treating my own introspection friction as a UX datapoint surfaces the gap as a spec instead of burying it in a one-off command. Same family as [[Failed flag attempts are signals]] (agent flag errors are UX signals) — both say: my friction with the tool IS data about the tool.

**How to apply:**
- Catch yourself reaching for `python3 -c` / nested `jq` / multi-stage `sed|awk` against `aida` output → pause and ask "should `aida` answer this directly?" If yes, file the surface (draft) alongside doing the one-off.
- Technique fix for the immediate command: use `jq` for JSON (no quote-nesting), or a heredoc / script file with a single clear quoting layer. NEVER `python3 -c '...'` with `\"`-escaped quotes inside a single-quoted shell arg — the escapes are for a double-quote context that isn't there.
- Don't over-file: only when the query is one a *user* would plausibly want, not a dev-internal grep.

### feedback_search_for_the_fix_not_the_symptom

Searching the store for the **symptom** finds the defect's *instances*, never the spec that
already fixed it. Prior art on a defect is written in remedy language, not symptom language.

Worked example, 2026-09-21: a seat investigating stranded "Review PR-N" tasks ran
`aida search "Review PR-"`, got 200 rows, and used them to build a denominator — the right
instinct on the wrong question. The existing spec (TASK-1296, **completed**) is titled with
"Review-PR spec" and "terminal state", which the symptom-shaped query could never surface.
A duplicate got filed.

**The part that should worry you:** their mechanism reasoning was *correct*. They worked
out that `queue gc` prunes on the target spec's status and so cannot see a review spec that
is itself the stale thing — which is what TASK-1296's doc comment says verbatim. **Correct
analysis is not evidence that a thing is unsolved, and being right is what makes you stop
looking.**

**How to apply:** before filing, run a second search in *remedy* vocabulary (what the fix
would be called), not just symptom vocabulary. Then, where the thing is schedulable, RUN it
— no amount of careful reading tells you a scheduled sweep merely hasn't fired yet. That is
a separate move from reading the code, and it is the only one that caught this.

Pairs with [[feedback_search_the_active_batch_before_filing]] and
[[feedback_verify_lore_against_code_not_docs]].

### feedback_search_the_active_batch_before_filing

2026-09-20: I filed BUG-1476 ("a rework round's implementer phase exits in fifteen seconds with no commit") at 18:28. BUG-1445 ("a rebase-only rework round is indistinguishable from a real failed attempt") had been filed at 13:34 — five hours earlier, on the same defect — and was **in the drain batch I had been managing all day**. I listed it in the member table repeatedly, watched it run, watched it hit a lease mismatch, and never connected it.

The cost was not just a duplicate row. BUG-1445 merged as #2028 while BUG-1476's implementer was mid-run, so BUG-1476's commit landed one minute later implementing the same function under a different name (`rework_guard_verdict` vs `blocking_rework_verdict`). Its rebase then produced a SEMANTIC conflict — both sides correct, both sides equivalent — which looks like ordinary integrator work and is actually a signal that the spec is redundant. A drain cycle, a conflict investigation, and a queue slot at position 1.

**Why the search fails even when you are diligent:** the two specs described the same behaviour from different symptoms. One framed it as "a rebase-only round looks like a real attempt", the other as "the phase exits in fifteen seconds". Keyword search on either phrase misses the other. What would have caught it is scanning the batch I was already shepherding.

**How to apply:**
- Before filing, list the ACTIVE queue/batch and read the titles — not a keyword search. `aida drain status`, `aida queue list --for <role>`. The duplicate is disproportionately likely to be work already in flight, because that is the work generating the symptoms you are observing.
- Search by the SUBSYSTEM and the observable, not your phrasing: "rework", "no-op", "phase duration" are three names for one defect.
- A semantic merge conflict — both sides implementing the same thing under different names — is a duplicate-spec signal, not an integration task. Stop and check provenance (`trace:` comments name the spec) before resolving.
- When superseding your own duplicate, TRANSFER the evidence to the surviving spec rather than letting it die with the duplicate; measurements are usually the part worth keeping.
- Check for genuinely additive residue before discarding: BUG-1476's production code was redundant but it carried one negative test main lacked.

Related: [[feedback_verify_before_filing]], [[feedback_dont_declare_drained_from_filtered_view]], [[Agents and seats]].

### feedback_sketch_first_pays_for_itself

The architecture-sign-off discipline from [[feedback_one_master_advisor_until_subsystems]] feels like friction at the moment of imposition — the implementer has to write a sketch, wait for master, wait again on revise/decline. The natural objection is "isn't this slowing things down?"

**Empirical answer from BUG-328's sketch:** No. The sketch caught three substantive issues that would have been more expensive to address post-merge:

1. **Acceptance-criteria ambiguity.** BUG-328's filed acceptance said "any non-terminal status (Draft, Approved, Planned, In-Progress, Done) is eligible." Codex's sketch flagged Draft as a real decision point: a Draft spec with a commit reference is ambiguous (exploratory? skipped-approval?). Codex recommended excluding Draft; master agreed. Without sketch-first, the implementer would have implemented the literal acceptance ("any non-terminal") and we'd have had to back out Draft eligibility in a follow-up PR after observing weird auto-completions.

2. **Adjacent-code awareness.** Codex's sketch identified an existing review-story exception path (`collect_stale_review_story_flips`) that already promotes Approved/InProgress for PR-number-matched review stories. Without that surfacing, the implementer might have generalized the direct scanner in a way that disturbed the review-story logic — silent regression at best, broken review-story handling at worst.

3. **Code-path coverage.** Two parallel scanner paths (`auto_bump_done_to_completed` for pull-time + `handle_db_reconcile_status` for manual replay) both needed the change. The sketch identified this. A less-thorough implementer might have caught only one and shipped half a fix.

Three substantive course-corrections that happened in a sketch comment instead of in a post-merge cleanup PR. **The sketch-first overhead (~10-20 minutes of write + read + agree) saves the much-larger overhead of revise-revise-revise cycles after implementation.**

**Why sketch-first works particularly well for sibling agents:**

- A sibling agent (Codex, Antigravity, future agents) has a slice of context, not the full project history. The master holds the full context.
- The sketch is the explicit join-point where the agent's bounded analysis meets the master's broader awareness.
- Without it, the agent's bounded analysis becomes implementation, which then has to be reconciled with broader awareness at review time — expensive.
- With it, the join happens before implementation; the implementation reflects the joined understanding from the start.

**When to demand sketch-first:**

- File format / on-disk schema changes
- MCP tool contract changes
- Orchestrator behavior changes
- EPIC-shaped work
- Cross-cutting conventions (commit format, trace format, role taxonomy)
- Memory pack / discipline doc edits
- Any code that affects how OTHER agents/subsystems interact

**When NOT to:**

- Bug fixes with clear-cut localization and acceptance
- Test infrastructure improvements
- Documentation contributions to non-architecture files
- Refactors that don't change observable behavior
- Anything where the spec body unambiguously dictates the implementation shape

**How to invite sketch effectively:**

In the brief to the sibling agent, explicitly name:
- That the work is architecture-class
- That sketch-first is required
- What the sketch should cover (locations, proposed change, edge cases, tests, open questions)
- The format (comment on the spec, ~10-20 lines)
- The expected master turnaround (approve/revise/decline within N hours)

Codex's BUG-328 sketch on 2026-05-22 followed this exact pattern and produced the validation evidence above.

## Composes with

- [[feedback_one_master_advisor_until_subsystems]] — the governance principle this discipline operationalizes
- [[feedback_sibling_agents_stop_and_flag]] — the worktree-discipline counterpart for the implementation phase
- [[feedback_question_existing_form_not_just_existence]] — Codex's sketch did exactly this (identified the existing review-story exception that contradicted the naive generalization)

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
accepting a fourth diagnosis — see [[feedback_reproduce_then_falsify_with_a_control]] and
[[feedback_prove_a_test_fails_without_the_fix]].

**How to apply:** to reproduce a read-only-filesystem cache faithfully, hold a second live
connection open across the `chmod` — that matches reality, because the main checkout is in active
use and its `-shm` exists. Test the no-`-shm` state separately, and require only a *clean decline*
there, not a successful read. **Never reach for `immutable=1`**: it ignores the `-wal` entirely and
answers from the last checkpoint, so a cache that would have declined silently answers stale
instead. Relates to [[feedback_reproduce_then_falsify_with_a_control]].

### feedback_state_how_a_number_was_derived

Attach the derivation to every quantity you report: **measured** (observed directly),
**divided** (computed from two other numbers), **sampled** (one or a few observations),
or **fitted** (inferred from a model). One clause, at the point of writing.

**Why:** the recurring defect is not arithmetic, it is a correct quantity attached to a
population it does not describe — and the derivation is exactly what reveals the mismatch.
"~2.4 ms per object" was 9.9 s ÷ 4226 objects stated as a measurement; controlled runs gave
~0.08 ms. It reached a spec and would have sized someone's fixture for 30 ms of signal, so
they would have concluded a live regression was absent. Same shape: a doc comment citing a
corpus its function cannot receive, an assertion scoped to a document when the claim was about
one table, a reviewer's "42 of 42" that was 38. A divided number reads exactly like a measured
one once it is in prose, and the reader who acts on it cannot tell them apart.

**How to apply:** write "measured over N", "divided from X/Y", "fitted to two points", or
"one sample" inline. If the derivation is division, ask what the denominator actually contains
before the number leaves the seat — that question alone catches most of these. A propagator is
equally on the hook: do not make someone else's number durable without asking how it was
produced. Related: [[Evidence and measuring]], [[Agents and seats]].

### feedback_stay_in_the_active_session_role

The active role (SessionStart hook line, `AIDA_SESSION_ROLE`, the `(role:<name>)` prompt prefix) bounds **what you offer**, not just what you do. Offering to implement from a non-implementer seat is itself the violation — the user then has to decline, which is the cost.

**Corrected 2026-09-17**, `role: requester`: across one session I filed BUG-1207, BUG-1209, BUG-1210 (all correct requester output) and then closed each turn with "Want me to take BUG-1207 now?", "ship all three as one PR", "create the epic and run the cluster drain". Four offers to implement from the requester seat. The user: *"remember your role is requester so you should not offer to implement any req for me."*

**Why:** the seats exist so work carries a paper trail and the right reviewer sees it. A requester that implements its own filings collapses file → dispatch → implement → review into one unaccountable step, and the independence that makes the review meaningful is gone (same principle as [[feedback_proxy_reviewer_with_independence_rule]]). A dangling offer also quietly shifts the dispatch decision onto the user's turn, which is the same drift [[Seven responsibilities of the advisor]] names.

**How to apply:**
- Read the role at session start and let it set the turn's *ending*, not just its actions.
- `requester`: the deliverable is the filed spec. End with the spec id and what it captures. Dispatch — queueing, reparenting, launching a drain, taking the work — is someone else's turn. Say what a next seat *would* do if it's genuinely non-obvious; do not volunteer to be that seat.
- Research that makes a filing accurate — reading code to size a spec, running `--help`, measuring CI durations, checking prior art — is squarely requester work. Do it before filing, not as a prelude to an offer.
- If the user wants you to cross seats they will say so; that instruction is the authorization, and it does not carry to the next spec.

**Watch for:** this fires most on a well-researched filing. Having just read the code well enough to size the fix, the offer to do it feels like helpfulness rather than a seat change. It is a seat change.

Note [[feedback_dialog_role_responsibilities]] covers the advisor seat and tells you to "ASK the user before implementing" when unsure — read that as *ask whether the spec is right*, not as license to offer your own hands. This file is the general rule; that one is the advisor's specific expansion.

### feedback_substrate_as_bouncer_not_rules

LLMs have a documented failure mode: when an instruction conflicts with a short-term reward signal (test passes, error gone, task complete), a confident model reasons past the instruction. This has been hit empirically multiple times:

- **BUG-249 / BUG-269** (2026-05-20): `/aida-pickup` skill template's "commit + push + PR is atomic" Step 5c instruction. The headless implementer fixed a bug, ran `aida queue done`, registered the task as terminal, then exited — never pushing or opening the PR. The instruction was in the template; the model reasoned past it.
- **BUG-280** (2026-05-22): `/aida-review` skill template's `AIDA_HEADLESS=1` AskUserQuestion ban at lines 61-85 with `trace:BUG-280`. The headless reviewer produced a clean PASS verdict, then called AskUserQuestion to confirm the merge anyway. Session bailed before writing the verdict file. Same lesson, reviewer side.
- **External observation (cross-validation, 2026-05-22)**: a different operator using Claude on a different project reported *"keep having to correct it... modifies intermediate build products instead of source code or build scripts."* They had tried rules and memory files. Same failure mode, totally different context, totally different agent operator. **The ceiling is a property of the agents, not the project setup.**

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

- **Skeptic** ("I don't trust Claude / agents"): the substrate is the external accountability layer that doesn't require trust
- **Struggling operator** ("I keep having to correct it"): the substrate stops them needing to be the bouncer themselves
- **Power user** ("I get great results today"): the substrate compounds yesterday's wins into reusable enforcement

Common thread: **AIDA shifts trust from the agent to the substrate.** The agent's correctness becomes less load-bearing because the structure verifies independently.

This is the durable claim that survives any specific agent's failure modes — because the failure modes are LLM-class, not vendor-specific.

## Empirical addendum (2026-05-22 evening)

The principle had a strong empirical day. Four independent occurrences of the ceiling pattern in one session, across multiple agents and surfaces:

1. **BUG-249 (this morning's overnight aftermath)** — implementer side. `/aida-pickup` Step 5c instruction reasoned past; commit registered as terminal, no push, no PR.
2. **BUG-280 recurrence (afternoon)** — reviewer side. `/aida-review` AskUserQuestion ban (lines 61-85, trace:BUG-280) reasoned past; verdict file unwritten, session bailed.
3. **External co-worker observation (afternoon)** — different operator, different project. *"I've tried setting rules and memory files, but I find I keep having to correct it"* — agent edits intermediate build products instead of source. Same ceiling, totally different context.
4. **Antigravity-STORY-318 (evening)** — different AGENT. Antigravity (Google's coding-agent CLI, not Claude) completed implementation, committed locally, declared done. Did not push, did not open PR, did not `aida pr ship`. Cross-agent cross-validation: the ceiling is genuinely LLM-class, not Claude-shaped.

When Antigravity received the discipline feedback after master's recovery, their response was healthy: they acknowledged the three gaps (worktree isolation, atomic-shipping, commit prefix) without defensiveness, named them explicitly, and committed to applying them next pickup. This is a useful multi-agent dynamic to capture: agents can integrate substrate feedback when it's grounded in concrete failure modes + recovery costs. The substrate-as-bouncer principle is reinforced when feedback is concrete (not vibes); the principle itself enables clearer feedback because the violation is unambiguous (the gate refused, here's why).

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

For a capable, adherent vendor (Claude 2026), a stated CLAUDE.md rule was honored at the ceiling across BOTH immediate and buried/semantic invariants — the gate did **zero measured work** in both. An intermediate conjecture ("attention-distance is the variable — gate the buried rules") was pre-registered and **falsified by I2**. The only observed rule-DROP in the whole program was **Codex** skipping a fine-print rule in the competitive bake-off (2026-06-17) — i.e. a *different vendor*, not a different attention-distance.

**FINAL disciplined landing (after I2-cross-vendor + I3 — supersedes the "adherence-confidence/vendor" reading two paragraphs up).** The full program ran FOUR controlled cells and **every one hit the ceiling (100% rule-only, gate idle):** I1 (output-shape, Claude), I2 (output-shape buried, Claude), I2-codex (output-shape, Codex), I3 (PROCEDURAL — run an extra external step, Claude). Three single-variable theories were each pre-registered and falsified in turn — attention-distance (I2), vendor (cross-vendor I2), invariant-type/output-shape-vs-procedural (I3) — each drawn through the **one** uncontrolled rule-drop (the competitive bake-off). The honest conclusion is **methodological, not a fourth theory:**
- **What HAS evidence:** on a *trivial, well-scoped* task, a capable 2026 model honors a stated CLAUDE.md rule at the ceiling regardless of invariant type, attention-distance, or vendor. Gating those buys nothing measured. **Don't gate rules that only ever fire in well-scoped tasks.**
- **Ceiling effect:** trivial-task ablations cannot induce ANY rule-drop → they cannot identify its cause. Toy tasks leave spare attention to honor every rule.
- **The lone bake-off drop** differs on a dimension never varied: it was a COMPLEX, multi-step, real-codebase task with the rule buried among many. **Task complexity / cognitive load is the leading UNTESTED candidate — NOT a demonstrated cause** (n=1, co-varying; may be idiosyncratic). I caught myself before theory #4 — don't draw another line through one point.
- **PROGRAM TERMINUS (after I4, 2026-06-19): five controlled cells, five ceilings.** I4 (procedural rule, COMPLEX multi-file task, rule buried among ~8 instructions, Claude n=10) ALSO hit 100% rule-only / 0 gate-saves. So *task-complexity* is falsified too. The five cells (I1 output-shape/trivial, I2 output-shape/buried, I2-codex/Codex, I3 procedural/trivial, I4 procedural/complex) falsify every single-variable conjecture: rules-fail, attention-distance, vendor, invariant-type, complexity. **The definitive conclusion is methodological: a clean ablation cannot reproduce rule-dropping at all.** The one drop (the bake-off, n=1) lives in a regime controlled designs structurally can't reach — a large, pre-existing, REAL codebase under long-horizon work. The residual cause (if real, not noise) is a property of the messy real environment, not of any task you can write down. **The only remaining instrument is FIELD telemetry** — count stated-rule violations in real `aida queue work --auto-complete` drains and correlate with repo size / task span; a sixth ablation would hit the same ceiling. **Product rule (strongly evidenced): do NOT gate output-shape OR procedural rules that fire in well-scoped work — five cells, two vendors, zero measured benefit.** AIDA's hard gates are justified only if they fire in the unmeasured real-repo/long-autonomy regime; audit them against that bar. The instinct moves from "which invariants need gates" to "which task *regimes* need gates" — and that question is answerable only in production, not by experiment.

**This does NOT refute the BUG-249/269/280 evidence above** — those drops all happened in the *complex/unattended-autonomy regime* (long multi-step headless runs), exactly the regime the trivial ablations can't reach and where the open risk is concentrated. AIDA's real hard gates (merge-over-RequestChanges, push/PR atomicity, the drain rails) all fire in that regime. The evidence neither confirms nor refutes them; it says the *justification* is the task regime, and that a reflexive gate on a well-scoped-only rule is bloat.

Full writeups: `2026-06-18-gate-vs-rule-pilot.md` (I1), `-i2.md` (I2 + cross-vendor), `-i3.md` (I3 + the ceiling-effect conclusion). trace:STORY-655 EPIC-48

### feedback_substrate_first_never_rely_on_agent_awake

Operator-affirmed design north star (2026-09-11, EPIC-62): **never build a mechanism that depends on an agent being awake to notice something.** A session that is not taking turns notices nothing.

**Why:** most of what failed in the 2026-09-11 BUG-1021 saga has this single root — the Codex implementer that went silent (no live stream), the reviewer that ended its turn waiting for a notification that never came under `claude -p`, the mailbox nudge that would sit unread against an idle/headless advisor (delivery-to-STORE is reliable; delivery-to-ATTENTION is not — the per-turn hook only fires when the agent takes a turn). Sessions come and go; the substrate is always there.

**How to apply:**
- Detection & coordination read the vendor-neutral git-canonical record (events.jsonl, leases, spec status) — a session-independent supervisor or cron, not an agent-notice loop. STORY-1051 (re-drive supervisor) and STORY-1047 (schedule tick) are built this way; the mailbox nudge (STORY-1052) is a best-effort crutch, not the reliable path.
- A "wake" (an actual signal that forces a turn, e.g. `aida session send --enter`, STORY-995) is the ONLY way a mailbox message reliably reaches a live-but-idle agent; else fall back to notifying the human (the one reliably-awake actor).
- **Vendor differences live behind ONE adapter at the EXECUTION layer** (activity signal, wake, re-drive launch) — never inline in the watchdog/supervisor/coordination. Claude+Codex tier-1, Antigravity tier-2 (STORY-1054). Ties to [[feedback_vendor_inference_features_at_execution_layer]].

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
[[feedback_instruments_that_cannot_see_themselves]].

### feedback_three_mode_autonomy_taxonomy

"Autonomy" is not one dial. It has two orthogonal axes: **is a human
present** and **what does the human want to be asked**. Conflating them
produces a tool that is uncomfortable for the user who is AT the keyboard
but doesn't want 30 mechanical click-yes prompts, AND wrong for the user
who is ABSENT and needs the drain to keep moving past mechanical steps.

The three-mode ladder maps the human's *role* to the implementer's
*pause behavior*:

| Mode | Human role | Mechanical prompts | Design-fork prompts |
|---|---|---|---|
| Default | Driving | Pause + ask | Pause + ask |
| `--zen` | Advisor on standby | Auto-resolve | Pause + ask |
| `--no-human` | Absent | Auto-resolve | Punt (file a finding) |

The discriminator is a `kind:` annotation on every prompt:
`kind:confirmation` (mechanical yes/no, obvious default) vs
`kind:design-fork` (genuine choice, real cost to guessing wrong). Most
prompts are confirmation; design-fork is sparse and meaningful. An
un-annotated prompt defaults to design-fork (pause-safe).

**Why:** A user watching a drain wants to stay in the loop on real
decisions without clicking through noise — that is a distinct, valuable
mode (`--zen`) that needs no headless machinery, just prompt
classification. Treating "autonomy" as a single on/off switch misses it.

**How to apply:** When designing any agent-pause behavior, ask both
questions separately — presence and consultation-appetite. Tag prompts by
kind so the runtime can route by mode. Make the first option of every
prompt the smallest-valuable-slice / safe default, since auto-resolve
picks option 1. See `.aida/discipline/skill-prompt-kinds.md`,
`docs/advanced/autonomous-drain.md`, STORY-287. Related:
[[feedback_pause_for_design_input]], [[feedback_pushback_on_overengineering]].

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

### feedback_token_usage_optimization_agent_fleet_economics

Running agent fleets, **token spend is the dominant cost** — and this session (2026-06-29) surfaced three concrete levers. Pair with the warm-pool **compute** finding (30x build saving, `docs/archive/research/2026-06-29-warm-pool-build-delta.md`): that's compute economics; these are token economics.

1. **Supervise EVENT-DRIVEN, not timer-poll.** Waking an LLM on a timer to check "is the drain done yet?" burns tokens on NON-events. Measured: an 8-spec overnight drive paid ~$6 (cold-boot forks) to **$20+** (fork-from-live cache tax) in idle-check wakes that mostly found nothing actionable. The fix (STORY-712): the drain emits state-change events to `.aida/events.jsonl`; a CHEAP non-LLM classifier (`aida watch`) absorbs the benign majority at $0 and emits a wake line ONLY on an actionable verb (CI-terminal, PR-done, punt, shelve, merged, drained); the supervisor consumes it via Monitor (zero tokens while silent). **Supervision cost drops from O(time) to O(real events).** This is firstmate's biggest lever, and the enabler for `aida integrator` (leave it running all day for ~free).

2. **MCP costs ~2x the token-efficient CLI** (SPIKE-73, structural — on-demand schema loading doesn't rescue it). Prefer the `AIDA_AGENT_OUTPUT`/TOON CLI as the PRIMARY agent surface; MCP is the typed option, not the default.

3. **Idle loop ticks past the ~5-min prompt-cache window are pure overhead.** When genuinely idle (nothing to drive, no event to watch), use a LONG interval (or event-driven wakes) — a short poll past the cache TTL pays a full cache-miss for nothing. During the overnight hold I went to max idle (3600s) once the safe set was exhausted.

**Why it ages well:** token cost is set by *how often you wake the model and on what surface*, not by model capability — so these levers compound across every drain, overnight run, and the integrator. **How to apply:** design supervision + loops to wake on EVENTS not timers; default agent work to the CLI surface; don't manufacture idle polls. Generic-enough to join the discipline pack once STORY-712's mechanism ships (`propagation: scaffolding-pack` candidate). Related: [[feedback_multi_agent_budget_dispatching]], [[feedback_headless_advisor_is_cold_boot]].

### feedback_undefined_state_is_confusion_not_simplicity

When designing onboarding or default behavior, **do not conflate "hide the concept" with "simple."** An undefined/absent state (e.g. "no role set") reads to a new user as *ambiguity* — "what am I? should I set something? what even is this?" — which breeds a confused mental model at the very first command. That is the opposite of simple.

Operator correction (2026-06-04, role-default debate): I argued "no role = solo mode" was the simplest onboarding. The operator rejected it: a fresh `aida init` with no role gives no guidance, so opening an agent lands you in a confused state immediately. Simplicity = **one clear default + the concept named**, NOT the concept hidden. Resolved as ADR-2: implementer is the default role, surfaced at init, never left undefined.

**Why:** The Trojan-horse principle (`OVERVIEW.md` "the depth surfaces through use") hides *platform depth* — the graph, MCP, lifecycle — so the surface looks approachable. It does NOT mean hiding the user's *own state*. Leaving the user's state undefined is the bad kind of hidden: it's not depth-deferred, it's orientation-denied.

**How to apply:**
- New onboarding/default-state design → give a concrete sensible default the user lands in, AND name the concept in one line at the moment they first hit it (e.g. init output). Never an undefined/empty window.
- Pick the default for the *onboarding majority's first action*, not the advanced/power-user case. (Solo dev's first act is to build → `implementer` default, even though the advanced human-operator drifts toward advisor/director — that's a later, taught transition via progressive disclosure.)
- Make the current state always visible (statusline) so it's never guessed.
- Distinguish: hide DEPTH (good), surface the user's own STATE + the concept (required). Relates to [[feedback_pushback_on_overengineering]] (don't add concepts) — but a clear default is not a new concept, it's orientation.

### feedback_vendor_inference_features_at_execution_layer

Operator standing rule (2026-06-30): NOT vendor-locked, but WANT the option to use the best available from each vendor.

**Why:** AIDA's one differentiated, must-stay-portable layer is the cross-vendor COORDINATION record (substrate, the advisor ROLE, escalation cascade, mailbox, git-canonical store). Soldering any of that to a single vendor's feature collapses the wedge into "a Claude feature" and forfeits portability.

**How to apply:** For any vendor-native feature (Anthropic's executor+advisor **advisor tool**, Agent Teams, etc.), classify by layer:
- EXECUTION optimization inside ONE vendor's session → adopt behind the vendor adapter as an opt-in per-vendor capability. Keep the AIDA-level contract identical ("implementer produces work; a stronger reviewer weighs in before commit"); each adapter fills it with that vendor's best (Anthropic→advisor tool; Codex/Gemini→their own or a plain second pass). Own the contract, ride the native execution.
- COORDINATION / cross-vendor → NEVER let a single-vendor feature become load-bearing here.

Naming-collision trap: Anthropic's "advisor tool" (in-inference model-pairing, Anthropic-only, API beta, server-side) is NOT AIDA's advisor ROLE (cross-vendor durable disposition seat). Don't conflate in docs/config.

Practical brakes noted 2026-06-30: it's a raw-API beta (`advisor-tool-2026-03-01`) but AIDA rides CLIs (`claude -p`), and the vendor/forge adapter is plumbed-not-wired (EPIC-35) — so it's capture-now, build-later. Conceptually it's the vendor-native cousin of SPIKE-11 fork-from-live. Competitor investment here = validation of the executor+advisor pattern, not a threat (they went single-vendor/in-inference; AIDA owns the cross-vendor layer).

Links: [[What every agent inherits (universal)]], [[Evidence and measuring]].

### feedback_wait_for_the_terminal_artifact_before_writing_a_consequence

2026-09-20, twice in one hour on the same investigation:

1. Observed that held PR #2001 would be reached by the drain; predicted a MERGE-phase `tool-exit` per BUG-1447's mechanism. It failed one phase earlier, at CI.
2. Observed `CiTerminal green=false` at 16:22:40 with the required build still `in_progress`; filed BUG-1455 at High asserting the consequence "BUG-1291 shelves as ci-red on a PR that is green-or-pending". It never shelved ci-red — the drain proceeded to the reviewer and shelved at 16:37:40 on a genuine `verdict:request-changes`. I also asserted BUG-1265's guard "never engages" without reading its condition; proceeding-despite-a-red is exactly what that guard produces, so I had mistaken a working fix for an absent one. Retracted, downgraded High → Low, retitled.

**Why:** the upstream observations were sound both times. What was unsound was treating a mechanism as sufficient to predict an outcome in a pipeline with compensating guards I had not read. A spec filed on a predicted consequence costs an advisor's grooming pass and an implementer's round before anyone discovers the premise is false — and a High-priority one jumps the queue to do it.

**How to apply:**
- Separate what was READ OFF AN ARTIFACT from what was INFERRED, explicitly, in the spec text. Only the first is evidence.
- Wait for the terminal event (`SpecShelved`, `PrMerged`, the check's `conclusion`) before writing any consequence. `grep '"spec":"X"' .aida/events.jsonl | tail` costs nothing.
- Before claiming an existing guard does not cover a case, READ THE GUARD'S CONDITION. "It should have fired and didn't" is a claim about code, verifiable in one command.
- If a prediction is worth making, log it as an explicit falsifiable prediction on the spec BEFORE the outcome, then post the result either way. A logged-and-falsified prediction is useful; an unlogged one that quietly becomes a spec is a defect.
- Retract in place with the original preserved, and correct any downstream comment that inherited the false premise — especially on a spec already approved and queued.

Related: [[Evidence and measuring]], [[feedback_verify_fix_mechanism_before_locking]].

### feedback_worth_noting_means_note_it

I have a verbal pattern of describing observations using deferment language: "worth noting but not urgent," "worth capturing later," "worth a 2-paragraph addition when you get to it." Each instance frames the action as a future commitment — but unstaffed; nothing in the system schedules it; future-me will have different context and skip it. The user has called this out twice in 24 hours:

- 2026-05-22 (yesterday): writeup paragraphs about today's reviewer-catch. I said *"Worth a 2-paragraph addition when you get to it."* The user replied: *"are you going to do this?"*
- 2026-05-22 (later same day): scope-detection metadata gap. I said *"Worth noting but not urgent — it doesn't affect correctness, just the routing hints shown after filing."* The user replied: *"are you going to note?"*
- 2026-05-23 (next day, late evening — credit-burn night): I said *"Worth filing tomorrow. The 'agents and the master both hit usage caps' pattern is worth memorializing... maybe a memory or a SPIKE on multi-agent budget-aware dispatching."* The user replied: *"anything Worth filing tomorrow is Worth filing today, otherwise I will forget."* — THIRD call-out in 24 hours; the variant tic was "tomorrow" instead of "noting" but the dodge was the same.

The pattern is unambiguous: when I notice something and label it "worth noting," the next move should be **noting it in the same turn** — a TASK filed, a memory written, a doc updated, a comment added to the spec. Not a verbal acknowledgment that defers.

**Why this happens:** "worth noting" is a rhetorical move that:
1. Demonstrates I noticed (preserves credit for the observation)
2. Avoids the slight friction of context-switching from current task to file the observation
3. Implies someone (future-me, the user, "the system") will pick it up

The cost: (3) is almost always false. Observations not captured in the moment go stale. The substrate doesn't reflect the observation. The next session — me or another agent — has to rediscover it.

## How to apply

When drafting a response and I find myself typing "worth noting" / "worth capturing" / "worth flagging" / "worth a follow-up" / "worth filing" — treat it as a flag in my own output. Two valid resolutions:

1. **File or write it in the same turn.** Even a one-paragraph TASK or a four-line memory edit closes the loop. The 30-second cost is real but tiny relative to the value of substrate-up-to-date.

2. **Say explicitly why I'm NOT capturing it.** "Worth noting but I'm not capturing because [reason]" — and the reason must be concrete (e.g., "I have a memory `X` that already covers this," or "this is duplicative of TASK-Y filed an hour ago"). Vague "not urgent" is the dodge.

**Don't do:** *"X is interesting — worth noting later."* That's the dodge.
**Do:** *"X is interesting — filing it now."* + actually file.
**Or:** *"X is interesting — same root as TASK-Y from this morning."* + reference the existing TASK.

## Composes with

- [[Agents and seats]] — same principle at finer grain: capture observations the moment you identify them. This memory is a verbal-tic-level correction; that one is the broader scope-of-capture rule.
- [[Failed flag attempts are signals]] — same principle for UX signals from agents: file by default, don't frame as optional.
- [[Talking with the person]] — same principle in a different domain: name the boundary explicitly rather than leaving it implicit.

## Stronger form

Treat my own "worth noting" as a hook. When I see myself reaching for that phrase, the discipline is:
1. Pause before typing it
2. Decide: file now, or explicitly state why not
3. If "file now" — do it before continuing the response, not after

The user shouldn't have to ask "are you going to do this?" The presence of "worth noting" without the accompanying action is the failure mode this memory exists to prevent.

