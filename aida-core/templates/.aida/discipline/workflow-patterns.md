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
- Before you hand out a task, run the check that its acceptance names, and correct the acceptance if the wanted result cannot be reached.
- Before you file, read the titles in `aida queue list --all`, because work in progress is the likeliest duplicate. Two branches that do the same thing under different names are a sign of a double spec, not an ordinary merge conflict. Before you close the double, move its measurements to the other spec, and whatever only it has.
- For a change to a file format, an interface or a rule that others rely on, write a short sketch on the spec and get agreement before you write code; a small, clear repair needs none.

For the repair rule, see [Reviews](#reviews).

## Evidence and measuring

- Two agents that agree after looking at the same file, program or output are one observation, not two; before you count agreement as proof, measure once more from a fresh source.
- To claim that a certain rule or setting causes something, take it away and look again; a tool that names one matching rule does not say that no other rule would do the same.
- An empty result and a failed query look the same: check the exit status, report "query failed" separately, and never let an error handler return zero as if it had measured.
- An explanation that fits is not yet the cause: ask where else it predicts a failure, and look there, first of all at the last run that passed. When you confirm the diagnosis of somebody else, say whether you checked that the mechanism exists or that it caused this event.
- Before you state how many there are, or that there are none, run the command without `head`, `tail` or a line window and count. Never shorten the output of a command that writes, and read a test result in a step of its own before you push.
- Some cases in a row are not a rate: count all cases before you name a share, and if they cannot be counted, say so.
- To find every place that changes a value, search for the value itself, not for one way of writing it, because such a list looks complete and is not.
- Date an event by its own record, not by a file time or from memory, and if you worked out its reason from the records around it, say so.
- Reproducing a failure does not prove its reported cause: before you plan the repair, also test a case where that cause is present and one where it is absent.
- Say with every number how you got it (measured, calculated, one sample, estimated), because a calculated number reads like a measured one and somebody will act on it.
- Write down a consequence only when it has happened, and until then call it a prediction; before you say that a guard does not cover a case, read its condition. If something you wrote turns out wrong, correct it at once in the same place, and wherever it was taken over.

## Tests that can fail

- A check that compares two things must fail when one of them is missing; prove that by deleting the thing, because "I could not look" must never be shown as "all is well".
- Before you loosen an assertion, find the other one in that test that would still catch the fault, and name it in a comment; if there is none, the test can no longer fail for its reason, however stable it looks.
- When a test seems impossible to make fail, undo exactly what it is meant to protect and run it; if it still passes, it proves nothing.
- A check that a generated file is up to date must delete the file, generate it and then compare; if it only generates over the old file, it also passes when the generator never ran.
- Run a new check, linter or report on its own source and its own output before you call it done, because its own case is the one it misses.
- When a change tells two cases apart, break it in both directions, once so that the new case is missed and once so that the old case is caught too; each time a different test must fail.

## Reviews

- A check that is still running is not a pass: wait for it, or write "result not read" in the handoff, so that nobody builds on a failure.
- The implementer shows both directions: a test fails without the change, and a test fails when the new rule accepts or refuses too much. The reviewer measures whether the claims about the change are true. Neither can do the part of the other.
- Green checks are no answer to a review finding: the tests often share the fault, so a finding is closed by a change or an argument.
- Ask for a repair at the one place all paths go through, or by a rule ("every status that is not final"); a list of places to patch leaves the fault for the next path somebody adds.
- Nobody reviews their own change: another agent or a fresh session reads the diff, not the summary, compares it with the acceptance of the spec and gives a clear verdict; if it stays unsure, a person decides.
- Before you call a pull request ready, read its review with `aida review verdict PR-<N>` and compare the reviewed commit with the current one. "Mergeable" and green checks say nothing about the review, and no verdict means not reviewed. Name both, checks and review, when you report.
- When a change adds a second writer or caller beside an existing one, look for each guard of the old one in the new one, because tests of the normal case do not show a missing guard.
- Where a call leaves out an optional argument that makes a check stricter, ask whether that was meant, because the weaker check still passes its tests.

For the list of affected places, see [Goals and prompts](#goals-and-prompts).

## Shell and processes

- Before you pass the content of a file to a command that overwrites something, check that the file exists and is not empty: if the step before failed, empty text replaces the good one.
- Before you confirm, clear or approve something for somebody else, read the newest entries on that spec (`aida show <ID> --comments`): if the action is already recorded, stop.
- Do not put text with backticks or `$(...)` between double quotes on the command line, because the shell runs it and silently cuts the text; write it to a file and use `--description-from-file` or `--body-file`.
- Do not wait for a process by searching command lines, because the search finds itself, your own prompt and dead processes. Keep the process number from the start, or wait for a last line that the job writes with its exit status; stop processes by number too.
- A pipe hands on the exit status of its last command, so a failed test followed by `| tail` looks like a success: write the output to a file and check the status of the test itself.
- A process name does not say which project it belongs to: to learn whether a drain is running here, ask `aida drain status`, not the process list.

## Agents and seats

- Write the spec before you start work on a new theme, and do not stretch an old spec over it: a trace comment that names the wrong spec misleads everyone who later asks why the code is there.
- File a problem when you notice it and say what you filed; "worth noting" without a filed spec or finding is lost when the session ends.
- Say for each claim whether you checked it yourself or another agent reported it, and repeat the check yourself before a decision rests on it.
- When you are asked to work down the backlog, `aida why <ID>` decides whether a spec is ready, not your feeling: "low priority" and "only a follow-up" are not blockers.
- When you have handed over, end your session: an idle one keeps its leases and its checkout, and others wait for it.
- A living process is not a working agent, because a finished agent can wait at its prompt for hours: judge by new output, commits or processor time.
- When you pass on what a person decided, say that it is passed on and when it was said, because the receiver cannot check it. When you receive such a message, act on what you can check, and ask the named source before you answer a claim it is said to have made.
- Do not send one message with "you" in it to two agents, because one of them takes credit or blame that belongs to the other; write to each separately or use names. Before you record that somebody tested or checked something, look up who did it.
- When a command is refused, read what the refusal objects to, and try the documented form with fewer rights before you report the tool as unavailable; never go around the refusal. Check a blocker you took over from an earlier session once yourself.
- Your role limits what you offer, not only what you do: if you are not the implementer, end with the spec you filed or the work you handed on, not with an offer to build it. If the person tells you to build it anyway, that holds for this one spec.
- An agent that is not in a turn notices nothing, not even mail, so put what must not be missed into the store, where a scheduled job, the next session or a person will find it.
- Let a waiting agent be woken by an event, for example with `aida watch`, not by a short timer, because every wake-up costs tokens, also when nothing has happened. If there is no event to wait for, choose a long interval.

## Talking with the person

- Put text that the person should paste or run into a block of its own, say above it for whom it is, and keep your reasons outside, so that nobody has to ask which part to use.
- If a person pastes a password or token into the chat, tell them at once to replace it, do not repeat it anywhere, and ask them to set it as an environment variable or in a file that git ignores.
- When asked what is next, name the best next action without advice about rest or tomorrow; the person decides about their own time.
- Use plain words with the person, and if a term of the tool cannot be avoided, explain it in the same sentence the first time; do not make up short names of your own.
