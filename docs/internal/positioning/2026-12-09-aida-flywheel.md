# AIDA as a flywheel: where it compounds, and where it leaks

<!-- trace:DOC-207 | ai:claude -->

*Dated read, 2026-12-09. Frozen once merged; supersede with a new dated file rather than editing this one.*

A flywheel is a self-reinforcing loop: the output of each cycle makes the next cycle faster, cheaper or more reliable, instead of starting again from zero.

AIDA has four such loops. Each one below carries first-hand evidence from the product and advisor seats running AIDA's own delivery on 2026-12-09. The day shows where they work and where they still leak. The leaks section matters as much as the loops.

## 1. The intent and memory loop (the core product loop)

Coding agents usually start each session cold. They re-derive context from code, and decisions and rejected alternatives disappear with the chat logs.

- Work lands with a spec, acceptance criteria, `// trace:<SPEC-ID>` links and commit trailers.
- The git-canonical graph (`aida-store`) grows.
- The next agent starts from why the code exists and what was already rejected (`aida why`, `aida graph impact`, MCP).
- Better-informed changes land with less rework and add richer links to the graph.

The store holds what code cannot: what was rejected, what was deferred, and what is still only an aspiration.

**Seen in practice.** Advisor rulings recorded on a spec steered every implementation lane. Review findings that did not block were deferred onto the spec as comments (three on BUG-2909, one on BUG-2868), so nothing was dropped when a PR was cut down to land.

**The same mechanism cuts both ways.** A sign-off for a *later* slice, recorded on a spec while an earlier round was queued, became that queued lane's leading instruction. The lane started building the wrong slice (BUG-2807 again; it cost three lane starts in one day). A store that agents trust must also be right about which statement governs.

## 2. The failure-to-ratchet loop (quality)

When a mistake is caught, the goal is a permanent guard, not a one-off fix.

- An agent ships a subtle bug or a bad pattern.
- The independent reviewer seat or a CI gate catches it. Non-blocking findings are filed automatically, so nothing drops.
- The lesson becomes a mechanical guard: an AST or security ratchet, a golden CLI or JSON snapshot, or a protocol update.
- Future agents cannot repeat that failure class. Trust rises, and so does the autonomy level work may run at.

**Seen in practice.** Must-fail evidence is now routine: every fix round shows its new test failing with the fix reverted. Review findings on #5594, #5598, #5600 and #5603 were specific enough to turn straight into bounded fix rounds.

**Where it leaks.** Many lessons stop one step short of a guard. They become prose instead: memory notes, standing orders, brief boilerplate, a seat's checklist. The fix for BUG-2807 is still a manual dry-run check before every launch. Prose ratchets decay with each context rotation and must be re-read to work. The measure of this loop is how many lessons reach code, not how many are written down.

## 3. The self-hosting loop (AIDA building AIDA)

AIDA orchestrates the agents that develop AIDA: worktrees, queues, leases, review watch, drains and merge trains.

- Running the pipeline exposes delivery friction.
- The friction is filed at the front of the queue.
- Fixing the machinery speeds up every later PR and needs less human hand-holding.

**Seen in practice.** In one morning the pipeline surfaced, among other things:

- a shared lane build-cache server that pinned the seat it started in, so the seat could not be ended;
- a spec left "in progress" with no lease after a seat was ended by hand;
- a launcher that exited before reading its queued entries;
- a sibling slice refused because its spec still had an open PR.

Each is a candidate for the front of the queue, which is the loop working. Each also cost landing time that day: nothing reached main for almost three hours.

## 4. The cross-vendor loop

The decision record lives in git, not in one vendor's chat history. Switching or mixing agents (Claude Code, Codex, Antigravity; separate implementer and reviewer seats) does not reset what the project knows.

**Seen in practice.** A Codex lane finished a fix and was then cut off by its vendor's content filter before publishing. Its seat and the spec's rulings survived, so a Claude seat saved the work from outside the seat, re-ran the gate and published it unchanged. No work was redone. Codex and Claude reviewers judged each other's work against the same recorded findings.

## Where the flywheel still has drag

- **Control-plane overhead.** [SPIKE-86](2026-09-24-spike-86-positioning-from-engineering.md) (measured 2026-09-24) attributed 50.9% of changed lines over 30 days to the control plane, which keeps the store honest under unreliable agent writers. The intent layer itself got 6.6%. Much of the flywheel's energy still goes into overcoming its own friction.
- **Review throughput is the governor.** The loops turn only as fast as work clears review. On 2026-12-09 every open PR sat between a "changes requested" verdict and its next round. The operator's landing rules (only serious findings block; one fix round, then land, shrink or close) exist to keep this from stalling the wheel.
- **Prose competes with the store.** CLAUDE.md, skills, discipline docs, memory notes and handoffs are easier to reach than a store query. A good-enough prose answer often arrives first and suppresses the query that would have been exact (SPIKE-86, comment of 2026-09-21).
- **Cold-start cost.** A new repository pays the capture cost before `aida why` and `aida graph impact` pay back.
- **No run-to-skill loop.** AIDA cannot yet turn a successful ad-hoc run into a reusable command or skill. Today such workflows live in seat scripts and notes (see the [2026-05-29 competitive analysis of dynamic workflows](../../archive/competitive-analysis/2026-05-29-claude-code-2.1.154-decompose/01-dynamic-workflows.md) in docs/archive).

## What would make it compound faster

1. Turn recurring lessons into code before writing them down: BUG-2807's leading-ruling check belongs in the launcher, not in a checklist.
2. Measure the ratchet: the share of review findings and incidents that end as a test, guard or schema rather than as prose.
3. Measure the governor: time from a "changes requested" verdict to the next pushed head, and the longest gap between landings each day.
