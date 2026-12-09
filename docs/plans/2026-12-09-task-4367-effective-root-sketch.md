# TASK-4367: one effective-root preflight per landing command (design sketch)

Status: sketch for advisor signoff. No code. Citations: main at 70a7bdca883.

## Problem

The closed PRs #5532, #5570 and #5581 checked the Git environment against the
checkout the command was started in. Each landing command then picked its own
checkout and ran Git there. The two did not always match (findings F1, F3, F5).
The check also ran an unbounded Git probe (F2). Some commands ran CLI effects
before the check (F4), and two commands were missed (F6).

## The design in one paragraph

A new module, `aida-cli-lib/src/landing_preflight.rs`, owns one table. Each row
names a landing command by its parsed shape and the function that decides its
effective roots. `cli_entry::run` calls the preflight right after the final
parse (after cli_entry.rs:561), before the cast wrapper (:598), the presence
flip (:626), role restore (:637) and early dispatch (:643). The preflight
resolves the roots, probes Git under one deadline, and records a verdict for
each root. On refusal it prints one plain message and exits at once. It never
returns through the error path, so no receipt (cli_entry.rs:229) and no usage
record (:302-330) is written. Each handler gets its root from the same row
function and calls `landing_preflight::require(&root)` before its first write
or fetch. `require` runs no Git. It passes when the process has no relevant
variable set, or when this root was verified. Otherwise it refuses.

## 1. Effective roots, today and with the preflight

All root resolvers below already run Git with the inherited selectors removed
(worktree_gc.rs:1115-1123, review_watch_forge.rs:53-72) or read files only. So
the roots are trustworthy. Only the Git calls made later inherit the selectors.

| Command | Root decided today | Roots the preflight checks | `require` goes |
|---|---|---|---|
| `release --check` | `release_repo_from(cwd)`, upgrade_release.rs:1508-1510 | that repo; with a selector set and no repo, refuse | before `git status`, :1522 |
| `release` (live) | `handle_dev_release`, upgrade_release.rs:1726, 1776 | `release_repo_from(cwd)` | before the store pull, :1797 |
| `release --after-pr N` | repo or cwd, upgrade_release.rs:1566-1575 | `merge_root` and the release repo | before `Entry::capture`, :1576 |
| `pr train` | `find_project_root` + `main_worktree_root_from`, pr_train.rs:5893-5894 | both | after :5894, before the policy read and admission (:5916) |
| `pr train --check` | same pair inside the check scope, pr_train_check.rs:332-334 | both | inside the `roots` closure, after :334 |
| `burndown run` | `find_main_worktree_root`, burndown_run.rs:476 | that root | after :476, before the launch gate and drain lock |
| `land run` | `main_root(find_project_root())`, land.rs:1948, land_run.rs:1334 | the main root | after land_run.rs:1334, before admission (:1340) |
| `dev release`, `dev patch` | `release_repo_from(cwd)`, dev_cmd.rs:90-91, upgrade_release.rs:1776 | that repo | before the store pull, :1797, so release.sh never starts |

`release_repo_from` (upgrade_release.rs:2249) reads files only.
`main_worktree_root_from` falls back to `start` when Git fails or is cut off
(worktree_gc.rs:1092-1112). The preflight must not take that fallback. It uses
a fallible variant and refuses instead.

Rows are matched on the parsed command, as #5532 did, including the nested
`dev release patch` form (F6). A test fails when a registered command that
reaches `landing_merge::land` or `scripts/release.sh` has no row.

## 2. An explicitly chosen checkout (F1)

The checkout a command will work in is the one that counts, never the starting
folder. `release` from outside any checkout with `AIDA_DEV_REPO=/repo` works in
`/repo`. A selector that names `/repo` passes there. On #5532 it was refused
because the starting folder had no project (integration cli_entry.rs:511,
524-529).

Probes run with the effective root as the working folder, as the command's own
Git calls do (`git -C`, `current_dir`). A relative `GIT_DIR=../project/.git`
from a linked checkout is resolved where the command works. This fixes the
#5578 finding 1 case.

What is refused: the environment selects a repository other than the effective
root. Rules:

- Selectors: `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`,
  `GIT_OBJECT_DIRECTORY`, `GIT_CEILING_DIRECTORIES`,
  `GIT_DISCOVERY_ACROSS_FILESYSTEM`. If any is set, run one `git rev-parse`
  for git-dir, common dir, objects path and top level, with and without them.
  Canonical paths must match. A git-dir that is a linked worktree of the same
  common dir is the same repository (as #5532 allowed).
- Overlays: `GIT_NAMESPACE` or `GIT_ALTERNATE_OBJECT_DIRECTORIES` set to a
  non-empty value is refused. Their effect cannot be compared cheaply.
- Injected config: `GIT_CONFIG_COUNT`/`KEY_n`/`VALUE_n` and
  `GIT_CONFIG_PARAMETERS` are set in every contained seat (`safe.directory`,
  proxy) and by scripts/aida-autobuild.sh:15-19 (`gc.auto`). They cannot be
  refused outright. Ask Git: `git config --list --show-scope -z` and take the
  `command` scope keys. Git parses its own quoting, so we do not. Refuse any key
  that can select a repository or remote: `core.worktree`, `core.bare`,
  `include.*`, `includeIf.*`, `remote.*`, `url.*`, `extensions.*`. See Q1.
- Git cannot answer, or answers with an error: refuse.
- None of these variables set: no probe, no root resolution, no change in
  behaviour. This is the common case on a host shell.

## 3. One deadline (F2)

`LANDING_PREFLIGHT_BUDGET` = 10 seconds, one deadline for the whole preflight.
It runs inside `forge_lookup::with_forge_lookup_deadline` (forge_lookup.rs:32).
Root resolution and every probe use `deadline_output` (forge_lookup.rs:96) or
`review_watch_forge::output` (:74-92). Both honour that scope. No preflight
probe runs outside it. `require` runs no Git at all.

For `pr train --check`, the deadline is the smaller of 10 s and `--timeout`.

At expiry the command refuses: "Git did not answer within 10 seconds while
checking which repository GIT_DIR selects. Nothing was fetched or written.
Unset GIT_DIR, or try again." A probe not yet started is never started
(forge_lookup.rs:114-119). A running one is killed with its process group.

## 4. Failure class (F3)

A preflight refusal is its own error type, `PreflightRefusal`. It is never a
`MergeError` (gate/landing_merge.rs:68-76). It happens before any wave,
train or merge starts. `burndown run` refuses before it reads the queue, so
`merge_wave_pr` (burndown_run.rs:1487-1531) and its forge-failure park
(:949-955) are never reached. No spec is parked, changed or filed against.

The process exits with a distinct code, so a parent that spawned the command
can tell an environment refusal from a forge failure. See Q2.

`landing_merge::land` and `recheck` get no new check (see section 6). That
removes the path where #5532's in-merge refusal became a park.

## 5. F4-F6

- F4: the preflight runs before the cast wrapper (cli_entry.rs:598), the
  presence flip (:626) and early dispatch (:643). It exits directly, so the
  receipt (:229) and usage (:330) writers never run.
- F5: roots come from the same row function the handler uses, and the handler
  `require`s every root it moves to. A root the preflight did not verify fails
  closed. Slice 3 adds the other landing commands listed in #5570.
- F6: `dev release`, `dev release patch` and `dev patch` have rows. `require`
  runs before the store pull, so release.sh (scripts/release.sh:365, 850) never
  starts with a foreign selector.

## 6. Files under `gate/`, env and config reads

Recommendation: no file under `aida-cli-lib/src/gate/` changes, so no
`orchestrator_leaves.rs` entry is needed. The environment of a process does not
change after start, AIDA never sets `GIT_*` selectors in its own process, and
every AIDA child that can land runs its own preflight. The merge boundary is
reached only from handlers that already called `require`.

If the advisor wants a second check inside the merge boundary (Q3), it is one
call in `land` and one in `recheck` (gate/landing_merge.rs), and the
`landing_merge.rs` list in gate/orchestrator_leaves.rs:18-45 needs one entry,
needing Joe's yes:

- `crate::landing_preflight::require`: confirm the root was verified; runs no Git.
It must map to a refusal that callers never park. It is not in the slices below.

New env reads: the trigger list in section 2, read once through
`aida_core::exec_context::Environment::capture`. I could not find a
story_2326 disposition ledger for env reads (the story_2326 tests cover launch
env writes). See Q4. New config reads: none.

## 7. Slices

Binary tests go in a new `aida-cli/tests/landing_repository_preflight.rs`. All
use real Git, an isolated `HOME`, two repositories ("project", "other"), a
linked checkout and `GIT_TRACE` to a file. "Nothing written" means: `.aida/` in
both repositories, the usage log under the isolated home, the presence file,
the cast directory and the receipt path are byte-identical before and after.

**S1 (about 280 lines): module, CLI hook, `land run`, `pr train`, `burndown run`.**

- `task_4367_land_run_foreign_selector_writes_nothing`: run `land run --once`
  under a pty (`script -qec`), presence stored away, telemetry on, `--asciinema`
  with a stub recorder, `AIDA_ORCHESTRATED_LEASE_RECEIPT` set, absolute
  `GIT_DIR=other/.git`. Asserts exit code from Q2, message names `GIT_DIR`, and
  nothing written. The trace has no `fetch`.
- `task_4367_land_run_main_relative_selector_reaches_admission`: from the
  linked checkout, `GIT_DIR=../project/.git`. Asserts it passes the preflight
  and stops at "no valid parent seat grant is active".
- `task_4367_land_run_linked_relative_enclosing_refused`: nested fixture,
  `GIT_DIR=../.git` names the project from linked and the enclosing repo from
  main. Asserts refusal and no admission dir, no run lock.
- `task_4367_pr_train_foreign_selector_refused_before_admission`: `pr train 1`
  with a foreign selector. Asserts refusal, no `.aida/admission-owner`, no
  `.aida/train`, no `fetch` in the trace.
- `task_4367_pr_train_check_stalled_git_refuses_within_budget`: a `git` shim
  first on `PATH` that sleeps 60 s; `pr train --check 1 --timeout 3` with
  `GIT_DIR` set. Asserts exit within 5 s and the timeout message.
- `task_4367_burndown_refusal_parks_nothing`: a ready wave spec in a store
  fixture, foreign selector. Asserts refusal, the spec's status unchanged and
  no finding filed.
- `task_4367_seat_config_injection_passes`: `GIT_CONFIG_COUNT=1`,
  `safe.directory=*`. Asserts no refusal (dry-run reaches its normal output).
- `task_4367_injected_remote_url_refused`: `GIT_CONFIG_KEY_0=remote.origin.url`.
  Asserts refusal naming the key.
- `task_4367_every_landing_command_has_a_row` (unit): walks the registry; a
  command that reaches `landing_merge::land` without a row fails.

**S2 (about 200 lines): `release` (check, live, `--after-pr`), `dev release`,
`dev patch`.**

- `task_4367_release_check_explicit_checkout_passes`: cwd outside any checkout,
  `AIDA_DEV_REPO=<repo>`, `GIT_DIR=<repo>/.git`. Asserts exit 0 and the report
  names that repo (the F1 case).
- `task_4367_release_check_foreign_selector_refused`: same with
  `GIT_DIR=other/.git`. Asserts refusal.
- `task_4367_release_after_pr_refused_before_forge`: `release --after-pr 1`,
  foreign selector, a stub `gh` that logs calls. Asserts refusal, no `gh`
  call, no `landing_read_failures` record.
- `task_4367_dev_patch_and_dev_release_patch_refused_before_script`: a stub
  `scripts/release.sh` that writes a marker. Asserts refusal for both forms,
  no marker, no store pull.

**S3 (about 250 lines): the rest of the #5570 list.** Rows for `pr ship`,
`ship-batch`, `emergency-land`, `review`, `land mode set/reconcile`,
`drain start/resume`, `queue work`, `dispatch tick/serve`, `advisor loops
train-worker`; `require` at the in-process train entries (admission_owner.rs:2332,
pr_train_store_refresh.rs:136, pr_train.rs:6372). One refusal test per command
family with the S1 "nothing written" assertion.

**Must-fail plan.** Each slice's PR shows these failing on the slice's code with
one change reverted, then passing:

- Move the cli_entry hook after the presence flip: `..._writes_nothing` fails
  (presence file changed).
- Check the starting folder instead of the row root:
  `..._main_relative_selector_reaches_admission` and
  `release_check_explicit_checkout_passes` fail.
- Drop the deadline scope: `..._stalled_git_refuses_within_budget` fails.
- Return the refusal as `MergeError::Refused` from `land`:
  `burndown_refusal_parks_nothing` fails.
- Remove the `dev patch` row: `..._refused_before_script` fails.

## 8. Rejected alternatives

- One check at startup against the starting folder (#5532): wrong root (F1,
  F5), and effects ran before it in the handler variant (F4).
- A check inside `landing_merge::land` only: too late. Fetches, admission and
  forge reads come first, and its refusal parks wave specs (F3).
- Remove the selectors from every Git command on landing paths: hundreds of
  call sites. BUG-2841's Q2 already chose refusal over cleaning.
- Refuse any `GIT_CONFIG_*`: breaks every contained seat and autobuild.
- Re-probe in `require`: puts Git calls outside the one deadline.

## Open questions for the advisor

- Q1. Is the injected-config deny list in section 2 right? Should
  `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM` replacing files that set `url.*` or
  `remote.*` also be checked? Recommended: deny list as written; leave global
  and system files out of scope (they are the caller's own files).
- Q2. Exit code for a preflight refusal: a new named code (for example 78,
  "configuration") or plain 1? Recommended: a named code, so parents classify
  it without reading text.
- Q3. A second `require` inside `land`/`recheck`? Recommended: not in this task.
- Q4. Where are env-read dispositions recorded? I found no story_2326 read ledger.
- Q5. Should the preflight time count against `pr train --check --timeout`?
  Recommended: yes, the check's own budget starts after the preflight with the
  remainder.
- Q6. Is S3 inside TASK-4367? Recommended: yes; the ruling names the #5570 audit.
- Q7. The F4 test's pty needs `script(1)` on CI. Without it, is a source-order
  guard (the hook before :598 and :626) enough?
