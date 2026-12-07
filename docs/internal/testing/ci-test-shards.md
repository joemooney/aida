# CI test lanes

<!-- trace:TASK-1949 | ai:codex -->
<!-- trace:TASK-1979 | ai:claude -->
<!-- trace:TASK-1988 | ai:claude -->

<!-- trace:STORY-2735 | ai:codex -->

Ordinary PR events default to **FAST**: the source guards from
`make check-ci-fast` plus `cargo check --profile dev --workspace --tests`, in
parallel. The FAST source gates also execute the dependency-light
`aida-ci-guards` tests; no application test shard or binary contract runs. The warm-cache wall-time
target is six minutes; cold compilation can take longer. The compile job keeps
40 minutes of headroom. Feature-disabled and TUI Cargo checks remain FULL gates.

A PR with the `ci:full` label, or repository Actions variable
`AIDA_PR_CI_TIER=full`, runs **FULL** instead. Unset, `fast`, or unrecognized
variable values select FAST for ordinary PRs. Adding `ci:full` starts FULL in a
separate per-PR concurrency group, so an active FAST run can finish. Removing
a label triggers no CI workflow. Adding another label (such as a merge hold)
starts a run with its own concurrency group and skipped jobs named
`label event (...)`. Main pushes, train PRs, merge groups, scheduled runs and
manual dispatches always select FULL. The `tier` job selects once and emits
a `ci-tier: fast` or `ci-tier: full` check name.

<!-- trace:TASK-HOME-2139 | ai:codex -->
Hosted FULL pull request runs record the merge SHA in the `ci-tested: <SHA>`
step of `ci-tier: full`. The step is skipped for dell1 routing, which tests
the PR head.
FAST runs and main pushes can also display the step with a skipped conclusion.

<!-- trace:STORY-2809 | ai:claude -->
<!-- trace:TASK-3282 | ai:codex -->
A push to an ordinary PR selects FAST under the default configuration, even
when the PR inherited `ci:full`. Manual and review-watch approvals record the
reviewed SHA. The scheduled `approved-head-full-ci` job waits for FAST to
finish on that exact head before adding or reapplying the label. Train admission
requires a green FULL run on the member's exact head. See
[Landing approved work](../../advanced/landing.md).

<!-- trace:TASK-3266 | ai:codex -->
After `gh pr update-branch`, wait for FAST on the updated head to finish before
manually removing and re-adding an inherited `ci:full` label. Re-adding it
starts FULL on the updated head.

Both tiers report `Build (ubuntu-latest)`. The aggregate requires successful
selection and every selected job; failed, cancelled or unexpectedly skipped
selected jobs fail Build. Only the unselected tier may be skipped. Merge-hold
checks retain their existing policy.

After `gh pr update-branch`, wait for its FAST run to finish before removing
and re-adding `ci:full`.

Direct `aida pr ship` refuses FAST CI: use `aida pr train`, or add `ci:full`
and wait for a successful FULL Build. The guard matches the FULL marker to
Build's workflow run, so an earlier FULL result cannot authorize a newer FAST
Build, and an old FAST marker does not prevent a later FULL run. It rechecks
under the merge lease. Untiered repositories and other forges retain their
existing policy; train execution does not invoke this single-PR guard. Train
admission has its own commit-keyed full-tier check, described above.

The GitLab GDMA adapter always runs its full seven-lane inventory for retained
`ci/<attempt>` relay jobs. It accepts only the exact reviewed GitHub tier gate
and does not evaluate PR tier selection. The separate handwritten GitLab MR
pipeline has no FAST tier yet; its verify/test/bwrap gates remain unchanged.

The FULL `build` matrix runs seven Ubuntu lanes on the `ci-dev-profile` Rust
dependency cache. Gates and contracts share the base cache, which gates saves.
Each test-lane group (`lib`, `cli`, `rest`) saves and restores its own cache
under a suffixed shared key (`ci-dev-profile-lib`, and so on), because the test lanes compile test binaries and dev-dependencies that
gates never builds.
`build-result` retains the required `Build (ubuntu-latest)` check and runs even
when a lane fails or is cancelled. In FULL mode it succeeds only when the whole matrix does.
The separate merge-hold workflow is unchanged.

Optional dell1 routing for the four heavy shards is disabled by default. See
[operator setup, trust gates and capacity acceptance](dell1-runner.md).
<!-- trace:STORY-2672 | ai:codex -->

- `lib-0` and `lib-1`: `aida-cli-lib` library unit tests, which form one test
  binary. Each lane lists the binary's tests and runs half of the top-level
  modules as libtest name filters. Filters match substrings, so modules whose
  `<module>::` filter also matches another module's tests share a half.
  Groups are balanced by measured time, largest first: `[lib_module_seconds]`
  in `scripts/test-time-budget.toml` records each module's summed test
  seconds, derived from timestamped lane logs with
  `scripts/ci-test-shards.py --lib-weights`. A module without an entry weighs
  its test count times the mean per test. A lane fails if the halves overlap
  or leave a listed test out.
- `cli-0` and `cli-1`: Cargo metadata supplies every CLI integration target.
  Targets sort by decreasing measured main-run duration, then name, and alternate
  between halves. `scripts/test-time-budget.toml` records those measurements in
  `shard_seconds`, separately from enforcement budgets. New targets join with
  weight zero; no target allowlist needs updating.
- `rest`: remaining workspace packages, CLI binary units, CLI-library doctests,
  and any CLI-library integration targets. The remaining workspace selection
  explicitly retains the core feature union formerly enabled by the CLI members.
- `gates`: static/shell guards, feature-disabled and TUI checks, protobuf
  regeneration, the live bwrap witness, clippy, and provenance/doc-intent gates.
- `contracts`: checks that use the built CLI, including MCP/history contracts,
  the CLI manual, monitor/templates/glossary, and distributed-store fixtures.
  Both gate lanes build the workspace. The baseline's non-suite steps total
  1,001 seconds, so splitting tests while leaving a serial gate lane would
  exceed the 12-minute target.

Before running anything, every test lane checks the shard union: the planned
commands must select every target `cargo test --workspace` runs (each
test-enabled lib, bin, integration, example, or bench target, and each
doctest), and each exactly once (the two lib halves count as one). A target
that no lane selects, or that two lanes select, fails the lane and is named.

Gates and contracts set `AIDA_CI_PREBUILT_CLI=1`: their shell contract tests
use the workspace binary those lanes already built instead of running
`cargo build -p aida-cli`, whose different feature set recompiled the CLI.

The test lanes run their selections under cargo-nextest
(`scripts/ci-test-shards.py --runner nextest`, the `ci` profile in
`.config/nextest.toml`): every test in its own process, no fail-fast, no
retries, a `serial` test-group for tests that guard a resource outside the
process, and a 180-second hang guard. The AIDA-sized relay/native-gate contract has a
540-second nextest guard around its separately bounded 480-second fixture
subprocess, and reserves all nextest test slots to avoid CPU contention
(TASK-3232). The test-speed tooling gate pins that single exception's filter,
slot reservation and timeout, checks its 480-second timing budget against the
540-second kill, and keeps every other timing budget under the ordinary kill.
Doctests stay on `cargo test`, which
nextest cannot run. Before the swap, a non-gating shadow lane ran nextest
beside cargo test; on main runs 39455014512, 39475194172 and 39476669725 each
lane ran the same tests, by name, under both runners.

In FULL mode, docs-only changes skip the test execution and expensive gates; the existing
unconditional documentation guards still execute in their respective gate lanes. Every test
lane uploads its log, its nextest JUnit reports and its timing JSON, enforces
the per-test budget in `scripts/test-time-budget.toml` (read from the JUnit
reports; doctests per crate, from the log), and checks untracked root entries
even after a test failure. Ignored build and runtime files remain allowed.

Both store-attach guards compare Git's discovered top-level directory with
`$PWD/.aida-store` before resetting the store. A plain directory inside the
checkout fails rather than inheriting the enclosing checkout's Git discovery.

`make check-ci-fast` reads workflow step bodies and runs source gates without
Cargo compilation. Cargo checks stay in the FULL inventory and the separate
FAST compile job. Host
lane gates keep the ten-minute sandbox deadline; timeout, runner refusal and
signal termination report `skipped(<reason>)` without spending a source repair.
A native publication that cannot recover a clean committed seat returns an error.
<!-- trace:STORY-2640 | ai:codex -->

`make check-ci-compile`
uses the shard planner's `--compile --profile agent` mode to compile the whole
workspace without running tests. An explicit full local check selects all lanes
on the agent profile, under the same runner (`make test`, or one lane with
`make test-lane LANE=cli-0`); without cargo-nextest installed it falls back
to `cargo test` with a note. It is not a pre-push requirement.

For coverage comparisons, run `scripts/ci-test-shards.py --totals` on each test
lane's raw log (the job summary prints the same line) and add
`passed + ignored` across the lanes. It reads both runners' output, so a
nextest lane compares with an older cargo-test lane by count. For an older
unsharded main run, use `gh run view RUN --log`.
Do not concatenate interleaved multi-job logs before parsing them.

Baseline: main `6657ffff6d`, run `39476669725`, **11,799 passed + ignored**
tests (lib-0 3,887, lib-1 5,404, cli-0 188, cli-1 143, rest 2,177). PR timing and coverage evidence belongs in the PR body; the
12-minute target requires an actual completed PR run.

<!-- trace:TASK-3791 | ai:codex -->

<!-- trace:STORY-2833 | ai:codex -->
`make check-ratchets` runs the checked application selection in
`scripts/ratchet-set.json` plus the shared lightweight harness, store-writer
inventory and dynamic manual checks. The manifest freezes test names in selected
modules; additions require an explicit selection update. Rust ratchet/inventory,
source-scan and golden module conventions are also checked by the discovery audit.
The application selection includes the gate-path suite, command registry/help
golden, JSON command audit, host-status source guard, launch/role inventories,
linkage parser hash and portable-skill registration. TASK-1717's store lock
suite remains FULL: it exercises real subprocesses and interprocess lock barriers,
rather than a source inventory.

`.gitattributes` routes `scripts/ratchet-set.json` through the
`aida-json-union` merge driver (`scripts/json-union-merge.py`), so parallel PRs
that add disjoint tests merge cleanly. Host merges for a lane (rework
preparation and the publication merge of a moved PR head) register the driver
from the primary checkout, never from the seat. Residual: if that script is
absent or unreadable inside the sandbox (for example, outside a strict
`read_allowlist`), the wrapper falls back to `git merge-file`. A conflicting
addition then leaves standard conflict markers, and a clean text merge passes
as it would under git's default driver. Neither side's addition is silently
dropped.
<!-- trace:TASK-3932 | ai:claude -->

Sandboxed headless seats must not run `make check-ci-fast` directly:
containment evidence fixtures require sockets, ratchets invoke Cargo, and the
aggregate exceeds a single 60-second seat tool call. Native host-published seats
leave edits uncommitted and defer the gate to the host launcher after exit,
reporting `check_ci_fast=deferred(host)` with these reasons, never a local pass.

Contained self-publishing lanes must run
`aida lane job run -- make check-ci-fast` before publication. Poll exit 75 with
`aida lane job wait <id>` in bounded calls and require exit 0 on the final tree;
rerun the gate after edits. Stop publication if the runner is unavailable,
refused, timed out or failed. Targeted Cargo tests still run through
`aida lane job run` / `wait`; unavailable or refused test runners are reported as
`untested=true`. A fast-gate job does not count as an executed targeted Cargo
test. This does not skip or reclassify any host or CI gate.
<!-- trace:TASK-3123 | ai:codex -->

`make check-ci-fast` runs source gates and this ratchet set, so the host lane's
existing exact Make invocation also blocks publication on a ratchet failure.
Hosted FAST runs `make check-ci-source` in fast-gates and runs the ratchet set
after workspace checking in fast-compile, with native build dependencies available.
The implementer preflight includes the same named CI step. A red ratchet set
blocks review; FULL remains required for train admission.

The runner prints elapsed time for every command, including compilation. The
12-minute warm FAST target must be measured on hosted runs; local test execution
times and queue waits do not establish that target. Do not trim selection to
meet the target: report measurements and propose a split if it is exceeded.
For the week following rollout, record daily approvals subsequently held for a
FULL failure on their own change (baseline: six on 2026-11-14).

FAST also runs `Rust structural ratchets` through the same Build step and
`ci-gate-tiers.toml` classification as `make check-ci-fast`. Its two-minute
step budget includes compilation of a small crate with regex, syn, TOML and
YAML/JSON dependencies, without compiling the application or its native libraries.
`aida-ci-guards/lib.rs` is the checked selection: it imports the original FULL
shard test modules by path, including launch/env-key, raw Git/forge, vendor
literal, entry-point, display-ID, config-trust, liveness, grant-env and CI-gate inventories. The
launch key tables live in a shared data-only module re-exported by launch_policy.
The existing store-writer inventory and its mutation fixtures remain FAST.

The selection audit explicitly pins
`task_1750_liveness_primitive_guard_tests::proc_identity_legacy_decisions_do_not_expand`
in FAST, even though that test name lacks the discovery keywords. A lane
negative control adding `process_provably_dead(0)` to production
`ownership/reader.rs` failed this shared guard with `1 identity decisions`;
the temporary addition was removed. The four liveness tests passed on the
unchanged source. No legacy baseline allowance was added.
<!-- trace:BUG-2574 | ai:codex -->

`tests/test_ci_structural_guards.py` checks new ratchet/inventory test names
and ratchet/inventory test-module conventions across workspace Rust sources.
It masks Rust comments and string fixtures before discovery. Mixed runtime
suites retain explicit per-test exclusions in
`scripts/ci-structural-exclusions.json`; additions to those suites still need a
new reviewed disposition. New structural guards should use `ratchet` or
`inventory` in the test name (or a `*_ratchet_tests.rs` / `*_inventory_tests.rs`
module). The audit rejects missing selection and stale exclusions.

The #3926 regression is exercised by
`story_2326_ambient_aida_inputs_have_a_disposition`: introducing
a production literal `"AIDA_SWEEP_PARENT"` without adding it to the shared
key inventory makes this FAST test fail with `unclassified production input
AIDA_SWEEP_PARENT`. Restore the inventory before publishing. FAST remains a
train-only publication proof; it does not authorize direct shipping.

Lane validation for TASK-3791: all 50 shared tests passed in 6.18 seconds;
seven core launch-policy tests passed, and the three selection-audit plus five
CI-tier fixtures passed. Injecting an unclassified production
`AIDA_SWEEP_PARENT` literal produced the expected FAST-test refusal; the temporary
fixture was removed. These are lane measurements, not hosted-runner timings.

The #3926 lib-0 failure is also covered by the shared
`resolve_aida_exe_ratchet_tests::no_cli_source_outside_the_resolver_uses_raw_current_executable_lookup`
guard. Its dedicated ratchet module runs in FAST and FULL; the selection audit
explicitly verifies that removing that module from FAST fails coverage. Adding
`std::env::current_exe()` outside the resolver makes the shared guard fail.
<!-- trace:TASK-3791 | ai:codex -->
