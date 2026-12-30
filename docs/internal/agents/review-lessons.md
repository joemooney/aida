# Review lessons from the AIDA repository

Dates identify the original observation or, where the note lacked a date,
its collection in the 2026-10-03 migration.

## Reviewing tests and CI

- **2026-06-06 — MCP compatibility.** A crate test can pass while the
  external client fails. For changes to tool calls or resource responses,
  check the stdio cases in `tests/test_mcp_stdio.sh` against the binary
  built from the change.
- **2026-09-20 — Scope of a build.** Map the diff to the affected crates,
  integration targets and generated copies. A package check can miss
  a broken consumer in another crate or a stale discipline mirror.
- **2026-09-20 — Session inputs.** When a queue test fails only in a seat,
  compare the run with `AIDA_SESSION_ROLE` and `AIDA_USER` unset. The
  first changes role checks and the second can select a different queue.
- **2026-10-03 — Inline tests.** Read the changed Rust modules for test
  functions inside conditional test modules. A path list can miss all
  the new fixtures when they live beside the implementation.
- **2026-10-03 — CLI audit.** A new subcommand can change the JSON support
  catalog. Run `scripts/generate-format-json-audit.py` with the branch
  binary and `docs/internal/cli-format-json-audit.md` as output. Check
  the result with `cargo test -p aida-cli --test bug_1502_format_json_audit`.
- **2026-10-03 — Shell tests.** Look up the test filename in
  `.github/workflows/ci.yml` and check the job condition and prerequisites.
  A passing local script can sit outside every CI lane.
- **2026-10-03 — Forge fixtures.** Use `RecordingForge` to supply the
  change state. For an already merged change, a repository without an
  origin exposes an unexpected dependency on a live remote.

## Reviewing state transitions

- **2026-09-20 — Squash detection.** Compare the investigation method
  with the predicate used in production. For branch retirement, advance
  the base after the squash and repeat the check. A comparison against
  the current tree can lose a match when a later change edits the same file.
- **2026-09-20 — Review ownership.** A shelved spec can still have a
  review in progress. Check the PR's current head and owner with
  `aida pr state` on GitHub before acting on a handoff.
- **2026-09-30 — Store mirrors.** When a project has mirrors, check
  `aida remote status` after store writes. Compare each hub's tip with
  the local history before using `aida db sync --push` to publish updates.
- **2026-10-01 — Cache fixtures.** For `probe_cache_writable`, keep the
  worktree directory writable and make only the linked database target
  read-only. Making the whole directory read-only also removes the fallback
  location. Verify the target bytes and the location of any fallback.
- **2026-10-02 — Best-effort hooks.** In
  `scripts/install-agent-skill-hooks.sh`, check each fallible operation
  under `set -e`. A failed directory creation or link must reach the
  skip path in best-effort mode. Exercise that path with a denied write.
- **2026-10-03 — Merge holds.** When a new hold preserves an existing
  recusal, check that its route survives even with no eligible reader
  online. Recomputing the route during preservation can clear it.
- **2026-10-03 — Seat activity.** In `seat_has_own_work`, compare the
  child's age with the elapsed time since the heartbeat. Both ages grow
  together. Test a child that started after the heartbeat at several
  elapsed times to catch an accidental fixed cutoff.

## Working with local builds

- **2026-09-27 — Shared targets.** Check the active build directory and
  installed development binary before reclaiming space. A worktree can
  share the primary checkout's target. Inspect the plan from
  `aida worktree reclaim` before removing any build output.
- **2026-10-03 — Build provenance.** Inspect the checkout before building
  a binary used by other sessions. With a shared target, verify the
  executable actually contains the change under test. Use an isolated
  build for a smoke test of a specific revision.
