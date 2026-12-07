# Hub bridge as a monitored part of AIDA

Owner: SPIKE-717. Status: slices 1 and 5 are approved, 2 and 3 in principle; 4, 6 and 7 wait for signoff. Joe agreed on 2026-12-06 that GitLab-only store changes wait for his OK. Design only; the hourly bridge is unchanged.

## What happens today

Sources: `~/.aida/store-reconcile.log` (839 runs, no timestamps), `.aida/schedule.log`, and this clone's store history and reflogs for the 15 days since 2026-11-22.

- **How often.** The bridge made 136 union merges. 63 healed a split between the hubs. The other 73 only joined this clone's own commits with a hub.
- **Why.** The bridge causes the splits. `reconcile_pass` pushes in `git remote` order, so GitLab gets the union first. If another writer has just moved GitHub, GitHub rejects the union, and GitLab holds a commit that GitHub lacks. All 63 splits began with a commit pushed from this clone (see answer a). The 160 GitLab tips seen from other clones were all on GitHub already.
- **How long.** 37 of the 63 lasted over 20 minutes: median 59 minutes, maximum 10 hours. Mirror pushes to GitLab fail during that time. The longest gap between unions was 65 hours (2 to 4 December), probably the 46 refusals in a row over an email address (TASK-3894).
- **Failures.** 231 of 839 runs failed: 82 left a hub behind, 74 found uncommitted store changes, 47 stopped on an email address, 10 timed out on the store lock, 18 other.
- **Who notices.** Cron only writes a log. `hub-drift-guard` routes to the advisor, but it tripped 47 times on 2026-12-06, so a real stop is lost in the noise. That day a person joined the histories by hand.

**STORY-2137 and the cron line.** Its fifth criterion, "the stopgap cron line is removed by the install path", is met in code (`retire_stopgap_on_enable`, `retire_stopgap_reconcile_cron`, both tested) but was never carried out here. That code acts only on a clone marked as the bridge. `aida remote bridge` says `Bridge no`, and `~/.aida/store-local.toml` does not exist. Landing the code changed nothing on the machine, and no criterion asked for the switch.

**Switching it on as it is would be a mistake.** It keeps the push order that causes the splits. The scheduler also kills jobs after 120 seconds, and in 59 of 132 hourly runs the merge came 2 minutes or more after minute 7. A kill inside the merge skips the rollback (see answer d).

## Proposal

GitHub leads and GitLab follows. The automatic job only copies GitHub's store to GitLab by fast-forward. It never merges and never takes the store lock. Anything that exists only on GitLab stops the job and goes to the advisor. STORY-2137's setting, job name and advisor route stay.

| Step | What happens | Who is trusted, and why |
|---|---|---|
| Trigger | Each schedule tick (15 minutes; about 20 observed) reads both tips with `git ls-remote`, GitLab first. Home changes still reach GitLab at once through the existing mirror push. | Each hub, only for its own current tip. |
| Equal | Record the time. | Nobody. |
| GitLab behind | Push GitHub's exact commit to GitLab, fast-forward only. The email check runs first. | GitHub: only home credentials should be able to write its store. Verify this before the switch. |
| GitLab ahead or split | Push nothing. If the next check sees it too, record both tips and route to the advisor once. Joe decides whether to run `aida remote reconcile --execute`. | Not GitLab: anyone who can push there could change specs at home. Author names and writer IDs prove nothing and are not used. |
| Store branch missing on GitLab | Push nothing and route to the advisor. The job never creates the branch; a person does. | Not GitLab: a deleted branch must not look like a new mirror. |
| Store branch missing on GitHub | Push nothing anywhere and route to the advisor. GitLab's copy never becomes the new store by itself. | Nobody, until a person has found out why it is gone. |
| Hub down | Push nothing, retry on the next tick, route after one hour. | Nobody. Unreachable must never be read as "branch missing", as `remote_branch_head` does today. |

- **One at a time.** The job and `remote reconcile --execute` share one lock file in the clone, so cron, tick and manual runs exclude each other. Only a clone with `bridge = true` runs the job. If two machines enable it, they repeat the same fast-forward, which is harmless.
- **State and age.** `.aida/bridge-state.json` (local, not in the store) holds the state, since when, the last check, the last time the hubs agreed, both tips and the reason. `aida remote bridge [--json]` and `aida status` show it, for example `Bridge: in sync, checked 6 min ago`. `hub-drift-guard` reports a bridge that has been silent for 45 minutes and stops repeating a stop that was already routed.
- **Way back.** `--enable` saves the cron line before removing it. `aida remote bridge --disable --restore-cron` puts that exact line back.

This does not use the intent channel. It ends automatic merging of GitLab-only store changes, which STORY-2137 was written for. The data shows no such change in 15 days. If the work machine should write to the store through GitLab later, that is a separate decision for Joe.

## Load

| | Today | Proposed |
|---|---|---|
| Store lock taken by the bridge | up to 24 runs a day, even with nothing to do | 0 |
| GitHub REST calls | 0 | 0 |
| Git reads from GitHub | 24 tip reads and 24 fetches a day, plus retries | at most 96 tip reads a day; a fetch only when tips differ |
| Store commits | about 9 merges a day | no merges; the job's ledger entry joins the tick's commit |

The bridge uses Git transport only, so it does not spend the REST budget of 5,000 calls an hour. The job replaces the store part of the hourly `hub-mirror-sync`, which makes the same kind of reads.

## Slices, in order

At most 200 changed lines each, tests included. Tests use two local bare repositories as hubs.

| # | Change | Tests |
|---|---|---|
| 1 | `remote reconcile` pushes to `origin` first, and to mirrors only what `origin` accepted or already has. Helps the cron line at once. A clone without `origin`, or one that may not push to it, behaves as before. Union merge, rollback, store lock, email check, number of attempts and exit codes stay as they are. | Another writer wins on `origin`: GitLab is unchanged. `origin` down: no mirror push. Normal run: both equal. No `origin`, and `origin` not a push hub: same as before. |
| 2 | Read-only probe with typed results (equal, behind, ahead, split, missing on GitLab, missing on GitHub, unreachable) and the state file: `aida remote bridge --check`. | One per result. Hubs, store and store lock untouched. |
| 3 | `aida remote bridge` and `aida status` show state and age. | Fresh, old, missing and damaged state file; JSON. |
| 4 | The bridge job runs the probe and the fast-forward instead of `remote reconcile --execute`; shared lock file. | Behind: copied. Ahead or split: nothing pushed. Branch missing on GitLab, and on GitHub: nothing pushed, no branch created. New email address: refused. Two runs at once: one works. Store lock held by a test: the job still finishes. |
| 5 | A node-label write goes to a mirror only after `origin` accepted it (see answer a). May follow directly after slice 1; at most 120 lines, strict review. The first part is on main (#5325). | `origin` down: the mirror is unchanged and the command names the retry. |
| 6 | Guard reports a silent bridge; each stop is routed once. | 44 and 46 minutes; same stop twice; a new stop after recovery. A split seen once is not routed; seen twice it is. |
| 7 | Save and restore the cron line. | Enable then restore gives the same crontab text. |

## Switching over

1. Land slice 1, keep cron and watch for 3 days. Expect no split that starts with the bridge's own push (now about 4 a day).
2. Land slices 2 and 3 after those 3 days, then 4, 6 and 7 once they are signed off. Slice 5 does not wait for this. Compare `--check` with the cron log for a day.
3. Joe runs `aida remote bridge --enable`. Go back with `--restore-cron` if the bridge is silent for an hour or stops on a split it caused.

## Decisions needed

- Advisor: sign off slices 4, 6 and 7, using the answers below.
- Joe: the switch in step 3, because it changes the crontab. Decided on 2026-12-06: store changes that exist only on GitLab stop and wait for his OK.

## Answers to the advisor's questions

**a. Can the direct mirror push send GitLab a commit that GitHub has not accepted?**
- The normal store push cannot. `aida push` and `aida db sync --push` call `fan_out_store_mirror_push` only after `origin` accepted the push, with that exact commit. `mirror-sync` copies `origin`'s tip.
- One path can: `publish_alias_write` (node labels) also pushes to the mirrors when `origin` is down or refuses for a reason other than a lost race. Slice 5 closes it; its first part landed in #5325.
- A clone set up with `push_hubs` without `origin`, or one that claims its IDs from GitLab, writes to GitLab by design. The new job stops on such a change, as Joe decided.
- The 5 splits outside minutes 7 to 16 are all union merges, so `remote reconcile` made them too, started at other times (04:21, 03:19 and 21:48). Of all 63, 54 began with a union merge. The other 9 are ordinary commits of this clone that reached GitLab in minutes 7 to 12 and GitHub later. That fits a reconcile run that had nothing to merge, but the log has no times to prove it.

**b. Two checks.** Added above. GitLab is also read first: a change that reaches both hubs between the two reads then looks like "GitLab behind", not like a split.

**c. Who can write the GitHub store today?**
- The owner's account, through any token or SSH key that acts for it. It is the only collaborator. Which machines hold such a credential was not checked; Joe should confirm that the work machine has none.
- The release workflow's temporary token (`contents: write`, runs on `v*` tags). Other workflows get read access by default.
- There are no deploy keys. Apps the owner may have authorized were not checked.
- `aida-store` has no branch protection, so each of these could also force-push it.

**d. What does a job killed after 120 seconds leave behind?** The whole process group gets SIGKILL, so nothing cleans up. The kernel frees the store lock.

| Killed during | Today's `remote reconcile` | New job |
|---|---|---|
| Reading or fetching | Nothing changed. | The same. |
| Merge with a conflict | Conflict markers stay in the store. `aida add` and `aida list` fail until a person repairs it (tested). | Cannot happen: it never merges. |
| Merge without a conflict, before its commit | The next `aida add` finishes the merge inside its own commit, without the check for lost specs (tested). | Cannot happen. |
| After the merge commit, before the checks | The unchecked union is the local tip, and the next store push can publish it (from the code). | Cannot happen. |
| Pushing | One hub may have the union and the other not. | GitLab has moved or it has not. The next check sees which. |

The new job writes its state file to a temporary name and renames it, so a kill cannot leave half a file. The tests used a throwaway repository and set up the unfinished merge by hand.
