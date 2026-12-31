# Git sync & review workflow

Use this guide to recover from divergent branches, review a change and land
approved work.

## When `aida pull` refuses (divergent branches)

`aida pull` is two operations in one: a `git pull` of your code branch and a
`git pull --rebase` of the orphan `aida-store` branch. The two legs are
deliberately asymmetric:

- **Code leg**: `git pull --ff-only` — refuses if the branch has diverged from
  origin. Won't surprise your working tree with an auto-rebase.
- **Store leg**: `git pull --rebase` — store conflicts are rare and the worktree
  is AIDA-managed.

When the code leg refuses (or raw `git pull` complains about divergent
branches), the recovery recipe:

```bash
git fetch origin "$(git rev-parse --abbrev-ref HEAD)"
git log --oneline @{u}..HEAD     # what you have that origin doesn't
git log --oneline HEAD..@{u}     # what origin has that you don't
git log --name-only @{u}..HEAD --pretty= | sort -u   # files you touched
git log --name-only HEAD..@{u} --pretty= | sort -u   # files they touched
# No overlap → inspect the commits before git pull --rebase
# Overlap   → inspect; rebase + resolve, or git rebase --abort
```

Fetch before committing on a long-lived branch and check both sides of the
upstream range. For a follow-up branch, verify that the fetched base contains
the previous squash commit before building on it.

Keep the operator's checkout on its current branch. Use a separate worktree
for each change and check its branch and upstream before publishing. If you
find unrelated edits, flag them and isolate your work.

A clean worktree can still contain unmerged commits. Inspect the branch
history and open PRs before retiring a worktree or claiming the same work.

For a regression check, use a disposable worktree. Stashing clean paths
creates no entry, so a subsequent pop can restore unrelated work.

To make raw `git pull` rebase by default across all repositories:

```bash
git config --global pull.rebase true
git config --global rebase.autoStash true
git config --global advice.diverging false
```

Trade-off: silent auto-rebase for fewer manual decisions. `autoStash` preserves
uncommitted changes across the rebase. If you'd rather see the prompt each time,
leave these unset and the recipe above is your fallback.

<!-- trace:BUG-2618 | ai:codex -->
Move PR heads only through AIDA commands; never use raw Git pushes or forge
CLI branch updates. AIDA refuses head changes after a recorded current-head
approval or a live train reservation. Inspect `aida pr state` before updating;
ask the operator to revoke approval or retire the train when a head must move.
Check the PR is still open and compare its recorded head with the pushed
commit. A branch can advance after the PR closes.

## Landing approved PRs: one at a time, or as a train

On GitHub in `ci-gated` mode, `aida pr ship` refuses a PR whose head is behind main and directs you to `aida pr train N` to test it against current main.
In `review-gated` mode the train stands down, and a behind-base PR can ship if the base's new commits touched none of its files and it changes no protected paths.
See [Landing modes in the two-seat protocol](two-seat-protocol.md#landing-modes).

```bash
aida pr train 12 13 --dry-run   # gate verdicts and planned train
aida pr train 12 13             # build, test, land or bisect
```

The train stacks one squash commit per PR on current main and checks each
patch ID against the approved diff. It runs CI on a `train/*` PR and
rebase-merges the tested head only if main has stayed put. A test failure
triggers bisection. A cancellation or confirmed setup failure before tests
run allows one retry. See [Merge train](two-seat-protocol.md#merge-train).

Check the PR title as well as the commit subject. A squash can carry a
completion trailer from the title, so reserve `(ID)` for finished work and
use `(Refs ID)` for a partial slice.

Editing the squash message changes the commit text only. A correction to a
source comment, test name or user-facing string needs a change on the branch.

<!-- trace:STORY-1690 | ai:claude -->

## Review workflow

`aida review prompt --pr N` (or `--specs FR-1,STORY-2,…`) generates a markdown
review prompt that lifts each linked requirement's `## Acceptance` section
for a fresh review session. Use `--write PATH` to save the prompt.

- **Install `gh` or `glab` for `--pr` mode.** AIDA shells out to
  [`gh pr view`](https://cli.github.com) / [`glab mr view`](https://gitlab.com/gitlab-org/cli)
  to resolve the PR's base + head refs. Without them, AIDA falls back to
  `base=main` and a local review branch named `pr-N` / `mr-N` — that path works
  when the PR was started via `aida session start --owns PR-N` (STORY-61),
  surprising otherwise.
- **Acceptance sections are the contract.** Write a `## Acceptance`, `## Verify`,
  `## Tests`, `## Test cases`, or `## Verification` section in every STORY / BUG
  description so the review prompt has something concrete to lift.
  `aida doctor convention-check` lints for the gap.

A standalone headless launch with `aida queue work <SPEC> --role implementer --no-human`
takes no prompt from the caller. Read the final `implementer:` line and the
exit code to determine whether the change is ready for review.

An authorized reviewer can use `aida review record` without a terminal.
For a PR, identify the reviewed head with `--pr N` and `--sha SHA`. Use
a separate `--finding` for each requested change.

Run evidence queries separately when attributing a result to a source.
Keep the command and its output together in the review.

When a brief specifies an exact message, check the proposed assertion against
that wording. A refusal can mention an action without offering it as a remedy.

If several reviews misread the same parameter, check its value at the call
site. Clarify the name and test the invariant that distinguishes the two
readings.

### The diff instrument, when the branch is behind main — trace:BUG-1518

Review the changes since the merge base with `git diff origin/main...<branch>`,
`gh pr diff <N>` / `glab mr diff <N>`, or a name-only listing of the commits'
own files (`git log --name-only origin/main...<branch>`) — never a two-dot or
bare tree diff against `main`'s current tip (`git diff origin/main <branch>`
and `git diff origin/main..<branch>` are the same operation). Comparing
the two tips can show files added on main since the fork as deletions.
Label how far behind the branch is
(`git rev-list --count <branch>..origin/main`) wherever a diff is presented,
and never let a test or check decide something from a tree comparison with a
moving base — read the commits' own contents instead.

Read another branch with `git show <ref>:<path>` or `git grep <pattern> <ref>`.
A path checkout writes to both the index and the worktree.

Before dropping a commit during a rebase, check the actual merged diff for
the change. A squash creates a new commit, so ancestry alone cannot establish
whether the work landed.

Compare the edits between review rounds before calling a finding repeated.
A rebase can change both the head and the patch ID through surrounding
context alone.

To assess an abandoned branch, try a merge in a disposable worktree and
test the combined tree. Overlapping filenames alone tell you little about
conflicts.

Check that the test runner actually selects a new regression test. For a
new CI step, inspect the step's own result on the exact head under review.
A rerun of an older build still tests its original commit.

When a fix handles a degraded state, exercise the actual command in that
state with a deadline. Check that a retry can finish even if the underlying
resource stays unavailable.

For a suspected timing failure, identify the assertion that failed before
adjusting a timeout. A short wait can return stale data quickly enough to
pass the elapsed-time check.

For a write that can preserve an existing record, check which side effects
belong only to a new placement. Test preservation with a fixture where
running those effects would change the saved state.

When reviewing a path check, test a linked parent directory as well as a
linked file. Verify that the target's contents survive the operation.

When a criterion offers alternative proofs, estimate the cost of each
before asking for a change to the criterion. A short repeatability check
may settle a suspected intermittent failure.

### Cargo time budgets when reviewing

If the project uses a build queue, allow time for the slot wait as well as
the test run. Check whether a timed-out run is still active before retrying
and distinguish an interrupted run from a failing assertion.
