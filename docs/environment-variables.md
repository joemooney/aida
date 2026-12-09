# Environment variables

The canonical reference for every `AIDA_*` environment variable AIDA reads.

Long-running AIDA processes resolve their subprocess binary once, so rebuilding
AIDA while a TUI, supervisor, or drain is running is safe.

Until now these were documented piecemeal — scattered across `CLAUDE.md`,
per-feature docs, and source comments. This chapter is the single place to look
up *what a variable does, its default, who sets it, and its scope*.

Inventory built by grepping every read pattern (`std::env::var`, `var_os`,
`env!`, shell `${VAR}`) across the workspace and reading each call site —
defaults below are verified against source, not guessed.

## How to read this chapter

**Precedence.** Where a variable shadows a `.aida/config.toml` setting, the
order is almost always **CLI flag → environment variable → config file →
built-in default**. The environment variable overrides config; an explicit CLI
flag overrides the environment variable.

**Boolean parsing.** AIDA has two boolean idioms:

- *Opt-out knobs* (a feature that defaults **on**): disabled by setting the var
  to one of `false` / `0` / `no` / `off` (case-insensitive). Any other value —
  or leaving it unset — leaves the feature enabled.
- *Opt-in flags* (a feature that defaults **off**): enabled by `1` (some also
  accept `true` / `yes` / `on`). Unset leaves the feature off.

The "Values" notes call out which idiom each variable uses.

**"Who sets it" legend:**

| Tag | Meaning |
| --- | --- |
| **user** | You set it (shell export, `.envrc`, CI config) to change behaviour. |
| **launch-path** | AIDA sets it on a child process it spawns — orchestrator phases, headless `claude -p`, `aida agent new`. You normally don't set these by hand; they're documented so you can recognise them in a process environment. |
| **dev** | Set by the `aida dev` shell helpers or exported manually during AIDA development. |
| **test** | Read only by the test harness / unit tests. Not a product knob. |
| **build** | A compile-time stamp injected by `build.rs` via `cargo:rustc-env`, baked into the binary — not read from the runtime environment. |
| **ops** | Set by whoever deploys `aida-server` (the REST/gRPC service). |

**"Scope" legend:** *process env* = read from the current process environment
(propagates to children); *shell session* = an export that persists for the
shell until cleared; *compile-time* = baked into the binary at build.

---

## Init post-hooks

These variables are set by `aida init` only for executable
`~/.aida/init.d/*.sh` scripts. Hooks run after a successful init with their
working directory set to the initialized project root; `--no-post-hooks` skips
them.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_INIT_PROJECT_ROOT` | Absolute path to the project that just finished `aida init`. | set for post-init hook children only. | launch-path (`aida init`) | child process env |
| `AIDA_INIT_PROJECT_NAME` | Project name from `--name`, otherwise the project directory basename. | set for post-init hook children only. | launch-path (`aida init`) | child process env |
| `AIDA_INIT_LANG` | Language requested by `aida init <DIR> --lang` (`rust`, `python`, `node`); empty for in-place/local init without a language bootstrap. | empty when no language was requested. | launch-path (`aida init`) | child process env |
| `AIDA_INIT_REMOTE_URL` | Final `origin` URL after bootstrap remote setup; empty for local-only projects. | empty when no `origin` remote exists. | launch-path (`aida init`) | child process env |
| `AIDA_INIT_FORGE` | Detected forge family for the final origin URL: `github`, `gitlab`, or `none`. | `none` when no known forge is detected. | launch-path (`aida init`) | child process env |

---

## Identity & session

Who the caller is, and which session/role/spec the work belongs to. Most of
these are exported by `aida role enter` or set by `aida agent new` when it
spawns an agent.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_USER` | Queue identity — the `user_id` the work queue shards on. | Resolution cascade: `AIDA_USER` → `USER` → `USERNAME` → `"default"`. | user | process env |
| `AIDA_FOCUS` | Overrides the active focus context (an epic/spec id) that scopes `aida list` / `aida status` / `aida queue list` to that spec's subtree (STORY-706), and is the scope the focus-scope drift guard checks work-start against (see `[focus] out_of_scope` below, STORY-717). Highest-precedence tier above the `.aida/focus` marker; a blank value falls through to the marker. | unset = use `.aida/focus`, else no focus. | user (or `aida focus <spec>` writes the marker) | process env |
| `AIDA_TEAM_REQUIRE_USER` | In a team context (a `registry/nodes.toml` roster with >1 node, or a node other than this clone), upgrades the distinct-identity guard from a warning to a hard refusal of WRITE ops while the resolved id is the shared `"default"` fallback (STORY-640). Reads are never blocked. | unset = warn only. Override with `1`/`true`. | user | process env |
| `AIDA_IDENTITY_GUARD` | Policy for the cross-identity guard (TASK-1150): when a queue add/remove or disposition-lease acquire/release would operate on a queue/lease owned by a *genuinely different* user id than this shell's identity on one machine (`user-a` vs `user-b` — not just a case variant, per TASK-951), it surfaces the mismatch instead of silently crossing identities. Distinct from `AIDA_TEAM_REQUIRE_USER`, which guards the shared `"default"` fallback in a team; this guards two *distinct* ids on one box. | `warn` (surface on stderr, proceed). Set `refuse` to block the op (non-zero exit), or `off` to silence. | user | process env |
| `AIDA_AUTHOR` | Default author stamped on work items and comments. | Cascade: `AIDA_AUTHOR` → `USER` → `USERNAME` → `"Unknown"`. | user | process env |
| `AIDA_SESSION_ROLE` | Active role label for the shell (`implementer` / `advisor` / `reviewer` …) — a display/routing hint for the statusline, pickers and queue routing. It never grants authority: setting it to `guest` or `requester` only narrows a shell to stakeholder capabilities. Role-restricted writes (e.g. `queue add`) validate the session grant issued by `aida role enter` at a TTY, and setting this variable by hand confers none. | unset = no role. | launch-path (`aida role enter` export) | shell session |
| `AIDA_SESSION_PROJECT` | Project root for the active session. | unset = derived from the statusline project root. | launch-path (`aida role enter`) | process env |
| `AIDA_SESSION_SCOPE` | The spec/requirement ID the session is scoped to. | unset = `None`. | launch-path | process env |
| `AIDA_SESSION_PURPOSE` | Free-text purpose recorded when entering a role. | unset = none. | launch-path (`aida role enter`) | process env |
| `AIDA_SESSION_ID` | Unique session identifier for telemetry/audit correlation. | unset = `None`. | launch-path (`aida session start`) | process env |
| `AIDA_SEAT_CONTEXT_CEILING` | Context size (tokens of the latest model call, read from the tail of the hook's session transcript) at which the per-turn `aida awaiting --notice` line tells the seat to hand off (`aida session handoff --seat <seat> --write -`) and restart. `0` disables the rotation notice; garbage falls back to the default. | `300000`. | user | process env |
| `AIDA_AI_TOOL` | Name of the AI interface in use (audit/telemetry attribution). | unset = `None` (empty treated as unset). | user | process env |
| `AIDA_AGENT_TYPE` | Agent flavour (`claude` / `codex` / `antigravity` / …). | Sniffed from `CODEX_*` / `ANTIGRAVITY_*` / `GEMINI_*` / `CLAUDE*` env prefixes; falls back to `"other"`. | launch-path (`aida agent new`) | process env |
| `AIDA_AGENT_NAME` | Unique name of the running agent process (e.g. `claude-3f2a`). | unset = `None`. | launch-path | process env |
| `AIDA_AGENT_ID` | Self-declared registered-agent id used by merge-hold recusal (STORY-1397): personalizes the read-only `aida awaiting` recusal rows (recused / routed-reader) and makes `aida merge-hold clear` REFUSE when it names a recused principal. It is NOT an authenticated identity: it never satisfies the independence rule and never grants a clear — clearing requires a human at a terminal, recorded as `human:<user>`. | unset = no agent identity (human/unknown view). | user / launch-path | process env |
| `AIDA_AGENT_REGISTRY_TOKEN` | Auth token for agent-registry writes. | unset = `None`. | launch-path | process env |
| `AIDA_ADVISOR_SESSION_UUID` | UUID of the live advisor session, used for fork-from-live discovery. | unset = falls back to an mtime scan. | launch-path (advisor orchestrator) | process env |
| `AIDA_REGISTRY_PATH` | Path to the requirements registry file (legacy/centralized layouts). | Cascade: `AIDA_REGISTRY_PATH` → `REQ_REGISTRY_PATH` → default location. | user / dev | process env |
| `AIDA_COMPETE_JUDGE` | Overrides the binary spawned for `aida compete --judge` (the rubric judge). The flags are still chosen by `--judge-vendor` (claude → `-p …`, codex → `exec …`); only the executable swaps — point it at a wrapper. | unset = the `--judge-vendor` default binary (`claude` / `codex`). Empty/whitespace falls back to the default. | user / dev | process env |

---

## Autonomy & lifecycle

Knobs that govern unattended runs, the autonomy ladder, and the auto-promote /
auto-archive / auto-followup behaviours that fire on `aida pull` and at session
close.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_ZEN` | Marks a zen-mode session — auto-resolves mechanical confirmation prompts (including merge). | unset = off. Enabled with `1`. | user (`--zen`, inherited by children) | process env |
| `AIDA_ZEN_TOKEN` | Per-invocation UUID proving zen provenance for standalone `--zen` sessions (bare UUID only). | unset = no standalone zen token. | launch-path (`--zen` dispatch) | process env |
| `AIDA_ZEN_PAUSE_ALWAYS` | Forces a standalone zen finish-checkpoint to pause at grab-next/stop even on a clean finish. | unset = off. Enabled with `1`. | launch-path (`--pause-always`) | process env |
| `AIDA_ZEN_NO_AI` | Forces the `aida zen "<thought>"` free-text front door to skip the AI draft and capture the thought verbatim (offline / deterministic). | unset = use the AI draft when Claude CLI is reachable. Enabled with `1`. | user | process env |
| `AIDA_HEADLESS` | Signals skills that they are running unattended (set by headless launchers). | unset = interactive. Set to `1` when headless. | launch-path (headless launchers) | process env |
| `AIDA_HEADLESS_VENDOR` | Selects which vendor's headless CLI the orchestrator drain spawn launches — `claude` (`claude -p …`) or `codex` (`codex exec …`). Takes precedence over `[orchestrator] headless_vendor`; an unrecognized value is ignored and the config/default applies. Read at `aida-cli/src/session.rs` (`resolve_headless_vendor`). The per-invocation `--vendor`/`--agent` flag on `aida zen` / `aida queue work` / `aida burndown run` sets this (and an in-process override tier that wins over even a pre-set value) so a single drive can pick the implementer vendor without exporting the env (TASK-1116). trace:STORY-683 trace:TASK-1116 | unset = `[orchestrator] headless_vendor`, else the uniform `[agents] vendor` knob (project `agents.toml` > project `config.toml` (tracked/worktree-inherited) > global `agents.toml`; STORY-761/BUG-704), else `claude`. | user | process env |
| `AIDA_AGENT_CMD` | Overrides the PROGRAM invoked at every HEADLESS agent spawn site (drain phase, headless resume, advisor tier, and the `claude agents --json` liveness query) — the vendor binary (`claude` / `codex`) is swapped for this executable while the full argv (all flags + the brief/prompt positional) is passed through unchanged, so a scenario mock receives exactly what the real vendor CLI would (EPIC-59). Only the executable swaps; the flags are still chosen per vendor. Interactive TTY launches are unaffected. Read at `aida-cli/src/session.rs` (`resolve_agent_program`). trace:TASK-1081 | unset = the native vendor binary. Empty/whitespace falls back to the native binary. | user / dev / test harness | process env |
| `AIDA_TUI_VENDOR` | Selects which vendor CLI a hosted `aida tui` tab launches behind `aida queue work` — `claude` (default) or `codex`. Takes precedence over `[tui] vendor`; an unrecognized value is ignored and the config/default applies. Codex has no caller-minted session id, so a Codex tab hosts a fresh session with no `--session-id`/`--resume`. Read at `aida-tui/src/config.rs` (`TuiConfig::load`). trace:TASK-895 | unset = `[tui] vendor`, else the uniform `[agents] vendor` knob (project `agents.toml` > project `config.toml` (tracked/worktree-inherited) > global `agents.toml`; STORY-761/BUG-704), else `claude`. | user | process env |
| `AIDA_TUI_LIVENESS_TTL_SECS` | Freshness window (whole seconds) for the `aida tui` cockpit's per-row liveness glyph before it re-runs the `aida ps` probe. Higher = fewer probes (the probe is ~1.3s; BUG-676). Absent / non-numeric / `0` falls back to the 20s default. The probe also only fires when a liveness-showing scope is on screen and never while a previous probe is in flight. Read at `aida-tui/src/redesign/liveness.rs` (`probe_ttl`). trace:BUG-676 | unset = `20`. | user | process env |
| `AIDA_TUI_REDESIGN` | Selects the `aida tui` rendering model: the EPIC-54 action→target command-palette redesign (default) vs the legacy PTY-supervisor TUI. **Now default-ON (TASK-1051)** — an explicit opt-OUT (`0`/`false`/`no`/`off`, case-insensitive) selects the legacy TUI; unset/empty/any other value renders the redesign. Read at `aida-tui/src/redesign/mod.rs` (`enabled`, re-exported as `aida_tui::redesign_enabled`) — the CLI launcher gate (`aida-cli/src/main.rs`) and `aida_tui::run` share the predicate. trace:TASK-1051 | unset = redesign (default-on). | user | process env |
| `AIDA_BURNDOWN_LOCK_HELD` | Tells the spawned `/aida-burndown` agent that the launcher (`aida burndown run`) already holds the exclusive drain lock, so it must NOT re-check for a "competing" drain (that check detects its own launcher and self-deadlocks, BUG-607). | unset outside a burndown launch. Set to `1` by `aida burndown run`. | launch-path (`aida burndown run`) | process env |
| `AIDA_BURNDOWN_BG_WAIT_CEILING_MS` | Overrides the bounded background-wait ceiling AIDA sets on every headless child it spawns (see `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS` below). Precedence: this variable → `[burndown] bg_wait_ceiling_ms` in `.aida/config.toml` (project, then `~/.aida/config.toml`) → the default. Any value below the 60 000 ms floor — including `0` — is clamped UP: wait-forever is deliberately unreachable, because it removes the safety valve that lets a genuinely wedged task surface. An unparseable value is ignored rather than fatal. trace:TASK-1169 | `2700000` (45 min — worst-case cross-platform CI plus margin). | user | process env |
| `AIDA_BURNDOWN_ORDER` | How a drain orders its unblocked ready set: `priority` (high before medium before low, ties broken by queue-insertion time) or `queue` (strict queue-insertion order — oldest `added_at` first, no priority reordering). `input` is a back-compat alias for `queue`. Top tier of the ladder: this variable → `[burndown] order` in `.aida/config.toml` (project, then `~/.aida/config.toml`) → `priority`. `aida burndown plan --order` / `aida burndown run --order` set it, and `burndown run` exports it so the headless drain's own re-resolves use the same order. An unrecognized value falls through to the next tier rather than failing the drain. trace:TASK-1175 | unset = config, else `priority`. | user / `--order` flag | process env |
| `AIDA_NO_HUMAN_ACKNOWLEDGED` | Acknowledges the scope of `--no-human` so an unattended run can skip the interactive confirmation. | unset = interactive acknowledgement required. Set `1`. | user | process env |
| `AIDA_NO_HUMAN_MODE` | The `--no-human` scope slug propagated to phase children for the statusline. | unset = fully interactive. | launch-path (orchestrator) | process env |
| `AIDA_PERMISSION_MODE` | Overrides the agent permission posture (beats config and the `[agents] bypass` knob). | unset = config `[behavior] permission_mode`, else the AIDA-managed-worktree default. | user | process env |
| `AIDA_CALIBRATE` | Forces advisor calibration mode on/off. | unset = config `[advisor] calibration_mode`. `1` = force on, `0` = force off. | launch-path (`--calibrate` dispatch) | process env |
| `AIDA_LIFECYCLE_TAGS` | Comma-separated lifecycle short-circuit tokens (e.g. `lifecycle:no-ci-wait`). | unset = normal lifecycle. | user | process env |
| `AIDA_HINTS` | Enables/disables workflow hints. | unset = config `[hints] workflow_hints`, else enabled. Opt-out *and* opt-in idioms both honoured. | user | process env |
| `AIDA_FIRST_RUN_HINTS` | Enables/disables the passive first-run hint chain that guides a new user through file-spec → trace → review → merge → auto-complete (STORY-700). Auto-silent off a TTY; also folded under the `AIDA_HINTS` umbrella. | unset = config `[hints] first_run`, else enabled. Opt-out (`false`/`0`/`no`/`off`) *and* opt-in (`true`/`1`/`yes`/`on`) idioms both honoured. | user | process env |
| `AIDA_WITH_PLAN` | Runs a plan-prelude session before phase 1 of a drain. | unset = no prelude. Enabled with `1`. | launch-path (`--with-plan` dispatch) | process env |
| `AIDA_PANES` | Hosts each fanned-out drain implementer in its own titled terminal window instead of a background process. `tmux` runs each implementer in a window named by its spec under a dedicated `aida-drain` tmux session. Degrades gracefully to the background spawn (with a one-line notice) when not inside a tmux server or the backend is unavailable. | unset = background spawn. Set to `tmux`. | launch-path (`--panes` dispatch on `queue work` / `burndown run`) | process env |
| `AIDA_AUTO_FOLLOWUPS` | Files each `## Followups` bullet as a child TASK on reaching Done/Completed. | enabled. Opt-out with `false`/`0`/`no`/`off`. | user | process env |
| `AIDA_AUTO_BUMP` | Auto-promotes `done → completed` on `aida pull` when a referencing commit lands on main. | enabled. Opt-out with `false`/`0`/`no`/`off`. | user | process env |
| `AIDA_AUTO_MERGE_GATE` | Runs the merge-gate (short-ID assignment) after a pull. | enabled. Opt-out with `false`/`0`/`no`/`off`. | user | process env |
| `AIDA_AUTO_ARCHIVE` | Auto-sweeps old completed/rejected specs on `aida pull` (gated on `[archive] auto_after_days`). | enabled when the config gate is set. Opt-out with `false`/`0`/`no`/`off`. | user | process env |
| `AIDA_MAILBOX_AUTOSYNC` | Auto-publishes the local mailbox into the canonical store on the `aida pull` / `aida push` store legs so messages flow between users without a manual `aida mailbox sync` (STORY-643). Best-effort: a mailbox failure never breaks pull/push. Env wins over `[mailbox] autosync`. | enabled. Opt-out with `false`/`0`/`no`/`off`. | user | process env |
| `AIDA_CAPTURE_INTERFACE_CHANGES` | Captures interface-change notes at the close checkpoint. | enabled. Opt-out with `0`/`false`/`no`. | user | process env |
| `AIDA_AUTO_TEST_PLAN_CAPTURE` | Prompts at `aida queue done` (interactive TTY) for the verification steps the builder ran, stored in `implementation_info.test_coverage_notes` and surfaced in the PR body (STORY-698). | enabled. Opt-out with `0`/`false`/`no`. | user | process env |
| `AIDA_PR_SHIP_ALLOW_IN_DRIVE` | Lets `aida pr ship` merge while a drive is live, bypassing the drive-seat and drive-owned-PR guards (a deliberate in-drive direct publish). It does **not** bypass a merge-hold: a held PR still needs a human at a terminal, and a rework/recusal/untyped hold still has to be cleared with `aida merge-hold clear <PR>` first. | unset = guards active. Opt-in (`1`). | user | process env |
| `AIDA_PR_SHIP_NO_CI_WAIT` | Skips the CI wait on `aida pr ship`. | unset = wait for CI. Opt-in (truthy). | user | process env |
| `AIDA_TEE_HEADLESS` | Streams a headless child's chatter to the console (failures always stream regardless). | enabled. Opt-out with `0`/`false`/`off`. | user (`--no-tee-headless`) | process env |
| `AIDA_ALLOW_INTERMEDIATE_ONLY` | Opts out of the reproducibility check for intermediate-only base diffs. | unset = check enabled. Enabled with `1`/`true`. | launch-path (`--allow-intermediate-only`) | process env |
| `AIDA_ALLOW_INTERMEDIATE` | Bypasses the gitignored-file substrate-as-bouncer pre-commit hook gate. | unset = gate enforces. Enabled with `1`. | user | process env |
| `AIDA_ALLOW_PRIMARY_COMMIT` | Operator override for the pre-commit primary-checkout gate, which refuses commits (including `git commit --amend` and `git merge --squash` + commit) in the primary checkout on the default branch when `.aida/config.toml` sets `[hooks] block_primary_commits = true`. | unset = gate enforces (when opted in). Enabled with `1`. | user | process env |
| `AIDA_ALLOW_ADVISOR_CODE` | Audited escape hatch for the vendor-agnostic advisor-no-code-write commit gate (STORY-684): lets an advisor-role session commit code for this process. | unset = gate enforces for advisor sessions. Enabled with `1`/`true`. | user | process env |
| `AIDA_LOCKING` | Overrides the `[locking] posture` config for the automatic advisor-lock enforcement gate (STORY-711 slice 2) — the commit-boundary bouncer that refuses/warns when the current worktree carries a different advisor's lock than the committing session's authorization token (read from the launch-context snapshot, not this env var). Wins over `.aida/config.toml`. | unset = config `[locking] posture`, else `context-aware` (TASK-958 default). Valid values: `context-aware`/`context`, `off`, `warn`, `enforce`. `context-aware` hard-blocks a `Refused` commit only under a **corroborated live drain** (`AIDA_AUTO_COMPLETE` set AND its `AIDA_AUTO_COMPLETE_TOKEN` names a live orchestrator run), warns when solo or under a bare/stale `AIDA_AUTO_COMPLETE`; `off` disables gating; `warn`/`enforce` always warn/block on a mismatch regardless of drain. | user | process env |
| `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS` | Read by Claude Code (not AIDA): how long a headless `claude -p` session waits for its still-running background tasks at turn end before reaping them. **AIDA SETS this on every headless child it spawns** — the burndown launcher (quiet + `--verbose`), the orchestrator's headless phases, the advisor tier, the fix-forward pass, and the resume path — so a hand-typed `aida burndown run` behaves identically to a daemonized one (the divergence behind the 2026-07-18 limp incident). Value comes from `AIDA_BURNDOWN_BG_WAIT_CEILING_MS` / `[burndown] bg_wait_ceiling_ms` / the default, clamped to a non-zero floor. The load-bearing CI/merge wait no longer depends on this at any value — it runs in the launcher process (ADR-21) — so this is defense-in-depth. trace:TASK-1169 | AIDA sets `2700000` (45 min). | AIDA (launch path) | process env |
| `CLAUDE_CODE_CHILD_SESSION` | Read (not set) by the advisor-code-gate (BUG-622): when set by Claude Code on a fanned subagent, it signals a child session — never the human advisor seat — so the gate stops false-blocking a fanned implementer that inherited `AIDA_SESSION_ROLE=advisor`. | set by Claude Code on `Agent`-tool fan-out. | Claude Code | process env |
| `AIDA_PHASE_CEILING_MINUTES` | Phase watchdog ceiling (minutes). | `45`. | launch-path (`--phase-ceiling-minutes`) | process env |
| `AIDA_NO_PROGRESS_MINUTES` | No-progress watchdog threshold (minutes). | `10`. | launch-path (`--no-progress-minutes`) | process env |
| `AIDA_WORKER_SPEC_TIMEOUT` | Per-spec watchdog timeout (seconds) for the bash `timeout` wrapper in a drain loop. | `1800`. | user (drain script) | process env |
| `AIDA_WORKER_CI_IDLE` | Idle window (seconds) for the orchestrator/worker CI-wait loop (`wait_for_ci_terminal`); overrides `[drain] ci_idle`. The deadline re-arms while a required check is queued/running, or when a check appears/transitions, the check set changes, or the PR head / base tip advances. Only absence of all such progress expires the window. `0` disables the idle timer. The 20-minute default exceeds the measured 705-second p95 of the latest 97 completed GitHub `CI` runs on 2026-09-19 (`gh run list --workflow CI --limit 100`). trace:TASK-968 trace:BUG-1275 | `1200` (20 min). | user | process env or `.aida/config.toml` |
| `AIDA_WORKER_CI_ABSOLUTE` | Absolute hard ceiling (seconds) for the CI-wait loop; overrides `[drain] ci_absolute`. Bounds the total wait even while an in-flight check keeps re-arming the idle timer. Evaluated before the idle timer. `0` is **clamped to 14400 (4h)** with a warning rather than disabling the ceiling — an unbounded wait is a real hang risk (TASK-1453). At that ceiling, if a concluded failure is already known in the last rollup, the wait reports Red naming it (the still-stuck check listed as pending) instead of NoSignal; a rollup with nothing but pending checks still reports NoSignal. trace:TASK-968 trace:BUG-1275 trace:TASK-1453 | `5400` (90 min); `0` clamps to `14400` (4h). | user | process env or `.aida/config.toml` |
| `AIDA_DRAIN_FORCE` | Bypasses both the local drain-instance lock (`.aida/drain.lock`) AND the shared cross-clone drain/solo claim (`coordination/{drain,solo}.lock.toml` on `aida-store`, STORY-638) so a second `burndown run` / `queue work --auto-complete` / `solo run` may launch against the same tree or another clone sharing the store. | unset = lock enforced. Override with `1`/`true`/`yes`/`on`. | user | process env |
| `AIDA_DRAIN_LOCK_STALE_SECS` | Age (seconds) past which a still-claimed drain lock is treated as stale and reclaimed even if its PID + process-start identity still matches (wedged-process backstop). Also the TTL of the shared cross-clone drain claim (STORY-638). | `1800`. | user | process env |
| `AIDA_DRAIN_MAXTOKENS` | Hard cumulative-token budget cap for `scripts/drain-loop.sh` — passed through as `aida queue work --max-tokens`. Once a drain pass's headless `claude -p` reported tokens (input + output + cache) cross this, the drain stops cleanly at the next spec boundary (exit 7) and the loop halts. trace:TASK-966 | unset = no token cap. | user (drain script) | process env |
| `AIDA_DRAIN_MAXITER` | Hard iteration budget cap for `scripts/drain-loop.sh` — passed through as `aida queue work --max-iterations`. The drain stops before the next spec once this many specs have been acted on (shipped / punted / escalated / shelved) in a pass. trace:TASK-966 | unset = no iteration cap. | user (drain script) | process env |
| `AIDA_DRAIN_MAXRUNTIME` | Hard wall-clock budget cap for `scripts/drain-loop.sh` — passed through as `aida queue work --max-runtime`. A bare number is minutes; suffixed/compound forms work too (`90s`, `45m`, `2h`, `1h30m`). The drain stops between specs once the deadline passes. trace:TASK-966 | unset = no runtime cap. | user (drain script) | process env |
| `AIDA_DRAIN_RESUME_PHASE` | Carries the phase recorded by the latest `SpecShelved` event from `aida drain resume <SPEC>` into its child `queue work --from-pr` process. The child reconciles it with current PR reality and never rewinds to an earlier phase. | unset = normal reality-based `--from-pr` selection. | launch-path (`aida drain resume`) | process env |
| `AIDA_HOST_OVERRIDE` | Test hook: overrides the host fingerprint recorded on cross-clone coordination claims (`coordination/leases/*.toml`, `coordination/{drain,solo}.lock.toml`). Lets the multi-clone harness simulate two distinct hosts on one machine to exercise the cross-host TTL/heartbeat reclaim path (where same-host pid liveness is meaningless). Production never sets it (STORY-642). | unset = real hostname. | test harness | process env |
| `AIDA_COMMIT_STRICT` | The `aida-commit-msg` git hook rejects non-conforming commit messages. | `false`. Enabled with `true`. | user | process env |

> The bare orchestration signals `AIDA_AUTO_COMPLETE`, `AIDA_AUTO_COMPLETE_PHASE`,
> and `AIDA_AUTO_COMPLETE_TOKEN` are set on phase children by the drain
> orchestrator and corroborated against the drain-state run UUID. They are
> launch-path-only — listed under *Orchestrator-internal handshake* below.

---

## Orchestrator-internal handshake

The autonomous-drain orchestrator coordinates with its phase children
(implementer, reviewer, headless advisor) through env-provisioned file paths
and provenance tokens. **You never set these by hand** — they're documented so
you can recognise them in a child process's environment. Setting them in a
normal shell does nothing useful and is rejected when the corroborating token
doesn't match.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_AUTO_COMPLETE` | Bare "this session is orchestrator-spawned" flag (only trusted with a matching token). Also the drain signal the `context-aware` `[locking]` posture (TASK-958) reads at commit time — but only a **corroborated** live drain (this flag AND `AIDA_AUTO_COMPLETE_TOKEN` naming a live orchestrator run) makes a `Refused` commit hard-block; a bare/stale flag only warns. | unset = standalone / solo. Set `1`. | launch-path | process env |
| `AIDA_AUTO_COMPLETE_PHASE` | 1-based phase index (`1`–`6`) for the spawned phase child. | unset = standalone. | launch-path | process env |
| `AIDA_AUTO_COMPLETE_TOKEN` | Per-run UUID matching the drain-state `run_uuid`; corroborates `AIDA_AUTO_COMPLETE`. | unset = no token. | launch-path | process env |
| `AIDA_PUNT_SIGNAL_FILE` | Path the implementer writes a punt-signal file to when it hits a design-fork. | unset = no signal. | launch-path | process env |
| `AIDA_PUNT_REQUEST_FILE` | Path of the `PuntRequest` payload for the headless advisor subprocess. | unset = no request. | launch-path | process env |
| `AIDA_PUNT_RESPONSE_FILE` | Path the advisor writes its `PuntResponse` to. | unset = no handshake. | launch-path | process env |
| `AIDA_HOLD_SIGNAL_FILE` | Path the implementer writes a PR-hold signal file to. | unset = no signal. | launch-path | process env |
| `AIDA_REVIEW_VERDICT_FILE` | Path the reviewer writes its verdict JSON to. | unset = standalone review. | launch-path | process env |
| `AIDA_REVIEW_WATCH_HEAD` | Internal pinned head for watcher-launched ordinary reviewers; revalidated before vendor launch and adds no authority. | unset = ordinary reviewer path. | launch-path | process env |
| `AIDA_RED_RUN_BUDGET_SECS` | Opt-in wall-clock budget for the pre-implementation red run: right after `aida queue work` creates an implementer lane's worktree and before the agent launches, the spec's criterion-traced tests run once in that fresh lane (HEAD at the default-branch tip) (per-lane `CARGO_TARGET_DIR` inside it, never the main checkout) and the result is recorded under `.aida/red-runs/<SPEC>.json`; a timeout is recorded as `timed-out`. `0` disables it; when unset, `[drain] red_run = true` in `.aida/config.toml` enables it with a 120s budget. Read at `aida-cli-lib/src/criteria_red_run.rs`. | unset = off. | user | process env |
| `AIDA_EXIT_SENTINEL` | Path the skill touches to signal clean completion for the graceful-exit handshake. | unset = non-orchestrated path. | launch-path | process env |
| `AIDA_AGENT_CONTEXT_FILE` | Path to the role-context snapshot handed to a spawned agent. | unset. | launch-path (`aida agent new`) | process env |
| `AIDA_PROJECT_ROOT` | **Outbound-only.** Project root handed *down* to a spawned agent subprocess; AIDA only ever *writes* it when launching a child agent. AIDA does **not** read it on the resolution side — `find_project_root` resolves reads by walking up from CWD for `.git`, so exporting `AIDA_PROJECT_ROOT` in an interactive shell does **not** redirect where `aida` looks (it's a silent no-op for reads). To target a different project, `cd` into it or use `AIDA_STORE` for the store. (BUG-567 Finding 2: documenting the name-vs-behavior mismatch rather than changing it, the lower-risk option.) | unset = computed at launch. | launch-path | process env |
| `AIDA_ASCIINEMA_WRAPPED` | Guards against double-wrapping when `--asciinema` re-execs `aida` under a recorder. | unset. Set `1` by the recorder subprocess. | launch-path | process env |

---

## Deputy jobs (`aida deputy`)

`aida deputy` runs jobs that other sessions submit, in the operator's
terminal. It sets these variables on each job it runs and on the `aida`
shell function's call that starts it. **You never set these by hand.**
Setting them does not give a process any authority. If a process has
`AIDA_DEPUTY_JOB` set but the deputy's terminal marker for that job is
missing, the human-terminal checks refuse it.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_DEPUTY_JOB` | The id of the deputy job this process belongs to. When it is set, the human-terminal check (the integrity floor) passes only while the deputy's terminal marker for this exact job file is present and not expired, so a job cannot use a terminal it found some other way. | unset outside a deputy job. | launch-path (`aida deputy` worker) | process env |
| `AIDA_DEPUTY_SPOOL` | The path of the deputy spool the job came from, where its terminal marker lives. With `AIDA_DEPUTY_JOB` set and this unset or wrong, the floor check fails closed. | unset outside a deputy job. | launch-path (`aida deputy` worker) | process env |
| `AIDA_DEPUTY_REQUESTER` | The session id of whoever submitted the job (`unknown` if the submitter had no session id). For display and attribution only; it grants nothing. | unset outside a deputy job. | launch-path (`aida deputy` worker) | process env |
| `AIDA_DEPUTY_VIA_WRAPPER` | Set by the `aida()` shell function, only for the one command, when it starts `aida deputy`. A bare binary run without it is told to start the deputy from the shell. The worker strips it from every job's environment. | unset. | launch-path (`aida()` shell function) | per-command env |
| `AIDA_DEPUTY_SHELL_JOB` | The id of the script-deputy job (`aida deputy shell`) this process belongs to. A process that carries it cannot submit another script job or start a deputy of either kind. It grants nothing: a script job runs as the operator at their terminal by design. | unset outside a script job. | launch-path (`aida deputy shell` runner) | process env |
| `AIDA_DEPUTY_SHELL_NAME` | The name of the script deputy that runs this job. Display only. | unset outside a script job. | launch-path (`aida deputy shell` runner) | process env |

---

## Storage, cache & paths

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_STORE` | Targets a specific git-canonical store directory instead of walking up from CWD. Strict: a missing/invalid path (not a dir, or no `objects/` subdir) falls through to normal resolution rather than erroring — never breaks a forgotten-export shell. When set-but-unusable it now emits ONE informational stderr notice naming the path + reason + that it fell back (BUG-567 Finding 1); mute with `AIDA_QUIET`. | unset = `None` (normal resolution). | user | process env |
| `AIDA_QUIET` | Suppresses non-essential informational stderr notices (e.g. the `AIDA_STORE` set-but-unusable fall-through notice, and the BUG-568 shared-store-multi-repo "scan covered only the local repo" warning emitted by auto-bump / reconcile-status / linkage / trace-comment scans). Any value other than unset / empty / `0` / `false` enables it. **Presentation-only**: `aida agent new` does NOT propagate this from the launching shell into a spawned agent — see the `AIDA_OUTPUT_FORMAT` row. | unset = notices shown. | user / scripts | process env |
| `AIDA_HOME` | Redirects the global home (`~/.aida`) lookup — used for cross-platform isolation and deterministic test paths. Also relocates the machine-global state files under `~/.aida/`: `node.toml`, `agents.toml`, `presence.toml`, `solo.toml`, `usage.jsonl`, the telemetry logs `auto-complete.jsonl`, `field-study.jsonl` and `rule-violations.jsonl`, the per-clone night-shift switch `shift-local.toml`, and the STORY-769 last-human-input oracle files `~/.aida/turn-clock/<session-id>.toml` (per-session last-prompt stamp; when no home dir resolves at all, these fall back to `$XDG_RUNTIME_DIR/aida-turn-clock/`). | unset = `dirs::home_dir()`. | dev / test | process env |
| `AIDA_STORE_GC_AUTO` | Overrides the `gc.auto` threshold AIDA sets on the orphan-store repo so git auto-repacks the shared object store far sooner than its 6700-loose-object default — a heavy drive bloats loose objects below 6700, which never triggers git's gc yet slows every targeted store commit ~4x (TASK-1033). Set on worktree attach + at sync chokepoints (`aida pull`, `aida db sync`), which also run a best-effort `git gc --auto`. `off`/`disabled`/`none`/`0` disables AIDA's self-maintenance; a positive integer sets that threshold; garbage falls back to the default. Best-effort + idempotent — a config-set failure never breaks the store. | `500`. | user | process env |
| `AIDA_STORE_GC_MIN_AVAILABLE_MIB` | Skip store compaction when Linux `MemAvailable` is below this positive MiB floor. Scheduled skips appear in `.aida/schedule.log`. | `4096` | operator | process env |
| `AIDA_STORE_GC_WINDOW_MIB` | Git pack delta-search window memory per thread, in MiB. Positive values can lower the project limit. | project setting | operator | process env |
| `AIDA_STORE_GC_THREADS` | Git pack worker limit. Positive values can lower the project limit. | project setting | operator | process env |
| `AIDA_CACHE_LOCK_STALE_SECS` | Seconds after which a cache lock is considered stale and can be reclaimed if its owner is dead. | `300`. | user | process env |
| `AIDA_CACHE_LOCK_EXPECTED_SECS` | Expected duration, in seconds, of one cache write, recorded in the cache lock-info as a soft deadline. Diagnostic only: an overrun is reported (lock error note, `aida doctor` finding) but is never used to reclaim a live lock. | `120`. | user | process env |
| `AIDA_STORE_LOCK_TIMEOUT_SECS` | Seconds a write waits for the requirements store's write lock (`.aida/store-write.lock` in the store) before giving up with an error. Every store write holds this lock, so another AIDA command writing the store at the same moment makes this one wait. | `120`. | user | process env |
| `AIDA_STORE_LOCK_WARN_SECS` | Warn on stderr after releasing an outermost requirements-store write lock held longer than this many seconds. | `10`. | user | process env |
| `AIDA_STORE_LOCK_TRACE` | Set to `1` to emit a hold duration and command label on stderr for each outermost requirements-store write lock release. | Unset. | user | process env |
| `AIDA_CACHE_RETRY_COUNT` | Number of retry attempts for cache operations. | `8` (length of the default backoff schedule). `0` disables retries. | user / test | process env |
| `AIDA_CACHE_RETRY_MS` | Comma-separated millisecond backoff delays for cache retries. | `100,200,400,800,1600,3200,6400,12800`. | user / test | process env |
| `AIDA_HISTORY_CACHE` | Switches the rebuildable history index behind `aida history` and the MCP `history` tool on or off. Off means every query reads the store's git log directly; answers are the same, only slower. When off, the human fallback footer is not shown and MCP reports `source: git-walk`. | enabled. `0`/`false`/`off`/`no` disables it. | user / test | process env |
| `AIDA_HISTORY_INDEX_BUDGET_MS` | Milliseconds of inline indexing one history query may spend catching the history index up before it answers (or falls back to reading git directly). `aida cache rebuild --history` ignores it. | `1500`. | user | process env |
| `AIDA_DOCTOR_COMPLETED_SINCE` | Ref/date that exempts legacy history from `aida doctor completed-without-commit`. | unset = built-in recent cutoff. | user | process env |
| `AIDA_EVENTS_DISABLE` | Kill switch for the drain event stream: when truthy (anything but empty/`0`/`false`/`no`/`off`), `events::emit` is a no-op and nothing is appended to any project's `.aida/events.jsonl`. Exists for TEST HARNESSES (BUG-770) — an integration test spawns the real binary in a child process, where an in-process seam can't reach and `cfg!(test)` is false, so exporting this once around the test run guarantees no test at any nesting depth can append synthetic events to a developer's real supervision stream. Do not set it for a real drain: a watcher (`aida watch`, `event_wait`) would then never wake. | unset (stream enabled). | test | process env |
| `AIDA_EVENTS_MAX_BYTES` | Size cap (bytes) above which the drain event stream `.aida/events.jsonl` is rotated. Checked at each `run-started` boundary (never mid-phase): when the live file exceeds the cap it is renamed to `.aida/events.jsonl.1` (one generation kept) and the next event recreates a fresh stream, so cumulative growth across many drains is bounded at ~2× the cap. Offset-tracking consumers reopen by path and reset to offset 0 on the shrink, so a rotation never drops a live actionable event. | `5242880` (5 MiB). Garbage/absent falls back to the default. | user / test | process env |
| `AIDA_TRUST_PID_NAMESPACE` | Trusts the live-process check on worktree removal when AIDA runs in its own pid namespace (a dev container, Codespace, CI `container:` job). There, processes outside the namespace are invisible, so by default the check is unverified and every automatic cleanup (warm-pool reuse, `session gc`, `session reap`, doctor heals, stale-lease release) keeps the tree. Set it only when nothing outside the namespace uses these worktrees. It does not trust a `/proc` in which AIDA cannot see itself. | unset (unverified scans keep the tree). Opt-in: `1`/`true`/`yes`. | user | process env |

---

## Git, fetch, forge & tokens

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_GITHUB_TOKEN` | GitHub PAT for API access. | unset = `None` (errors when a token is required). | user / launch-path | process env |
| `AIDA_GITLAB_TOKEN` | GitLab PAT; checked first by the GitLab tracker integration. When AIDA creates a missing GitLab project (`aida init --gitlab`, `aida remote mirror`) or probes a GitLab release, a `glab auth login` token for the target host wins, and this variable (then `GITLAB_TOKEN`) is only the fallback (project creation says so) because it names no host. <!-- trace:BUG-1972 \| ai:claude --> | unset = `None`. | user | process env |
| `AIDA_JIRA_TOKEN` | Jira API token. Cascade: `AIDA_JIRA_TOKEN` → `JIRA_API_KEY` → `JIRA_API_TOKEN`. | unset = `None`. | user | process env |
| `AIDA_PUSH_DEFAULT` | Default scope for `aida push` when neither `--code-only` nor `--store-only` is given. | unset = both legs. Values: `code`/`code-only` or `store`/`store-only`. | user | process env |
| `AIDA_PUSH_QUIET` | Suppress the non-blocking "N uncommitted change(s) not included in this push" notice (same effect as `aida push --no-notice`). **Presentation-only**: `aida agent new` does NOT propagate this from the launching shell into a spawned agent — see the `AIDA_OUTPUT_FORMAT` row. | unset = notice shown when the code tree is dirty. Truthy values suppress; `0`/`false`/`no`/empty do not. | user | process env |
| `AIDA_BG_FETCH` | Enables the background store fetcher. | enabled. Opt-out with `false`/`0`/`no`/`off`. | user / test | process env |
| `AIDA_BG_FETCH_INTERVAL_SECS` | Skip a background fetch if the last attempt was within this window (seconds). | `300`. | user / test | process env |
| `AIDA_FETCH_FRESHNESS_SECS` | Staleness threshold (seconds) for rendering `cache:fresh\|behind` in status. | `300`. | user / test | process env |
| `AIDA_SCHEDULE_CHILD` | Set to `1` on every `aida` subprocess the scheduler (`aida schedule tick` / `run`) spawns for a substrate job, so a scheduled child can be told apart from an interactive invocation (e.g. to stay quiet / skip prompts). Read-only marker; never set it by hand. | unset. | launch-path (`aida schedule`) | process env |
| `AIDA_SCHEDULE_INVOKER` | Set on the `schedule tick` invocation itself (not on jobs it spawns — see `AIDA_SCHEDULE_CHILD` above) to tag which driver is calling it: `cron` on the line `aida schedule install-cron` generates, `systemd` in the unit `aida schedule install-systemd` writes. Recorded as `schedule_source` in local usage telemetry (`~/.aida/usage.jsonl`) so a config error is traceable to its driver. The per-turn hook doesn't need it — its own `--hook` flag is already self-identifying; unset with no `--hook` reads back as `manual`. Read-only marker; never set it by hand. <!-- trace:BUG-1600 | ai:claude --> | unset. | launch-path (`aida schedule install-cron` / `install-systemd` / `aida init`) | process env |
| `AIDA_SERVER` | Remote gRPC server address for distributed mode. Overrides the `--server` flag when the flag is absent. | unset = `None`. Values: `host:port` or `grpc://host:port`. | user | process env |
| `AIDA_MCP_PROFILE` | MCP tool access tier. Resolution: CLI flag → env → config → default. | `full`. Values: `read-only` / `core` / `full`. | user | process env |
| `AIDA_GH_VERIFY_RETRIES` | Retry count for GitHub PR-verification during pull/merge. | `3`. | user | process env |
| `AIDA_SKIP_XPLAT_CHECK` | Ignored (kept for compatibility): releases are Linux-only and `scripts/release.sh` has no cross-platform gate. | no effect. | launch-path (`aida release --dev`) / user | process env |
| `AIDA_SKIP_DOCS_CHECK` | Skips the release-time documentation gate (`scripts/docs-gate.sh`) in `scripts/release.sh` — the CHANGELOG-currency + plan-ref check that runs before the tag. | unset = gate enforced. Opt-in (truthy). | user | process env |
| `AIDA_BIN` | Overrides the `aida` invocation used by `scripts/docs-gate.sh` (tests point it at a prebuilt binary). Space-separated words are honoured. | unset = `cargo run -q -p aida-cli --`. | test | process env |
| `AIDA_DEBUG_GH` | Traces `gh` binary resolution to stderr (every candidate tried + why rejected). | unset = off. Any non-empty value except `0` enables. | dev | process env |
| `AIDA_DEBUG_GLAB` | Traces `glab` (GitLab CLI) binary resolution to stderr — the GitLab sibling of `AIDA_DEBUG_GH`. | unset = off. Any non-empty value except `0` enables. | dev | process env |
| `AIDA_DEBUG_AUTOBUMP` | Traces the auto-bump decision logic during pull (commit counts, SHAs, scan range). | unset = off. Any non-empty value except `0` enables. | dev | process env |
| `AIDA_INIT_COMMIT_SCAFFOLD` | Whether `aida init` commits the files it writes. `aida init --commit` always commits. | unset = never commit without a TTY; at a TTY, ask (default no). Values: `1`/`true`/`yes`/`on` to commit, `0`/`false`/`no`/`off` to never. | user / launch-path | process env |
| `AIDA_ADD_NO_REMOTE_SYNC` | Makes `aida add`'s pre/post id-allocation store sync purely local — skips the `ls-remote` probe, `pull --rebase`, and `push`. The local duplicate-id check still runs; the new id publishes on the next online `aida add` / `aida db sync --push`. For fully-offline or solo-clone workflows. | unset = remote sync attempted (with offline fallback). Opt-in (truthy: `1`/`true`/`yes`/`on`). | user | process env |

---

## Display & terminal

How AIDA renders glyphs to the terminal. The glyph profile is a per-machine /
per-terminal property (some terminals — e.g. Windows ConEmu — can't render all
the emoji defaults), so it is settable per-shell via the env var or
persistently via config. Opt-in by design: the default is UNICODE, so output is
unchanged unless you choose `ascii`. Nothing auto-downgrades.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_EDITOR` | Which editor `aida edit <spec>` (with no field flags, at a TTY) opens on the git-commit-style markdown buffer of the spec's title + description. First tier of the resolution cascade: `AIDA_EDITOR` → `VISUAL` → `EDITOR` → platform default (`vi` on unix, `notepad` on Windows). Multi-word values (`code --wait`) work — the editor is launched through the platform shell, like git. | unset = fall through to `VISUAL` / `EDITOR` / platform default. | user | process env |
| `AIDA_GLYPHS` | Selects the glyph rendering profile. Values: `unicode` (emoji/unicode, the default) or `ascii` (curated ASCII fallbacks). Highest-priority tier of the selector: env > project `.aida/config.toml` `[ui] glyphs` > user `~/.aida/config.toml` `[ui] glyphs` > default `unicode`. **Presentation-only**: `aida agent new` does NOT propagate this from the launching shell into a spawned agent — see the `AIDA_OUTPUT_FORMAT` row. | `unicode`. | user | process env |
| `AIDA_MARKDOWN` | Set to `raw` to print markdown source in human output instead of rendering it for the terminal. `aida show` renders the description and comments (styled headings and emphasis, indented lists and code blocks, tables drawn as aligned boxes fitted to the terminal width) only in human output at an interactive terminal; this is the env spelling of `aida show --raw`. Piped, TOON and JSON output are always the source, whatever this is set to. Other values are ignored. | unset = render at a terminal. | user | process env |
| `AIDA_AGENT_OUTPUT` | Forces AGENT-MODE output for the agent-ergonomics surfaces (TASK-970): bare `aida` routes to the `aida status` snapshot + top queued (not the agent picker a human gets at a terminal inside an AIDA project, nor the getting-started menu shown elsewhere — TASK-1472), and bare `aida list` applies a default 100-row cap (configurable: `AIDA_LIST_LIMIT` / `[list] agent_limit`, STORY-1644) with a `count: N of M` header naming what was cut and how to widen. **TASK-964**: in agent mode `aida list` / `show` / `queue list` / `status` also render as token-efficient **TOON** (a compact `name[N]{fields}:` tabular encoding + `key: value` scalars) with a minimal default schema instead of the emoji/table or verbose JSON — `aida list --fields a,b,c` widens the columns; `aida show --full`/`-v` un-truncates the description. Agent mode is normally auto-detected (non-TTY stdout = agent); this env var forces it. Truthy (`1`/`true`/`yes`/`on`) forces agent mode even at a TTY; falsey (`0`/`false`/`no`/`off`/empty) forces the human path even when piped. Does NOT change `--short`/`--json`/`--tree` shapes, and an explicit `--limit`/`--all` always overrides. **Presentation-only** (TASK-1482): `aida agent new` does NOT propagate this from the launching shell into a spawned agent — the child decides its own agent-mode-vs-human posture from its own stdout, same as any other `aida` invocation. Explicit opt-in: `[agents] inherit_env = ["AIDA_AGENT_OUTPUT"]` in `agents.toml` (project overrides user-global, same precedence as `[agents] bypass`/`contained`). `new --no-exec` / `--show-context` both print a `presentation_env` line naming what was stripped vs. kept. | unset = auto (non-TTY stdout → agent mode). | user / agent launcher | process env |
| `AIDA_OUTPUT_FORMAT` | **Pins the output format** so a captured/piped `aida` invocation gets the format it expects instead of silently switching. Because agent mode is auto-detected from whether stdout is a TTY, `$(aida list ...)` command substitution and `aida list \| grep …` pipes otherwise emit TOON where an interactive run showed the human table — which broke real user scripts (BUG-707). Values: `human` (alias `table`) = the human table/emoji output; `toon` (alias `agent`) = the compact agent TOON output; `json` = the machine-JSON projection where the command supports it (`list`/`search`/`status`). Honored uniformly by every render path. The global `--format <human\|toon\|json>` flag is the per-invocation equivalent and **wins over this env var**; both win over `AIDA_AGENT_OUTPUT` and the TTY default. When output auto-switches to TOON with neither a pin nor `AIDA_AGENT_OUTPUT` set, a one-time stderr hint points here (STDERR only, so piped STDOUT stays clean). The hint appears only while stderr is still a terminal — a fully captured run (cron, CI, MCP, `2>&1`) gets no hint — and is remembered under the project's `.aida/` (or `~/.aida/` outside a project) so it never repeats. **Presentation-only** (TASK-1482): `aida agent new` strips this (and `AIDA_AGENT_OUTPUT`/`AIDA_GLYPHS`/`AIDA_QUIET`/`AIDA_PUSH_QUIET`) from the spawned agent's environment by default — a captured/piped *launching* shell must not force the *child's* renderer. Same `[agents] inherit_env` opt-in as `AIDA_AGENT_OUTPUT`. | unset = auto (human at a TTY, TOON when piped/captured). | user / script author | process env |
| `AIDA_LIST_LIMIT` | Agent-mode row cap for a bare `aida list` (STORY-1644). `0` = unbounded. Beats `[list] agent_limit` in `.aida/config.toml`; an explicit `--limit` / `--all` beats this. When the cap cuts rows the header says so: `count: 100 of 142 open — showing first 100 by id; newest hidden: --sort modified, or --limit 0`. Non-integer values are ignored. | `100`. | user / agent launcher | process env |
| `AIDA_HISTORY_LIMIT` | Default row count for `aida history` (STORY-1644). Beats `[history] limit` in `.aida/config.toml`; an explicit `--limit` / `-n` beats this. Zero or non-integer values are ignored. | `20`. | user | process env |

**Config equivalent — `[ui] glyphs`:** set `glyphs = "ascii"` under a `[ui]`
table in `.aida/config.toml` (project) or `~/.aida/config.toml` (user-global)
to persist the profile without an env var. `AIDA_GLYPHS` overrides both; project
overrides user.

> **Phase-1 scope (STORY-628 / EPIC-45):** only glyphs migrated to the central
> registry honor the profile today (the status glyphs in `aida list` / `aida
> show` etc.); the long tail of raw glyph literals still prints unicode until
> the phase-3 migration (TASK-835).

---

## Telemetry & exit timing

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_TELEMETRY` | Kill-switch for local usage telemetry (`~/.aida/usage.jsonl`). | enabled. Opt-out with `0`/`false`/`no`/`off`. | user | process env |
| `AIDA_FIELD_STUDY` | Opt-IN switch for the SPIKE-67 observe-only rule-adherence field study. Gates both the retrospective git-log sensor (`~/.aida/field-study.jsonl`, written by `aida field-study scan`) and the live drain-path stated-rule-violation logger (`~/.aida/rule-violations.jsonl`, written during real `aida queue work --auto-complete` drains; query with `aida field-study violations`). | OFF. Opt-in with `1`/`true`/`yes`/`on` (or `[field_study] enabled = true`). Forced off when `AIDA_TELEMETRY=0`. | user | process env |
| `AIDA_PERF_GATE_ALL_BINARIES` | Turns OFF the `doctor check performance` binary-lineage scope (BUG-1572), restoring the pre-fix behaviour where every `aida` binary that appended to the machine-global `~/.aida/usage.jsonl` counts toward the gate's denominator. Scoped ON by default inside a git repo: only calls served by a binary whose `binary_sha` is an ancestor of the current HEAD are judged, so one worktree lane on a stale or deliberately-regressed build cannot hold main's gate red. A sha git cannot place (absent, short, purged, or from another project) is COUNTED, never dropped. | scope ON. Opt out with `1`/`true`/`yes`/`on`. Also inert when HEAD cannot be resolved (not a git repo, git unavailable), where the gate runs unscoped. | user / CI | process env |
| `AIDA_EXIT_GRACE_MS` | Grace window between SIGTERM and SIGKILL during an orchestrated exit. | `2000`. | launch-path / ops | process env |
| `AIDA_EXIT_POLL_MS` | Poll interval for the sentinel-file/child-process check during graceful exit. | `100` (min 1). | launch-path / ops | process env |
| `AIDA_WAIT_DELAY_MS` | `WaitDelay` backstop: upper bound on the post-exit wait for a reaped drain child, so a descendant holding the stdout/stderr pipe open cannot wedge the orchestrator. | `10000` (min 1). | launch-path / ops | process env |

---

## Advisor intake

Set by the `aida intake` launcher when it spawns a cold-boot advisor. The
launcher reads the `[intake]` config section and exports the resolved policy to
the advisor subprocess; you tune the policy via config or the `aida intake`
flags rather than these vars directly.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_INTAKE_CANDIDATES` | CSV of requirement IDs the advisor may act on (the bounded fence). | required when launched (no default). | launch-path | process env |
| `AIDA_INTAKE_APPLY` | Whether the advisor executes decisions or proposes only. | `0` = propose-only. `1` = execute. | launch-path | process env |
| `AIDA_INTAKE_DISPOSITION_BIAS` | Worth-doing posture for the cold-boot advisor. | `approve-eligible`. Also: `park-aligned`, `park-conservative`. | launch-path | process env |
| `AIDA_INTAKE_DO_NOT_APPROVE_CLASSES` | Requirement types the advisor can never approve. | `vision,epic,principle,constraint,decision,term`. | launch-path | process env |
| `AIDA_INTAKE_MAX_APPROVALS` | Cap on approvals per run. | unset = no cap. | launch-path | process env |
| `AIDA_INTAKE_ON_APPLY` | Action after approve. | `queue`. Also: `stop`, `drain`. | launch-path | process env |
| `AIDA_INTAKE_RISK` | Risk ceiling for approvable specs. | passed from config. | launch-path | process env |

---

## Advisor autopilot config knobs (`[autopilot]`, not env vars)

<!-- trace:TASK-1021 trace:TASK-0429 -->

Advisor **autopilot** is configured under `[autopilot]` in `.aida/config.toml` —
there are no `AIDA_*` env vars for it. Autopilot is not a second disposition
engine: it is a bounded-authority envelope wrapped around the same grooming pass
`[intake]` (above) fences. For each disposition the cold-boot advisor proposes,
a four-gate evaluation returns one of **execute** (auto-run it), **hold**
(propose only — a human reviews), or **escalate** (park it with a recorded
reason). The knobs below set gate 2 only: the per-action-class authority.

Each key takes one of three values — `auto`, `propose`, `never`. An unknown key
or an unknown value is **ignored**, leaving that action at its default rather
than guessing. Reversible, low-blast actions default to `auto`; the two
irreversible dispositions (`approve`, `reject`) default to `propose`.

| Knob | What it does | Default |
|---|---|---|
| `[autopilot] approve` | Move a draft to Approved. | `propose` |
| `[autopilot] reject` | Reject a draft / spec. | `propose` |
| `[autopilot] dedupe` | Declare a duplicate — the `auto` half is *link-only* (adds a `duplicate-of:<ID>` tag + comment); the destructive "reject the duplicate" half is governed by `reject`. | `auto` |
| `[autopilot] tag` | Add a tag (reversible, informational). | `auto` |
| `[autopilot] queue` | Move an already-Approved spec onto a role queue. | `auto` |
| `[autopilot] park` | Park a spec (NeedsAttention / the deferred shelf). | `auto` |
| `[autopilot] route` | Route to an **existing** role queue. Never creates a routing target and never routes to a human's keystone queue. | `auto` |
| `[autopilot] comment` | Add an informational comment. | `auto` |
| `[autopilot] ask` | Escalate-when-uncertain. A first-class recorded action (a `needs-human` finding + spec comment), not a silent no-op — which is why it defaults to `auto`. | `auto` |

**The map is a ceiling, not a blanket grant.** Three bounds sit outside the
authority map and cannot be widened by any value above:

- **Gate 1 — the candidate fence.** Which specs are touchable at all is owned by
  `[intake]` (`do_not_approve_classes`, the keystone classifier, `--risk`).
  `approve = "auto"` still cannot touch a fenced spec.
- **Gate 3 — grounding.** A decision resting on a preference that exists only in
  the operator's head, or on in-flight context a cold boot cannot reconstruct,
  always escalates. Not overridable.
- **Gate 4 — the risk ceiling.** Fixed at **medium** (admits low + medium);
  high-risk and unknown-blast-radius decisions always escalate. Not configurable
  yet.

**Context tightens, never widens.** The effective envelope is the configured one
composed with the runtime context, demote-only:

- `AIDA_HEADLESS=1` demotes every `propose` to `never` (nobody is present to be
  asked, so the would-be hold becomes a recorded escalation) and forces the
  grounding gate on.
- An active solo posture on keystone work demotes every action to `never`.

So the worst-case composition bug is over-conservatism (a held action), never an
un-gated execute.

**What honors the envelope today.** `aida autopilot inspect` — a read-only
dry-run of what autopilot *would* decide over the current groom candidates,
appended to a local audit log (`aida autopilot audit`) that supports one-command
reversal (`aida autopilot challenge`) — and the Draft approve-gate on
`aida zen <spec>`. There is deliberately **no** `groom --autopilot` execution
path: granting real approve/reject/queue authority over the grooming pass is
keystone autonomy that is still held back. Widening a key below therefore
changes those two surfaces and nothing else.

`aida init` scaffolds this whole section, commented out, into a new project's
`.aida/config.toml`.

---

## AI provider & models (`aida-server`)

Read by `aida-server`'s LLM layer (chat, evaluate). Defaults target the latest
Claude models; set these only when pointing at a proxy or a non-default model.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_AI_PROVIDER` | LLM provider selection. | `anthropic`. Also: `openai`/`codex`/`gpt`. | ops / dev | process env |
| `AIDA_CHAT_MODEL` | Model ID for chat operations. | provider-dependent (Anthropic: `claude-sonnet-4-6`). | ops | process env |
| `AIDA_EVAL_MODEL` | Model ID for evaluation operations. | provider-dependent. | ops | process env |
| `AIDA_ANTHROPIC_BASE_URL` | Anthropic API base URL. | `https://api.anthropic.com`. | ops / dev | process env |
| `AIDA_OPENAI_BASE_URL` | OpenAI API base URL. | `https://api.openai.com`. | ops / dev | process env |
| `AIDA_INTENT_MODEL` | Fallback model label stamped on a generated `aida intent` comprehension when the `/aida-intent` skill's sidecar omits its own model id. | `claude`. | dev | process env |

---

## Advisory evaluator: TypeSafe AI (Jev)

<!-- trace:TASK-1470 -->

Some commands can ask TypeSafe AI's Jev evaluator for an advisory score. **Any
Jev call is network egress to `https://api.typesafe.ai/v1/systemone`** (or to
`AIDA_JEV_ENDPOINT` when set): the request carries the spec text being judged
and the API key as a bearer token. With no key configured, nothing is sent and
each command falls back to its offline path.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_JEV_API_KEY` | Opt-in key for the Jev evaluator. For `aida explain` this is the **only** switch: when it is unset or blank, `aida explain` prints a one-line note, runs the offline mechanical audit, and makes no network call. If a remote audit fails, the result is recorded as the offline audit with an "unavailable" finding, never as a pass. The unprefixed `JEV_API_KEY` is **not** read. | unset (offline) | user | process env |
| `TYPESAFE_API_KEY` | Fallback key read by the contradiction sweep (`aida doctor --contradictions`) and the review-verdict evaluator, which also look in `~/.env` for either key. Not read by `aida explain`. | unset | user | process env / `~/.env` |
| `AIDA_JEV_ENDPOINT` | Override the Jev endpoint URL. | `https://api.typesafe.ai/v1/systemone` | ops / dev | process env |
| `AIDA_JEV_MODEL` | Override the Jev model id. | `jev-1.13.0` | ops / dev | process env |

`aida wiki` makes no network calls: its pages load a copy of mermaid that
ships inside the `aida` binary, and `aida wiki serve` binds `127.0.0.1` only.

---

## Web server: auth & sessions (`aida-server`)

Read by `aida-server`'s web-auth layer. All optional — the server runs
unauthenticated with in-memory sessions by default.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_WEB_AUTH_MODE` | Web-UI authentication method. | `none`. Also: `pin`, `oidc`, `both`. | ops | process env |
| `AIDA_WEB_DEFAULT_ROLE` | Role for authenticated users not in a role list. | `editor`. Also: `admin`, `viewer`. | ops | process env |
| `AIDA_WEB_ADMIN_USERS` | CSV of handles granted admin. | empty. | ops | process env |
| `AIDA_WEB_EDITOR_USERS` | CSV of handles granted editor. | empty. | ops | process env |
| `AIDA_WEB_VIEWER_USERS` | CSV of handles granted viewer. | empty. | ops | process env |
| `AIDA_WEB_SESSION_STORE` | Session-storage backend. | `memory`. Also: `sqlite`/`persistent`. | ops | process env |
| `AIDA_WEB_SESSION_SQLITE_PATH` | SQLite session DB path (when store = `sqlite`). | `/tmp/aida-web-sessions.sqlite3`. | ops | process env |
| `AIDA_WEB_SESSION_TTL_HOURS` | Session expiry (hours). | `24` (min 1). | ops | process env |
| `AIDA_SERVER_API_KEY` | API key protecting general server endpoints. | unset = no auth required. | ops | process env |
| `AIDA_ADMIN_API_KEY` | API key protecting admin-only endpoints. | unset = falls back to `AIDA_SERVER_API_KEY`. | ops | process env |
| `AIDA_DATABASE_URL` | Database URL/path for single-project/legacy server mode. | unset = `determine_requirements_path(None)`. | ops / launch-path | process env |
| `AIDA_DEV_MODE` | Enables the server's admin/rebuild endpoints. | unset = disabled. Set `1`/`true`. | dev | process env |

### OIDC (`AIDA_WEB_AUTH_MODE=oidc`)

Required to enable OIDC: `AIDA_OIDC_CLIENT_ID` and `AIDA_OIDC_REDIRECT_URL`. The
auth/token/userinfo endpoints are derived from `AIDA_OIDC_ISSUER_URL` if not set
explicitly.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_OIDC_CLIENT_ID` | OAuth client ID (required for OIDC). | unset = OIDC disabled. | ops | process env |
| `AIDA_OIDC_REDIRECT_URL` | OAuth callback URI (required for OIDC). | unset = OIDC disabled. | ops | process env |
| `AIDA_OIDC_CLIENT_SECRET` | OAuth client secret for token exchange. | unset = secret-less flow. | ops | process env |
| `AIDA_OIDC_ISSUER_URL` | Discovery endpoint; derives the URLs below. | unset. | ops | process env |
| `AIDA_OIDC_AUTH_URL` | Authorization endpoint. | derived from issuer (`…/protocol/openid-connect/auth`). | ops | process env |
| `AIDA_OIDC_TOKEN_URL` | Token endpoint. | derived from issuer (`…/token`). | ops | process env |
| `AIDA_OIDC_USERINFO_URL` | Userinfo endpoint. | derived from issuer (`…/userinfo`). | ops | process env |
| `AIDA_OIDC_SCOPES` | Space-separated scopes requested. | `openid profile email`. | ops | process env |

---

## Dev shell & build

### `aida dev` shell helpers

Set and read by the `aida dev activate` / `deactivate` shell helpers (see the
"AIDA-developer workflow" section of `CLAUDE.md`). You install the hooks once
with `aida dev shell-init --install`; the rest is automatic.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_DEV_REPO` | Absolute path to the AIDA repo root — lets `aida dev activate` work from any directory. | unset (or `--repo`). | dev (baked into shell-init) | shell session |
| `AIDA_DEV_ACTIVE` | Marker that dev activation is live. | `1` when active. | launch-path (`aida dev activate`) | process env |
| `AIDA_DEV_BIN` | Directory of the active dev `aida` binary. | set by activate. | launch-path | process env |
| `AIDA_DEV_PROFILE` | Active cargo profile (`debug`/`release`). | set by activate. | launch-path | process env |
| `AIDA_DEV_PROFILE_PIN` | Sticky profile override across re-activations (`debug`/`release`/`auto`; `auto` = freshest-wins opt-in). | unset = release default. | launch-path (`--debug`/`--release`/`--auto`) | shell session |
| `AIDA_DEV_ACTIVATE_REEXEC` | Internal re-exec guard: when the first `aida dev activate` of a fresh shell runs the installed binary (PATH not yet prepended), it delegates to the repo's own freshest built binary so activation semantics are always the in-repo binary's; this var marks the delegated child so it never delegates again. | unset. | `aida dev activate` (on the delegated child only) | child process env |
| `AIDA_DEV_LIVE_DIR` | Live directory `aida dev build` promotes into and `aida dev rollback` swaps within (previous pair in `prev/`). | `~/.local/share/aida/live`. | dev / tests | process env |
| `AIDA_AUTOBUILD_LOG` | Path of the autobuild cron's log (`scripts/aida-autobuild.sh`); `aida doctor --lane-host` and the stale-binary refusal read its trailing `skip:` lines to say why the autobuild is not promoting. Read only. | `~/.aida/autobuild.log`. | dev (cron) | process env |
| `AIDA_AUTOBUILD_MIN_FREE_GB` | Available memory in whole GiB required by the autobuild cron (`scripts/aida-autobuild.sh`). Accepts decimal digits for 0 to 9999, with leading zeros allowed. It waits up to about ten minutes, then logs a `skip:` line and leaves the build to the next run. | `0` (no check), also when unset or empty. | dev (cron) | process env |
| `AIDA_DEV_LINK_DIR` | Where `aida dev build --install-links` puts the `aida` / `aida-server` links to the live directory. | `~/.local/bin`. | dev / tests | process env |
| `AIDA_DEV_PREV_PATH` | Saved `PATH` for restore on deactivate. | set by activate. | launch-path (shell code) | process env |
| `AIDA_DEV_PS1_PREFIX` | The PS1 prefix activate splices in (stripped exactly on deactivate). | set by activate. | launch-path (shell code) | process env |
| `AIDA_WT_PS1_PREFIX` | The ambient `(wt:<FOCUS>) ` PS1 segment `aida worktree enter` splices in so a shell inside a scoped worktree is always visibly marked. Stripped + unset by `aida worktree exit`, which keys on this (and `AIDA_SESSION_ID`) rather than on cwd — a shell that carries the marker can clear it from anywhere. | set by worktree enter. | launch-path (shell code emitted by `worktree enter`/`exit`) | process env |
| `AIDA_WT_LEASE_FILE` | Path to the session lease file backing the `(wt:)` marker. The shell wrapper's prompt hook tests it once per prompt: when the file is gone (the session was ended from another shell) the marker is dangling, so the hook strips it and clears the carried session env instead of rendering a live-looking marker. | set by worktree enter when a session lease backs the worktree; explicitly unset otherwise. | launch-path (shell code emitted by `worktree enter`/`exit`) | process env |
| `AIDA_SHELL_WRAPPER` | Signals the `aida dev` shell wrapper is active — gates bare vs `eval`-wrapped auto-eval hints. Comma-separated list of the auto-evaled verb groups plus protocol/prompt-hook capabilities (`role,session,dev,worktree,worktree-exit,worktree-stale,eval-block,init-cd-file,zsh-localopts,deputy`); the binary probes it per-capability to warn when an older installed wrapper can't eval a newer verb (or lacks the stale-marker self-heal). **`eval-block` is the protocol negotiation for the dedicated eval channel**: when advertised, the binary wraps shell payloads in `#aida:eval:begin` / `#aida:eval:end` markers and the wrapper evals only that block, so human stdout is never an eval candidate; when absent (older wrapper, or no wrapper at all) the binary emits the legacy bare payload unchanged. **`zsh-localopts` indicates option-scoping safety under zsh** (`setopt localoptions` rather than bare `local -`). | unset = no wrapper. | launch-path (shell wrapper) | process env |

> `AIDA_DEV_PREV_PS1` is a legacy prompt-restore variable, superseded by the
> `AIDA_DEV_PS1_PREFIX` splice semantics; it now only appears in deactivate
> cleanup.

### Build-time stamps (`cargo:rustc-env`)

Injected by `aida-cli/build.rs` at compile time and read with `env!()` — **not**
read from the runtime environment. They power `aida --version` and the agent
registry's build identity.

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_BUILD_GIT_SHA` | Short git SHA at build time. | `unknown` if git unavailable. | build | compile-time |
| `AIDA_BUILD_GIT_STATUS` | Tracked changes shown by `aida dev status`, capped at about 32 KiB. | Empty. | build | compile-time |
| `AIDA_BUILD_GIT_DIRTY` | `1` if tracked files had staged or unstaged changes at build. | `0`. | build | compile-time |
| `AIDA_BUILD_UNIX_TIME` | Build timestamp (Unix epoch seconds). | `0` if unavailable. | build | compile-time |

---

## Test-harness internal

These are read only by unit tests / the test harness. They are **not** product
knobs and are listed for completeness so a grep of `AIDA_*` has no unexplained
hits.

| Variable | Purpose |
| --- | --- |
| `AIDA_TEST_HOME` | Overrides the home dir in `#[cfg(test)]` advisor/session isolation. |
| `AIDA_REQUIRE_BWRAP_LIVE` | **CI / test-only.** When set, forces the bubblewrap live-confinement test (`bwrap_write_confinement_live_or_fail_closed`) to take the *live* arm — it must successfully create an unprivileged user namespace, otherwise the test fails rather than skipping. CI sets `AIDA_REQUIRE_BWRAP_LIVE=1` so a host that silently lost userns support can't make the confinement test pass by being skipped. Not a product knob; never set it on a normal machine. Opt-in (presence-checked, any value). Read at `aida-cli/src/session.rs`. |
| `AIDA_TEST_GH_BINARY` | Injects a mock `gh` binary path in tests. |
| `AIDA_TEST_GLAB_BINARY` | Injects a mock `glab` binary path in tests — the GitLab sibling of `AIDA_TEST_GH_BINARY`. |
| `AIDA_TEST_GUARD_NESTED` / `_RESET` / `_RESTORE` / `_UNSET` | `EnvVarGuard` unit-test fixtures. |
| `AIDA_TEST_TASK_63_APPLIED` | Fixture for the `apply_session_env_to_process` test. |
| `AIDA_TEST_NOTICE_DEADLINE_MS` | Test-only override for `aida awaiting --notice`'s fail-open watchdog (BUG-1239). A positive value sets the deadline in milliseconds; `0` disables the watchdog so lifecycle/content tests can wait for command completion without racing scheduler or filesystem load (BUG-1567). Production callers leave it unset and use the 750 ms product deadline. Read at `aida-cli-lib/src/lib.rs`. trace:TASK-1274 trace:BUG-1567 |
| `AIDA_TEST_CACHE_LOCK_WAIT_MS` | Test-only cap, in milliseconds, on how long a corrupt-cache auto-heal (2 s) or `aida cache rebuild` (10 s) waits for the cache refresh lock before refusing. It can only shorten those bounds. Binary-driving tests that hold the lock for the whole wait set it so the refusal arrives without the full production wait (TASK-1959). Read at `aida-core/src/db/cache_refresh.rs`. trace:TASK-1959 |
| `AIDA_TEST_UNSHIPPED_SCAN_BUDGET_MS` | Test-only override for the wall-clock budget `collect_unshipped_work_items_bounded` (and the `gh` probe it drives) may spend probing candidate branches for `aida awaiting --json` / `aida status --full` (BUG-1288). Production callers leave it unset and use the 2000 ms product budget. Read at `aida-cli-lib/src/lib.rs`. trace:BUG-1288 |

---

## Shell-script & git-hook knobs

Not read by the `aida` binary — these are honoured by the bundled shell scripts
(`scripts/`) and the scaffolded git hooks (`aida-core/templates/hooks/`). They
use shell `${VAR:-default}` defaulting.

### Commit-message hook (`aida-commit-msg`)

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_REQUIRE_REQ_FOR_FEAT` | Require a `(REQ-ID)` on `feat`/`fix` commits. | `true`. | user | process env |
| `AIDA_REQUIRE_AI_TAG` | Require an `[AI:tool]` tag when the commit has `trace:` comments. | `true`. | user | process env |

(`AIDA_COMMIT_STRICT`, documented above, is read by the same hook.)

### Drain loop (`scripts/drain-loop.sh`, `aida-drain-loop.service`)

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_DRAIN_CHUNK` | Items per drain pass (`nextN`). | `10`. | user | process env |
| `AIDA_DRAIN_IDLE` | Sleep seconds when the queue is dry. | `300`. | user | process env |
| `AIDA_DRAIN_MAXFAIL` | Shelve-and-continue cap (high = never halt on shelving). | `1000`. | user | process env |
| `AIDA_DRAIN_NOHUMAN` | Headless-mode flag passed to the drain. | `--no-human=both`. | user | process env |

### Release & maintenance scripts

| Variable | What it does | Default | Who sets it | Scope |
| --- | --- | --- | --- | --- |
| `AIDA_RELEASE_YES` | Auto-confirm `scripts/release.sh` prompts (non-TTY/CI). | `0`. | user | process env |
| `AIDA_RELEASE_ARTIFACT_TIMEOUT_SECS` | How long `aida dev release` waits for the release tarballs after the tag push (TASK-1721). | `1800`. | user | process env |
| `AIDA_RELEASE_CHECKS_TIMEOUT_SECS` | How long `scripts/release.sh` waits for the release PR's checks to finish before it stops with the PR open (TASK-1721). | `3600`. | user | process env |
| `AIDA_RELEASE_CHECKS_APPEAR_SECS` | How long `scripts/release.sh` waits for checks to register on a newly opened release PR (TASK-1721). | `300`. | user | process env |
| `AIDA_RELEASE_CHECKS_INTERVAL_SECS` | Poll interval for the release PR's checks in `scripts/release.sh` (TASK-1721). | `10`. | user / test harness | process env |
| `AIDA_RELEASE_LEASE_WAIT_SECS` | How long `scripts/release.sh` waits for the `main` merge-lease before merging the release PR (TASK-1721). | `180`. | user | process env |
| `AIDA_RELEASE_LEASE_TTL_SECS` | TTL that `scripts/release.sh` records on the `main` merge-lease it holds (TASK-1721). | `3600`. | user | process env |
| `AIDA_RELEASE_REMOTE` / `AIDA_RELEASE_BASE` | Remote and base branch the release PR targets in `scripts/release.sh`; for the bare-remote test fixture (TASK-1721). | `origin` / `main`. | test harness | process env |
| `AIDA_RELEASE_TAG_FILE` | File where `scripts/release.sh` writes the tag it pushed; `aida dev release` sets it (TASK-1721). | unset. | aida | process env |
| `AIDA_CACHE_PATH` | Cache DB path used by `scripts/migrate-tag-namespace.sh`. | `.aida/cache.db`. | user | process env |

---

## Sandbox config knobs (`[contained]`, not env vars)

<!-- trace:TASK-867 -->

The OS-level agent sandbox (bubblewrap, the `os_wrap` mechanism) and its
egress/read posture are configured under `[contained]` in `.aida/config.toml`.
The one env var that drives the sandbox directly is **`AIDA_OS_WRAP`** (TASK-876,
below) — a per-host override of the `os_wrap` master switch; the other
bwrap-related variable is `AIDA_REQUIRE_BWRAP_LIVE` (CI/test-only, documented
above).

These knobs default OFF (the OS boundary is strictly opt-in). As of TASK-864 they
apply to **both** the headless drain paths **and** the interactive
`aida agent new claude` launch — when enabled, an interactive session is wrapped
in the same `bwrap` confinement (fail-closed if bwrap is missing / userns is
blocked). `aida config show` renders the resolved `[contained]` posture, and
`aida doctor` reports whether `bwrap` is available on this host.

| Variable | What it does | Default |
|---|---|---|
| `AIDA_OS_WRAP` | **Per-host override of `[contained] os_wrap`** (TASK-876). Takes **precedence** over the config value, so an operator can enable AIDA's bubblewrap sandbox on one machine via `export AIDA_OS_WRAP=1` (e.g. in `.bashrc`) with no change to the tracked `.aida/config.toml` — important because bwrap availability is a per-*machine* property and committing `os_wrap = true` would fail-closed every clone whose host lacks working bwrap (macOS, un-`sysctl`-ed Ubuntu). Accepts `1`/`true`/`yes` (on) and `0`/`false`/`no` (off), case-insensitive; an unrecognized value is ignored and the config value applies. Read at `aida-cli/src/session.rs` (`os_wrap_enabled`). | unset (config value applies) |

| Knob | What it does | Default |
|---|---|---|
| `[contained] os_wrap` | Master switch for AIDA's bubblewrap OS sandbox. When `true`, `claude` launches (headless **and** the interactive `aida agent new` path) are wrapped in `bwrap` with a read-only root and a small read-write set (worktree + `.aida-store` + cargo/npm/`~/.claude` caches). Fail-closed: errors rather than launching unconfined if `bwrap` is missing or unprivileged user namespaces are blocked. Distinct from `enable`. Per-host override: `AIDA_OS_WRAP` (above). | `false` |
| `[contained] read_allowlist` | Strict read-confinement: a list of extra absolute paths bound read-only. When **non-empty**, replaces the broad read-only root with an enumerated set (essential toolchain paths + this allowlist + the worktree) so host secrets outside it are simply absent. Empty = no read confinement. Requires `os_wrap = true`. | `[]` |
| `[contained] allowed_hosts` | Network-egress allowlist injected into the contained `--settings` (`sandbox.network.allowedDomains`). Empty = **no** restriction (full egress), **not** deny-all. Non-empty restricts egress to those hosts (wildcards like `*.crates.io` work). | `[]` |
| `[contained] managed_domains_only` | Hard default-deny egress (block without prompt) for the headless path, delivered via the managed-settings tier inside the bwrap namespace. Requires `os_wrap = true`. | `false` |
| `[contained] enable` (alias of legacy `[agents] contained`) | The **Claude-Code-native** sandbox posture (its own `--settings` bubblewrap + egress proxy). Distinct from `os_wrap`, which is AIDA's *own* OS boundary. | `false` |

**Full reference + the actual mechanism:** the canonical narrative for each knob
lives in [`cli/03-work-autonomy.md`](cli/03-work-autonomy.md) (the per-knob
sections), and the bwrap mechanism itself — what gets bound, fail-closed
behavior, host requirements, current scope — is documented in
[`agents/claude-bubblewrap-sandbox.md`](internal/agents/claude-bubblewrap-sandbox.md).

## Team RBAC config knobs (`[team]`, not env vars)

The team RBAC guardrail (EPIC-47; slice 1 STORY-646, slice 2 STORY-647) is
configured under `[team]` in `.aida/config.toml` — there are no `AIDA_*` env
vars for it. **GUARDRAIL, NOT SECURITY:** the store is a shared git branch, so
anyone with push access can edit any YAML directly; these knobs stop *accidents*,
encode team structure, and leave an audit trail — they are not access control.
`--force` (where the op exposes it) always bypasses, and the bypass is recorded
in git history. `aida config show` renders the resolved `[team]` policy.

| Knob | What it does | Default |
|---|---|---|
| `[team] strict` | When `true`, the roster is authoritative: a NON-rostered user gets least-privilege (default-deny) for gated ops, and refusals are NOT bypassable by setting/unsetting `AIDA_SESSION_ROLE`. When `false`, behavior is exactly slice 1 (roster → env → default fallback). | `false` |
| `[team] protected_tags` | A list of tags marking a spec "protected"; editing or transitioning a spec carrying ANY of these tags requires the `protected_role`. Empty = no protected specs. Case-insensitive, any-match. | `[]` |
| `[team] protected_role` | The role required to edit/transition a protected spec. | `advisor` |
| `[team.permissions] status_transition` | Minimum role to promote a spec into the approved pipeline. | `advisor` |
| `[team.permissions] merge_gate` | Minimum role to run `aida db merge-gate`. | `advisor` |
| `[team.permissions] integrate` | Minimum role to run `aida queue integrate`. | `advisor` |

Starting an autonomous drain (`aida burndown run` / `aida queue work
--auto-complete`) is **not** in the `[team.permissions]` map above — it is
DISPATCH authority (product, advisor, integrator role, or a live
orchestrator), not a team-config-tunable disposition gate. See
`.aida/discipline/substrate-as-bouncer.md`'s "Authority boundaries" section.

Interactive (TTY) sessions and live-orchestrator re-entry hold authority
regardless of role (so a human at a terminal and a drain's own phase children
are never blocked). Per-user roles live in `registry/team.toml` on the
`aida-store` branch; set them with `aida team set-role <user> --role <role>`.

## Not environment variables

A grep for `AIDA_*` also surfaces these — they are **not** environment
variables and AIDA never reads them from the environment:

- `AIDA_BLOCK_BEGIN` / `AIDA_BLOCK_END` / `AIDA_MD_SKILLS_HEADING` — Rust `const`
  string markers used to parse autogenerated blocks in scaffolded markdown.
- `AIDA_TEST_ARGV_OUT` / `AIDA_TEST_ENV_OUT` — vestigial; appear only in test
  cleanup `remove_var` calls, never set or read.
- `AIDA_DEMO_SCRIPT_DIR` / `AIDA_DEMO_SCRIPT_PATH` — internal local variables in
  `scripts/aida-demo.sh`; not exported knobs.

---

*Source of truth: this chapter is derived from the read sites in the AIDA
workspace. If you add a new `AIDA_*` read, add a row here in the same change.*

`AIDA_CONTAINMENT_POSTURE` is a launch-stamped, informational `aida`, `native`,
or `none` value used by the statusline. It grants no containment or authority.
Native means “native sandbox, not AIDA-contained”; native children do not receive
`AIDA_CONTAINED=1`.
<!-- trace:TASK-2631 | ai:codex -->
