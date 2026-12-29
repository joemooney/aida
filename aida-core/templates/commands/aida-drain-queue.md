---
description: Run /aida-drain-queue.
---
# Drain Your Role's Work Queue

Assemble a correctly-phrased `/goal` autonomous loop that drains your
active role's queue — one item at a time, until it is empty.

## Instructions

Follow the workflow in `.claude/skills/aida-drain-queue/SKILL.md`:

1. Resolve the parameters from `$ARGUMENTS`: `--mode review|merge`
   (default `review`), `--role <name>` (default the active role),
   `--batch <tag>`, `--max <N>`, `--dry-run`.
2. Confirm the queue is non-empty: `aida queue list --role <role>`
   (add `--batch <tag>` when set). If empty, stop — nothing to drain.
3. Assemble the `/goal` text from the skill's template. Two rules the
   skill exists to enforce:
   - **Real command flags only** — `aida queue work` with no id picks
     up the head item; there is no `--next`.
   - **Mechanism clause matches the mode** — `review` keeps the
     reviewer in the loop. After the PR, run `aida session end <ID> --yes` with
     the full session ID for this pickup (printed at pickup and listed by
     `aida session leases`). Check that it succeeded before continuing.
     If it fails, stop and report. This queues a Review PR-N story.
     `merge` skips that handoff and still needs an independent approval
     already on the PR.
4. With `--dry-run`: print the assembled `/goal` text and stop.
   Otherwise: invoke it as `/goal <text>` to start the drain.
5. For an unattended / overnight loop, wait on the drain **event-driven**
   — `Monitor(command: "aida watch --emit-wakes", persistent: true)` —
   and restart that shell-side watcher if it fails. Never use model-side
   `CronCreate`, `/loop`, or `ScheduleWakeup` polling. See the skill's
   "Waiting between items" section. <!-- trace:BUG-1589 | ai:codex -->

Pairs with `/aida-pickup` (the per-item loop body) and `aida goal`
(machine-checkable completion conditions).

ARGUMENTS: $ARGUMENTS
