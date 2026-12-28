---
description: Run /aida-pickup.
---
# Pick Up Next Queued Item

Pull the next item routed to your active role, work it, mark it done.

## Instructions

Follow the workflow in `.claude/skills/aida-pickup/SKILL.md`:

1. Show the active role and queue head (`aida queue next`)
2. If `aida findings list --count` is non-zero, surface a one-line nudge that findings await triage
3. If the queue is empty, stop — don't fabricate work
4. Confirm pickup — **an item id passed as the argument IS the consent** (the operator or
   orchestrator typed it; do not ask again), and under a headless session (`AIDA_HEADLESS=1`)
   never ask anything: there is nobody to answer, and an unanswered question ends the session
   with no work done. Only a bare `/aida-pickup` in an interactive conversation pauses to
   confirm. Then `aida edit <id> --status in-progress`
5. Render the picked-up spec as a card so its contract stays in terminal scrollback (`aida show <id> --card`; `--brief` / `--full` for autonomous drains or deep dives)
6. Drive the implementation, add `// trace:<id> | ai:claude` comments, and run targeted tests.
   In a native sandbox (`AIDA_CONTAINMENT_POSTURE=native`), Git metadata is read-only:
   leave edits uncommitted, write a final handoff with changed files, validation results and
   any blockers, then exit. Every native lane with finished work must declare it with
   `aida ship -m '[AI:codex] type(scope): subject (ID)'`, adding `--partial-slice` if any
   part remains open. If the exit is clean, the host commits, pushes and opens the PR after exit.
   The host holds undeclared work for triage. It is committed in the seat, not published.
   <!-- trace:BUG-3017 | ai:claude -->
   The trailer is derived from the declaration (`(Refs ID)` when partial or when
   child slices are outstanding), and a completing push marks the spec Done.
   This only records a lease-bound declaration; failed exits always retain Refs.
   <!-- trace:TASK-3876 | ai:codex -->
   <!-- trace:BUG-2696 | ai:claude -->
   Omit `--commit-body-file <UTF-8-file>` when no body trailers are needed.
   <!-- trace:TASK-3735 | ai:codex -->
   For required commit-body trailers such as `Help-Golden: unchanged`, add
   `--commit-body-file <UTF-8-file>` to that declaration. Store the file outside
   the checkout (for example under `/tmp`) so host staging does not commit it. The host also accepts it
   with `--from-seat <clone> --commit-pending '<subject>'`.
   <!-- trace:BUG-2493 | ai:codex -->
   <!-- trace:TASK-2902 | ai:codex -->
   Do not attempt commit/push/PR creation
   or `aida queue done` from this seat. The host finishes queue completion after publication.
   In other postures, commit the implementation.
7. Outside a native sandbox, `aida queue done <id>` atomically completes + removes from queue
8. Under a headless drain (`AIDA_HEADLESS=1`), file conversational flags as draft findings (Step 5b)
9. Optionally offer to grab the next item

Pairs with the `advisor` role on the producer side (`aida queue add <id> --for <role>`).
