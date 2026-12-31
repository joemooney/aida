---
name: Capture observations as filings — backlog is a valid state; refusing to file loses the observation
description: When you identify a bug, papercut, or gap, FILE it (low priority / status approved / un-queued = backlog is fine). The over-engineering caution applies to BUILDING speculative infrastructure, not to CAPTURING observations. Capture and prioritise are separate.
type: feedback
propagation: scaffolding-pack
originSessionId: 1bf450af-f9e9-49d0-a098-79696b14cefc
---
When the advisor identifies a real observation — a CLI papercut, an outcome-model gap, a discoverability friction — **file it.** Don't withhold capture in the name of "concentration." `priority: low` / `status: approved` / un-queued IS the right captured state for non-urgent observations. The act of filing IS the substrate-building work; refusing to file LOSES the observation.

**Why:** 2026-05-19 — over the course of one session I kept identifying real papercuts (`aida queue move` false-success on an absent target; orchestrator misclassifying *"PR deliberately held"* as phase-1 failure) and saying *"won't file unless you say so"* / *"concentration discipline."* One `aida add` saves an observation for later review. An unfiled issue can disappear for good.

**File substantive observations promptly, even if they belong deep in the backlog.** Waiting for permission risks losing them when someone switches tasks. Tell the user what you filed so they can dismiss it or lower its priority later.

**The distinction I was blurring:** [[feedback_pushback_on_overengineering]] is about not *building* daemon-grade infrastructure speculatively, or filing EPIC-shaped work as if it were MVP. It is NOT about refusing to *capture* small observations. The advisor-role's explicit responsibility (see [[feedback_dialog_role_responsibilities]]) includes *"capture friction as filings"* — that is the duty, not the over-reach.

**How to apply:**
- **File without asking.** Skip the *"want me to file?"* offer. If the observation clears the substantive-vs-nit bar, just file and report. The user can dismiss / de-prioritise / re-tag after the fact.
- When you observe a real bug / papercut / gap, file it the moment it's observed. Default: `priority: low` (or `medium` if it bit you in-session), `status: approved`, tagged for searchability — and add `backlog` as a tag if it shouldn't auto-be-queued.
- Backlog state = filed-but-not-queued. Use it. The spec graph carries the observation; the queue is the working subset. Don't conflate the two.
- Do not delete or downgrade captures because they "aren't urgent." Priority is the lever, not capture-or-not.
- The over-engineering caution kicks in at IMPLEMENTATION time — *"smallest valuable slice + revisit trigger"* — when the spec is picked up for work. At filing, capture cleanly.

**Composes with** [[feedback_dialog_role_responsibilities]] (the advisor's capture duty), [[Agents and seats]] (proactive capture), [[When to file an observation (rather than an immediate BUG / TASK)]] (capture during work), [[feedback_pushback_on_overengineering]] (pushback applies to build, not to file).
