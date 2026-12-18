# Moving the regeneration experiments out of core

<!-- trace:STORY-3962 | ai:codex -->

Sketch for advisor signature before code. This covers first-wave item 2.
Source inventory at `b39332f0601`. The pickup branch uses current `origin/main`
at `4ff20fa7fcf`.

## (a) Destination and callers

Apply AC1 and ADR-602(e) per part. Keep store writes, landing decisions,
credential handling and containment in the engine. Ask who still uses the
rest. Delete unused parts when the record permits it. Give a part that needs
core code its own crate and binary in this workspace. Give a part that needs
only AIDA command outputs its own repository.

Run these searches at the source pin, or in a checkout of that tree.

```sh
rg -n 'regen::|RegenCommand::|export_corpus|regen_summary|read_records_at' aida-cli-lib aida-cli
rg -n 'reconstitute::|RECONSTITUTE|handle_reconstitute_command' aida-cli-lib aida-cli
rg -n 'compete(_cmd)?::|handle_zen_compete|--compete' aida-cli-lib aida-cli
rg -n 'pr_train_regen\.rs|regen::(regenerate|derived_car_tree|ledger_car_tree|ledger_gate|touched_paths)' aida-cli-lib
rg -ni 'aida[- ](regen|reconstitute|compete)|pr_train_regen|"regen"\s*,\s*"corpus"' scripts Makefile aida-core/templates aida-cli/tests
rg -ni 'aida[- ](regen|reconstitute|compete)|pr_train_regen|"regen"\s*,\s*"corpus"' /tmp/aida-3962-regen /home/dirtlab/ai/{herdr,aida-check} -g '!**/target/**' -g '!**/reference/**'
```

- **Corpus export stays in core.** `regen.rs::export_corpus` reads committed
  objects and produces v1 `corpus.json` and `manifest.json`. The registry
  exposes it via `aida regen corpus`. The MCP test uses it to build a fixture.
  The separate `aida-regen` repository's `aida_regen/corpus.py` calls that
  command directly and validates its output. Keep its spelling and format
  through the scoring cut. The existing
  `corpus_format_version_1_keeps_every_field` test pins the format.
- **Score and controls move to the existing `aida-regen` program and
  repository.** `command_registry.rs` registers `REGEN`. `regen.rs` dispatches
  score, controls, consensus and report. The scoring readers and writers are
  within this family. No digest or status-line caller remains. Joe's
  December 11 06:58 ruling requires the trust rules to be rebuilt in
  `aida-regen` and compared with results from the last core scorer before
  deleting core scoring. Local usage silence cannot waive this gate.
- **Consensus and reporting.** Keep strict consensus analysis in
  `aida-regen`. Its inputs are trial records and, if needed, the corpus export.
  Core's `consensus --file` uses store transactions to deduplicate and file
  drafts. Recommend deleting this unused command option, leaving the
  implementation and tests in the historical reference. If a user needs it,
  keep mutation behind a core command and prove equivalent deduplication
  before removing the old path. Recommend removing the legacy report and its
  ancillary features from core at scorer cutover, retaining their source and
  tests in the reference. The separate program already has its own analysis
  and reports. Joe's ruling also parks the installer, name adapter, crash or
  wrong-answer diagnostics, completeness feature and check-to-clause mapping
  in the reference until somebody asks for them.
- **Reconstitute is a candidate command in `aida-regen`.** The registry
  invokes `run_reconstitute`, then `handle_reconstitute_command`. There is no
  other production Rust caller. Its store-only arm uses `aida show` and
  `aida graph tree`, but also reads requirements and uses criteria tracing
  helpers in-process. Give the external command core's read-only data by
  command. Keep candidate confirmation in `aida harvest <SPEC> --from <file>`.
  The proposal file alone grants no authority.
  The survey found no runtime use. Confirm with Joe before spending on the
  move. Delete it if nobody needs it. A move waits for STORY-3966.
- **Compete's experimental runner and report move to `aida-regen compete`**
  once it can use core command outputs for its engine operations. The
  registry calls `run_compete` and `zen_cmd.rs` calls `handle_zen_compete`.
  Both use the arm runner. Launch and review also use the adapter in
  `compete.rs`. That adapter and Zen's authority-bearing work stay in core.
  Joe explicitly wants to keep the experiment. Keep it in place until the
  source-visible arm contract is ready.
- **`pr_train_regen.rs` stays.** `pr_train.rs` loads it as its own `regen`
  module. The train calls it for derived and ledger car trees, touched-path
  checks, the ledger gate and regenerate-or-rebuild. Generated train tests
  exercise that path. Its 697 lines regenerate declared files in train
  trees. It has no experiment caller.

The scripts and templates show inventories and documentation. The tests show
fixtures and dispatch coverage. The sibling scan found the live corpus caller
above, no experiment consumer in `herdr`, and AIDA source, templates and
research notes in the `aida-check` checkout. Local `~/.aida/usage.jsonl` had
zero parseable `cmd` values naming regen, reconstitute, compete or zen from
November 6 through December 17 MST (24 malformed rows skipped). The log is
local and cannot establish use on other hosts or invocation of `aida-regen`.

Checked `joemooney/aida-regen` main at `407f460`. Corpus cutover is in
`9d2745a`. The scorer with history is in unbuilt `reference/core-scorer/`
at `c10c254`, from core `c11b9f9d518`. The built Python scorer and its
existing controls predate that import. The pinned core scorer and those
sources show different isolation and evidence rules. No landed rebuild and
comparison of the core trust rules was found. Core deletion remains blocked.
Capture the last supported core scorer's exact SHA and fixtures at cutover.

## (b) The one seam for digest and status line

Use one optional read-only command, `aida-regen summary --format json`.
PR 6245 (`e7bf33801f2`) already removed both core readers. Keep them out in
this wave. If the advisor requests the summary again, both should use this
single contract. A subprocess lets the scorer own eligibility, record
selection and the summary format. It needs no shared crate or copy of
core code.

Input is the project context via cwd. Output is one versioned JSON object
with latest ordinary trial ID, UTC timestamp, outcome, flags and nullable
discriminating R1 passed/total counts. An explicit no-trial outcome has no
counts. An unsuccessful latest attempt has no headline even if an older
trial passed. Compute age at display time. R2 and control runs supply no
headline. Both consumers omit the optional line on a missing executable,
timeout, nonzero exit or invalid/unsupported JSON. A bounded read-only call
must start no trials, write no store state and supply no gate credit.
Corpus export in (a) is the existing input to the experiment.

## (c) Split of compete.rs and compete_cmd.rs

- Keep `VendorAdapter`, `vendor_adapter`, `headless_argv` and `ask_ai_argv`
  in core. `agent_launch.rs::dispatch_fallback_guidance` uses the first two
  functions for its headless fallback. `review_commands.rs::ask_ai_review_once`
  uses `vendor_adapter` and `ask_ai_argv`. Neither caller needs ranking or
  experiment state.
- Move arm comparison, diff counting, objective check result parsing,
  deterministic ranking, judge prompts/verdicts and human reports from
  `compete.rs`. Move the report-only coordination from
  `compete_cmd.rs::handle_compete_command` and `run_compete_judge`. The
  experiment selects the arms and ranks their results. Core owns worktree
  creation, vendor sign-in, command execution under policy and permissions.
  Replace direct spawn and wrapper calls in `run_compete_arm`,
  `build_compete_arm_command` and `build_compete_judge_command` through core
  commands. JSON returns arm status, branch and base/head IDs, objective
  build/check results, touched paths and diff stats. Refused or missing
  evidence cannot qualify an arm. Keep the optional judge text call in core.
- `handle_zen_compete` also merges a winner locally, cleans branches and
  writes outcome records/comments. Keep those steps and selection checks in
  core. Zen can consume an external comparison once core can verify its
  inputs and result against the same arms. Until that parity is shown, keep
  the current Zen path and its needed helpers. The external program gets
  no landing authority.
- STORY-3966's text path has landed (PR 6036). `aida vendor run` returns
  text under limits. Reconstitute currently uses
  `spawn_vendor_headless_with_seat` and reads model-created JSON files.
  First prove the store and baseline probes can return equivalent JSON as
  text with the allowed input context. Compete arms need source-visible
  worktree writes. They need the separate core one-writable-folder runner
  described in the December 11 decisions, or an existing core command that
  proves the same contract. The current trial runner's temporary sign-in
  exception grants no new credential-handling scope. In the destination,
  `trial.py::sandbox_argv` mounts a supplied work directory, so it can carry
  a prepared source tree in principle. It also accepts configured binds,
  and `run_trial` can seed vendor state. Code inspection establishes input
  visibility only. The arm fixture in (d) must establish the core policy,
  objective check evidence and pinned branch identity before cutover.

## (d) Slices in landing order

Estimates count hand-written additions and removals together. M and D count
pure moved and pure deleted lines separately, including inline tests. The
pin has 850 lines in `regen.rs`, 10,107 in `regen/`, 2,195 in
`reconstitute.rs` and 3,602 across the two compete files. Keep one move in
flight. Each row names a proposed check to add or strengthen. Require it to
fail on the preceding tree and pass on the slice. Split any row whose
hand-written diff would exceed 300.

| Slice | Files and change | Hand / M / D | Must-fail check |
| --- | --- | --- | --- |
| 1. Guard rails | The command guard landed in PR 6299. `scripts/check-help-golden-cochange.sh` reads command names from `aida-cli-lib/src/tests/golden/cli_help_snapshot.txt` and reasons from `scripts/core-command-reasons.txt`. The dependency half is deferred to the first slice that puts a separated part into this workspace (advisor ruling 2026-12-18 00:50). | 240 / 0 / 0 | Mutation test adds a forbidden dependency or unexplained top-level registration. |
| 2. Destination CI | In `aida-regen`, add `.github/workflows/ci.yml` and installed CLI smoke. Reuse corpus validation. | 130 / 0 / 0 | Clean-wheel smoke runs the corpus client against pinned v1 fixture JSON. |
| 3. Oracle and isolation | `aida_regen/score.py`, oracle runner module and `tests/test_score_trust.py`. Require trusted pinned oracle and bounded confined scoring. | 280 / 0 / 0 | Oracle drift, timeout and fallback each deny a score. |
| 4. Check identity and controls | Same scorer plus controls module and fixtures. Require exact check IDs, clean matched reference repeats and stub discrimination. | 270 / 0 / 0 | A missing control or duplicate check refuses; a stub-passing check leaves the denominator. |
| 5. Records and consensus | `aida_regen` record and consensus modules and fixtures. Bind corpus, oracle, bundle and check set. Analyze three matching trials. | 280 / 0 / 0 | A mismatched hash refuses and all-fail differs from partial-fail. |
| 6. Compare scorers | `aida-regen/tests/fixtures/core-scorer/`, comparison test and release notes. Pin core SHA, inputs, records and refusals. Publish parity and install evidence. | 200 / 0 / 0 | Golden comparison catches a divergent denominator, eligibility flag or consensus class. |
| 7. Retire core score | `regen.rs`, `regen/`, command schema and CLI docs. Drop score, consensus and report together after slice 6. Keep corpus and its fixture. | 220 / 0 / ~10,400 | CLI contract shows corpus still works and obsolete leaves are rejected. |
| 8. Reconstitute reads | `criteria.rs`, `reconstitute.rs`, CLI fixture. Reuse or complete the JSON read for trace and criterion inputs if Joe confirms use. | 250 / 0 / 0 | Fixture returns the same traced pairs and spec context as the in-process reader. |
| 9. Reconstitute probes | `aida_regen/reconstitute.py` and tests. First wire probe prompts and bounded JSON text results to STORY-3966. | 270 / 0 / 0 | A fake vendor yields a probe result and malformed or refused text yields an unknown arm. |
| 10a. Reconstitute parity | Same external module and fixtures. Add two-arm matching, scores and harvest output. | 280 / 0 / 0 | Two-arm fixture preserves scores, unknown states and harvest payload. |
| 10b. Reconstitute removal | Core `reconstitute.rs`, registry and docs. Retire the core command after slice 10a. | 120 / 0 / ~2,195 | Registry fixture requires the old command to be absent and the harvest reader to accept the destination's fixture. |
| 11a. Arm contract | Core `launch/`, worktree command and fixtures. Reuse the approved source-visible runner after its separate spec lands. Expose objective evidence through the core command contract. | 270 / 0 / 0 | Fake arm sees pinned source, writes only in its owned workspace and returns objective status. Refusal yields no passing evidence. |
| 11b. Arm client | `aida_regen/compete.py` and fixtures. Wire the destination to the arm contract. | 250 / 0 / 0 | Fake AIDA refuses a second unsupported arm before either worktree is created. |
| 12a. Compete ranking | `aida_regen/compete.py` and fixtures. Rank eligible arm results deterministically. | 250 / 0 / 0 | Two-arm fixture matches rank, ties and failed-arm handling. |
| 12b. Compete judge | Same external module and fixtures. Add the optional judge via the core text command. | 240 / 0 / 0 | Judge fixture preserves blind labels and refuses verdict credit for malformed output. |
| 13a. Compete cutover | Core `compete*.rs`, registry and docs. Retire the report-only core command once the installed replacement passes parity. Keep the helpers Zen still needs. | 160 / 0 / ~350 | Old registry entry is absent. External CLI fixture preserves dry-run and branch results. |
| 13b. Zen split | Core `compete*.rs` and `zen_cmd.rs`. Keep the landing tail in Zen. Retire redundant helpers only after the external comparison has Zen parity. | 260 / ~400 within core / ~900 after parity | Zen fixture rejects missing or inconsistent arm evidence with no merge or outcome record. |

If Joe confirms reconstitute is unused, replace slices 8–10 with one
deletion PR (about 120 hand-written and 2,195 pure deleted lines). Its check
asserts the retired registry entry is absent and harvest still accepts a
fixture. No future summary implementation is required for the move.

## (e) CI check for AC3

- In AIDA's `.github/workflows/ci.yml`, run the boundary check with
  `make check-ci-source` in `fast-gates` and the same check in FULL's
  `build` gates shard. The required `build-result` aggregates both tiers.
  Compare the golden help snapshot (`aida-cli-lib/src/tests/golden/cli_help_snapshot.txt`)
  against the trusted base and require a reason in `scripts/core-command-reasons.txt`
  for each new core top-level command. Check the resolved dependency
  graph of any in-tree separated crate across feature edges for a path to a
  store writer or gate. Reject direct, aliased and transitive paths.
  Add mutation fixtures to the structural guard suite.
- In `aida-regen`, add a required Linux `regen` job to
  `.github/workflows/ci.yml` on PR and main push. Build a wheel with
  `python3 -m pip wheel --no-deps --wheel-dir dist .`. Install it in a
  clean venv and run `aida-regen --help` outside the source tree. Run
  `python3 -m unittest discover -s tests` with Python 3.11+ and bubblewrap.
  Require offline corpus, scorer parity, refusal and fake-vendor contract
  tests as their slices land. The job checks that the wheel depends on AIDA
  only through commands and contains no copied engine modules or built
  reference code. Use a pinned AIDA binary for command contract tests.
  No hosted job was present at the checked destination head. Enable the
  required check and prove it catches a broken wheel or contract before
  deleting any core implementation.

### Open questions for the advisor

- Who still needs reconstitute, legacy report or `consensus --file` outside
  the observed log? Which reports, if any, should leave the reference?
- Which pinned core revision and fixture set will be the parity baseline?
  Who owns the destination's required CI and release cutover?
- Which core command owns the source-visible arm contract? Can the
  text-only probe path preserve reconstitute's input and output guarantees?
- Does anyone need an optional digest/status summary again? If so, sign its
  field and latency contract before reconnecting a consumer.
