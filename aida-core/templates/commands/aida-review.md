---
description: Run /aida-review.
---
# AIDA Review

Drive a PR review through checklist and verdict; record waiting for external evidence, or proceed to merge and completion after approval.

## Usage

```
/aida-review              From inside a reviewer session whose scope is PR-N, auto-detect
/aida-review --pr 7       Explicit PR number
/aida-review --merge-only Skip the per-spec walk, just gate on CI and merge if green
/aida-review --delegated  Opt-in to delegated review via @claude review once trigger
```

## Instructions

Follow the workflow in `.claude/skills/aida-review/SKILL.md`:

1. Resolve the PR number from the active session lease's scope, or accept `--pr N`
1a. `aida review claim --pr N` to mark PR-N under review, so a merge surface refuses to land it before your verdict; `aida review record` (step 6) clears it
2. `aida review prompt --pr N --write .aida/review-prompt-pr-N.md` to generate the per-spec checklist (STORY-67)
3. Walk each spec: read the diff against the applicable criteria in the generated worksheet, check the evidence, post a ✅ PASS / ⚠️ PARTIAL / ❌ FAIL verdict with evidence; approve despite pending CI; use WAITING only for independent host evidence or a specific named test result needed for judgment
4. Fix-forward mechanical issues (fmt drift, cfg-gated tests, typos) as small commits; never fix-forward semantic gaps
5. Record approval independently of pending CI, applying the review decision fixtures below. Gate merging on required CI green. If independent host evidence or a specific named test result needed for judgment is unavailable, record `waiting` with dependency, responsible actor and resume condition, omit `--finding`, then stop for a fresh review at the current head.
**Standalone headless draft contract:** when the launch prompt supplies an
absolute `draft.json` path and an `aida review submit-draft <launch-dir>`
command, write the closed version-1 data-only JSON contract to that path, then
submit the draft with that command. If it refuses, fix the draft as the message
says and resubmit. Exit only after the submission is accepted.
Include the full reviewed SHA, complete summary and all findings. Any
unresolved finding means request-changes. This supersedes the record command
below, including on resume or after a refused legacy record attempt. Do not add
identity, grants, attestations, receipts, covered specs, commands or
destinations. The parent validates and records the accepted draft; do not claim
in-sandbox recording succeeded.
<!-- trace:BUG-2564 | ai:codex -->
<!-- trace:BUG-2707 | ai:claude -->

6. **Record the verdict FIRST** — before the PR comment, before any merge, before exit.
   This is the orchestrator's phase-3 → phase-4 handshake; a review that skips it reads as
   "the review did not complete" no matter how good the prose verdict was, and the PR comment
   is only its human-facing projection. Run:

   ```
   aida review record <SPEC> --pr N --verdict approved|request-changes|rejected|waiting \
     --summary "one line of why" \
     [--finding "concrete issue for the rework implementer"]
   ```

   The verb writes both the spec verdict and the handshake file
   `.aida/review-verdicts/PR-N.json` at the DRIVE ROOT — correctly even if you checked the PR
   out into another directory, which is exactly the case where a hand-written file lands
   somewhere the orchestrator never looks. (Hand-writing the JSON — `{"verdict": "Approved",
   "summary": "…", "mode": "orchestrator-phase-3", "findings": []}`, verdict one of `Approved` /
   `RequestChanges` / `Rejected` / `waiting` — still works, but only from the original repository root.)
   Under a headless drain, when a merge needs a human (irreversible migration, uncertain
   provenance), add `"merge": "escalated-to-human"` to the handshake file instead of merging.
7. Post a consolidated review comment with the verdict table
8. Interactive sessions: pause for explicit user confirmation before `gh pr merge N --squash`.
   Headless (`--no-human`) sessions: never prompt — act on the verdict-file default
9. After merge: `aida edit X --status completed` for each passing completing spec. Leave Refs-only specs and partials/fails In Progress
10. If a STORY-66 auto-queued `Review PR-N` story exists, mark it Completed too via `aida queue done`
11. Hand off — the user runs `aida session end <session-id>` themselves from outside the worktree

Pairs with `/aida-pr` (implementer side) and `/aida-code-review` (orthogonal exhaustive audit — NOT a substitute).

<!-- trace:BUG-2500 | ai:codex -->
<!-- trace:STORY-2697 | ai:codex -->
When there are no actionable defects, record APPROVED even if CI is pending or running; state "CI pending at review time" in the rationale. Readiness evaluates later CI results under the effective landing mode; a fix creates a new head requiring fresh review (or eligible clean-merge carry-over), with destination-head CI still required. Existing ship CI opt-outs are unchanged. Existing CI-only WAITING records are not migrated and still require fresh review. Readiness checks CI at the exact head. In review-gated mode, required checks must pass. On a fresh base, an open red-main episode may cover other failed checks. A stale base requires successful latest FULL CI at the exact head. WAITING is reserved for independent external evidence (such as an operator-only canary), or a specific named test result on which the reviewer's judgment depends. Name the dependency, responsible actor and resume condition, with no substantive findings. In review-gated mode, pass repeatable `--needs <kind>:<detail>` (test, artifact, check or actor). WAITING requires a specific dependency. An aggregate check or CI tier marker alone is refused.

A review blocked on that independent evidence records `waiting`
(displayed `WAITING`), with a summary naming the dependency, responsible actor
and resume condition, and no substantive findings. Code defects still require
`request-changes`. Waiting blocks completion and merge without implementer
rework, repeat-findings credit or a Rework hold. Existing holds remain intact.
Only a fresh recorded review at the current head ends the wait; green CI or
a changed head alone does not. There is no automatic resume service.

<!-- trace:BUG-2508 | ai:codex -->
A red merge-hold-gate or supervised human/advisor clearance that this review's own fresh APPROVED verdict can release is not external evidence: record approved when there are no actionable defects. Approval does not release the hold or authorize merge; leave clearance to the authorized actor. Outstanding independent evidence, such as an operator-only canary, still requires waiting even on a held PR.

Review decision fixtures (same current head, no actionable defects):

| Required CI | Hold release condition | Outstanding independent evidence | Verdict |
| --- | --- | --- | --- |
| Green except merge-hold-gate | This review’s fresh APPROVED verdict, then authorized clearance | None | APPROVED |
| Green except merge-hold-gate | This review’s fresh APPROVED verdict, then authorized clearance | Operator-only canary result | WAITING |
| Pending or running | Fresh APPROVED verdict may release Rework hold | None | APPROVED |
| Pending or running | Any | Specific named test result needed for judgment | WAITING |
