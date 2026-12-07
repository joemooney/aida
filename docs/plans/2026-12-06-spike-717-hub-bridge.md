# Hub bridge as a monitored part of AIDA

Owner: SPIKE-717. Status: for advisor signoff; Joe agreed on 2026-12-06 that GitLab-only store changes wait for approval. Design only; the hourly bridge is unchanged.

## What happens today

Sources: `~/.aida/store-reconcile.log` (839 runs, no timestamps), `.aida/schedule.log`, and this clone's store history and reflogs for the 15 days since 2026-11-22.

- **How often.** The bridge made 136 union merges. 63 healed a split between the hubs. The other 73 only joined this clone's own commits with a hub.
- **Why.** The bridge causes the splits. `reconcile_pass` pushes in `git remote` order, so GitLab gets the union first. If another writer has just moved GitHub, GitHub rejects the union, and GitLab holds a commit that GitHub lacks. All 63 splits began with a commit pushed from this clone, 58 of them between minute 7 and 16, when the bridge runs. The 160 GitLab tips seen from other clones were all on GitHub already.
- **How long.** 37 of the 63 lasted over 20 minutes: median 59 minutes, maximum 10 hours. Mirror pushes to GitLab fail during that time. The longest gap between unions was 65 hours (2 to 4 December), probably the 46 refusals in a row over an email address (TASK-3894).
- **Failures.** 231 of 839 runs failed: 82 left a hub behind, 74 found uncommitted store changes, 47 stopped on an email address, 10 timed out on the store lock, 18 other.
- **Who notices.** Cron only writes a log. `hub-drift-guard` routes to the advisor, but it tripped 47 times on 2026-12-06, so a real stop is lost in the noise. That day a person joined the histories by hand.

**STORY-2137 and the cron line.** Its fifth criterion, "the stopgap cron line is removed by the install path", is met in code (`retire_stopgap_on_enable`, `retire_stopgap_reconcile_cron`, both tested) but was never carried out here. That code acts only on a clone marked as the bridge. `aida remote bridge` says `Bridge no`, and `~/.aida/store-local.toml` does not exist. Landing the code changed nothing on the machine, and no criterion asked for the switch.

**Switching it on as it is would be a mistake.** It keeps the push order that causes the splits. The scheduler also kills jobs after 120 seconds, and in 59 of 132 hourly runs the merge came 2 minutes or more after minute 7. A kill inside the merge skips the rollback.

## Proposal

GitHub leads and GitLab follows. The automatic job only copies GitHub's store to GitLab by fast-forward. It never merges and never takes the store lock. Anything that exists only on GitLab stops the job and goes to the advisor. STORY-2137's setting, job name and advisor route stay.

| Step | What happens | Who is trusted, and why |
|---|---|---|
| Trigger | Each schedule tick (15 minutes; about 20 observed) reads both tips with `git ls-remote`. Home changes still reach GitLab at once through the existing mirror push. | Each hub, only for its own current tip. |
| Equal | Record the time. | Nobody. |
| GitLab behind | Push GitHub's exact commit to GitLab, fast-forward only. The email check runs first. | GitHub: only home credentials should be able to write its store. Verify this before the switch. |
| GitLab ahead or split | Push nothing. Record both tips and route to the advisor once. Joe decides whether to run `aida remote reconcile --execute`. | Not GitLab: anyone who can push there could change specs at home. Author names and writer IDs prove nothing and are not used. |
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
| 1 | `remote reconcile` pushes to `origin` first, and to mirrors only what `origin` accepted. Helps the cron line at once. | Another writer wins on `origin`: GitLab is unchanged. `origin` down: no mirror push. Normal run: both equal. |
| 2 | Read-only probe with typed results (equal, behind, ahead, split, missing, unreachable) and the state file: `aida remote bridge --check`. | One per result. Hubs, store and store lock untouched. |
| 3 | `aida remote bridge` and `aida status` show state and age. | Fresh, old, missing and damaged state file; JSON. |
| 4 | The bridge job runs the probe and the fast-forward instead of `remote reconcile --execute`; shared lock file. | Behind: copied. Ahead or split: nothing pushed. New email address: refused. Two runs at once: one works. Store lock held by a test: the job still finishes. |
| 5 | Guard reports a silent bridge; each stop is routed once. | 44 and 46 minutes; same stop twice; a new stop after recovery. |
| 6 | Save and restore the cron line. | Enable then restore gives the same crontab text. |

## Switching over

1. Land slice 1, keep cron and watch for 3 days. Expect no split that starts with the bridge's own push (now about 4 a day).
2. Land slices 2 to 6. Compare `--check` with the cron log for a day.
3. Joe runs `aida remote bridge --enable`. Go back with `--restore-cron` if the bridge is silent for an hour or stops on a split it caused.

## Decisions needed

- Advisor: sign off the design, and slice 1 ahead of the rest.
- Joe: the switch in step 3, because it changes the crontab. Decided on 2026-12-06: store changes that exist only on GitLab stop and wait for his OK.
