# Review process — who reviews, by execution mode

<!-- trace:STORY-2833 | ai:codex -->
A failing ratchet set blocks approval and publication. Run `make check-ratchets`
to reproduce the checked inventory, audit, source, help golden and manual checks.
Resolve the failure before approving; a green targeted behavioral test does not
replace this gate. Train admission still requires FULL at the approved head.

<!-- trace:STORY-553 trace:STORY-587 trace:STORY-522 trace:STORY-569 | ai:claude -->

The default review path requires **a different entity than the one that
wrote the change**. Implementing agents cannot approve their own work; a verified
human may explicitly opt into the audited solo-human exception described below. What *does* change — by execution
mode — is *who* that reviewer is, how deliberate the review is, and how much of
it a human sees. This doc maps the review topology across the three modes you'll
actually use, and when to pick each.

The rule for implementing agents:

> **An implementing agent never approves its own work.** Self-review is worthless — an
> agent that just wrote the code is the worst-placed entity to find its flaws.
> This is why agents open PRs but never self-merge.

## The three modes

### 1. Manual brief fan-out → **the advisor reviews, by hand**

You dispatch an implementer (a paste-ready brief to a `claude`/`codex` session).
It works in its own worktree, opens a PR, and stops. The **advisor session**
(the strategic partner you're talking to) is the reviewer: it reads the *diff*,
verifies it against the spec's acceptance criteria, checks CI, builds the
combined `main`, and merges — serially.

The implementer's PR summary is an **assertion, not a review**. The advisor
trusts the diff, not the prose. This is the highest-assurance mode: a deliberate
line-by-line read by a separate agent with you present. It catches subtle
defects an automated pass waves through — provenance rewrites, specs marked Done
with no implementing code, semantic conflicts that break `main` even when each
PR's own CI was green.

The cost is throughput: review is bounded by the advisor's pace, one PR at a
time.

### 2. `--auto-complete` drain (human present) → **an automated reviewer *phase***

`aida queue work --auto-complete` runs the orchestrator lifecycle:

```
implementer → CI → reviewer → merge → pull → build
```

The **reviewer** is a distinct `reviewer`-role agent the orchestrator spawns —
still a separate entity from the implementer, but now an *automated LLM reviewer
phase*, not the advisor's considered read. Its verdict (approve / RequestChanges)
gates the merge.

- **Default** (human present): the orchestrator pauses at design-forks and
  checkpoints; you supervise and can intervene, but the code review itself is
  the reviewer phase.
- **`--zen`** (human present, auto-proceeds on clean): same reviewer phase; the
  session auto-exits on a clean finish instead of waiting for you. On a clean
  finish that left an open PR, it files a review brief to the advisor's mailbox
  (STORY-569) so the review handoff happens through the substrate, not your
  clipboard.

### 3. `--no-human=both --auto-complete` → **headless reviewer + headless advisor tier**

Fully unattended. The implementer is a headless `claude -p`, and so is the
reviewer phase. On a **design-fork punt** (the implementer hit a decision it
couldn't safely make), the orchestrator routes to a headless **advisor tier**
(`/aida-advise`, STORY-306) that resolves-and-resumes or escalates. No human
reads code; you surface only for escalations the advisor tier couldn't resolve.

## At a glance

| Mode | Implementer | Code reviewer | Your role | Forks / punts |
|------|-------------|---------------|-----------|---------------|
| **manual brief fan-out** | agent (you dispatch) | **advisor, by hand (reads the diff)** | dispatch + watch | advisor escalates to you |
| **`--zen --auto-complete`** | agent (interactive) | automated `reviewer` phase | present; handle forks, can intervene | pause for you |
| **`--no-human=both` / `burndown run`** | headless `claude -p` | headless (cold-boot) `reviewer` phase | *absent* — only on escalation | headless advisor tier (`/aida-advise`) resolves-or-escalates |
| **fasttrack item (any drain)** | agent / headless | **none — CI is the only gate** | *absent* unless it punts | implementer punts if non-trivial |

## Reviewer ≠ advisor tier

Two different jobs, easy to conflate:

- The **reviewer** does the *code review* of a PR — every mode has one (the
  advisor by hand, or the orchestrator's reviewer phase).
- The **advisor tier** (`/aida-advise`) fires only on a *punt* — a design fork
  the implementer couldn't decide. It resolves the decision or escalates; it is
  not the code-review gate.

**Fork-from-live is not watch-only.** The in-drain advisor tier **forks-from-live
when a live advisor is registered** (`advisor::plan_fork` → `AdvisorPass::Fork` —
it copy-resumes the registered session's transcript so it inherits your context,
~$0.03 warm) and **cold-boots only as the fallback** when no live advisor exists
(`AdvisorPass::ColdBoot`, persistent substrate only). So fork-from-live (SPIKE-11)
is used by **both** the in-drain escalation tier *and* `aida advisor watch`;
cold-boot is the no-live-advisor fallback, not the in-drain default. (The
"both runs fire" double-verdict is **calibration-mode only** — a shadow fork
beside the cold-boot driver — not normal operation.)

When a reviewer's verdict conflicts with the advisor's intuition on whether to
merge, **trust the reviewer** — it read the code; the advisor read the commit
messages.

## Draining: fasttrack vs review — one drain, tag-differentiated

There aren't two separate drains. There is **one** machinery —
`aida queue work --auto-complete`, of which `aida burndown run` is the parallel
form over the whole ready set — and each spec's `lifecycle:` tags decide which
phases short-circuit:

| Category | Phases | Reviewer |
|---|---|---|
| **fasttrack** (`lifecycle:no-review`) | implementer → CI → ~~review phase~~ → approval gate → merge | **no reviewer model phase — but the merge still needs an independent approval at head** |
| **default** | implementer → CI → review → merge (or punt) | reviewer phase (cold-boot under `--no-human`) |

**Integrity gates never skip in either** — CI must be green before merge, and
merge + `aida pull` auto-bump always run. So "fasttrack vs needs-review" is a
per-spec **tag**, not a separate queue or pipeline. (`lifecycle:trivial` =
`no-review` + `no-build` + `no-ci-wait`; prefer plain `no-review` for fasttrack
so CI still *gates* the merge rather than merging optimistically.)

**Fasttrack ⊂ the burndown ready set.** `lifecycle:no-review` is a phase-skip,
**not** a parking tag, so it does not exclude a spec from the ready set.
`aida burndown run` drains fasttrack and non-fasttrack items together — it just
skips the review phase on the fasttrack ones. `aida queue work --batch fasttrack`
is simply a *filtered* burndown over that subset. So yes: every fasttrack item
is a burndown candidate.

**Optimistic-by-default, demoted-on-discovery.** A low-risk item that turns out
non-trivial does not silently merge. The headless implementer **punts** (parks
`NeedsAttention`) → the advisor tier (fork-from-live if a live advisor is
registered, else cold-boot) tries to resolve → if it can't, it escalates to the
human. The `/aida-fasttrack` skill encodes the same rule for
the interactive path ("punt out of the lane if it turns out non-trivial").

**The honest gap.** The *only* thing distinguishing "safe to fasttrack" from
"needs review" today is the **tag a human/advisor put on the spec at filing**.
There is no automatic triviality classifier. A mis-tagged spec still cannot
merge on CI alone: under the default independent-review policy every merge path (`aida pr ship`, the drain,
`aida release --after-pr`, burndown) requires an attested approval by a
session that did not author the work, and no tag opts out of it.
Keep `lifecycle:no-review` a *deliberate* tag on genuinely-cosmetic work, never a
default.

**Migration note: entering a worker's lease makes you an author.** Approval
authority is bound to session identity, not to a label or seat name. Any session
that holds an authoring lease on the work, or is recorded against it in the
authorship ledger, is an author of that work. That includes an operator who runs
`aida worktree enter` on a worker's lease to finish, fix, or inspect it. From
then on, an approval recorded from that session is refused as the author's own,
even when a human records it at a terminal. Terminal presence alone is not
an exception. The explicit [solo-human self-approval mode](#solo-projects--audited-self-approval)
below is a separate, audited opt-in for verified humans; it never authorizes an
implementing agent to self-approve. Earlier, an operator could step into a worker's
worktree and then approve the same PR, which made the author and the approver
the same identity, and that is the self-approval the gate exists to stop. To
approve work you have entered, record the verdict from a separate session that
never held that lease, such as a fresh reviewer seat or another terminal outside
the worktree. The operator's human-only merge-hold controls are separate
from this check and still work as before.
<!-- trace:BUG-1918 | ai:claude -->

## Which mode to use

- **Manual brief + advisor review** — best *decisions*. Use for keystone,
  reliability, governance, or anything with real blast radius. Reliability fixes
  for the autonomy machinery itself ship here, at the keyboard with the advisor
  watching — never an unsupervised drain (a buggy drain reviewing its own buggy
  work is a recursive-failure risk).
- **`--auto-complete` (esp. `--no-human`)** — best *throughput*. Use for
  bounded, low-blast-radius, mechanical work where a reviewer-agent's judgment is
  good enough and you only need to see escalations.

The trade is explicit: **interactive = better decisions, headless = better
throughput.** Pick by the cost of a missed defect, not by what's fastest.

## How completion reaches review — the handoff loop

A finished implementation has to *reach* a reviewer. How it does depends on the
finish mode:

- **default `aida queue work`** — the session **waits for you** (Ctrl+D); you
  drive the exit and relay the PR. No handoff is filed.
- **`--zen`** — the session **auto-exits on a clean finish** and **auto-files a
  review brief to the advisor's mailbox** (STORY-569) — no clipboard. It still
  pauses on design forks (you decide), and it does *not* review or merge.
- **`--no-human` / `--auto-complete`** — the orchestrator runs the reviewer
  phase itself (cold-boot) and merges; you see only escalations.

**The autodetect loop** (in assembly) chains those into hands-off completion:

```
--zen clean finish ──(STORY-569)──▶ review brief in advisor mailbox
        │
        ├──(STORY-585, read-side)──▶ surfaced into a live advisor session's context
        │
        └──(STORY-586 `aida advisor watch`)──▶ if you're away, a forked advisor
                                                reads the mailbox and acts:
                                                merges the bounded, ESCALATES the careful
```

When all three are live *and* `aida advisor watch` is running, completion →
review flows without a human relaying it. Two invariants the loop preserves:

- **Keystone/careful PRs escalate, never auto-merge** — even inside the loop.
  The watch-fork is scoped to mechanical-work-plus-escalate, so a careful PR
  surfaces to the human. The loop removes *detection* toil, not *judgment*.
- **It needs `aida advisor watch` running** for the away case. Nothing
  autodetects on its own — `aida away` alone leaves handoffs sitting in the
  mailbox until a session reads them.

## Resolving decisions, not code — the questions inbox

Code review (above) gates *implementations*. A parallel surface gates
*decisions* — the design forks an implementer or advisor can't settle alone.
Same "separate the thinker from the doer" spirit, two paths:

| Path | Who thinks | How the human answers |
|---|---|---|
| **`aida questions ask` → `list` → `answer`** | the advisor **pre-distilled** it (question + enumerated choices recorded ahead of time) | **pick a choice — no agent, no LLM session** (a pure operator data op) |
| **`aida questions clarify <spec>`** | an agent **thinks live**, interrogating the operator and generating options now | answer the interactive agent |

The intended workflow is **ask-ahead, answer-async**: the advisor converts vague
`needs-human` specs into pre-recorded structured DecisionRequests (`questions
sweep` detects candidates; `questions ask` records the distilled question +
choices), so the human drains them later with pure picks at their own pace —
reserving the expensive live-`clarify` agent only for specs too under-specified
to even enumerate choices for. Answering a DecisionRequest **applies** its
resolution (binds acceptance / clears a gate / rejects) and auto-queues the
now-decision-free spec onto the burndown ready set.

So the two drains are symmetric:

- **`aida burndown run`** drains the decision-*free* ready set with autonomous
  agents — needs *no* human.
- **`aida questions answer`** drains the decision inbox — needs *only* the human
  (no agent, no LLM).

Keep the inbox populated by running **`aida questions sweep`** as part of the
advisor's periodic garden pass — otherwise each decision falls back to a live
`clarify` session.

## Solo projects — audited self-approval

An approval must come from a session other than the one that claimed or
implemented the work, so a one-person project has no one to approve from. A
human who works alone can opt in to **solo-human self-approval** in their own
user config:

```toml
# ~/.aida/config.toml
[review]
solo_human_self_approval = true   # default false
```

What the opt-in does, and its limits:

- **User config only.** The key is read from `~/.aida/config.toml` and nowhere
  else. A value in a project's `.aida/config.toml` is ignored with a warning,
  so a pull request can never switch the mode on. `aida config show` names
  where the value came from and flags an ignored project value.
- **Humans only.** It applies only to `aida review record ... --verdict
  approved` run by a person at an interactive terminal with no agent identity
  set (the same check operator approvals already pass). An agent session is
  refused exactly as before, mode on or off.
- **Typed confirmation.** A self-approval must name `--pr <N>`, and the human
  re-types the spec id and PR number. The answer is read from the controlling
  terminal (`/dev/tty`), never from stdin; a piped or scripted run is refused.
- **Not in the AIDA repository.** AIDA's own repository uses independent
  reviewer sessions; the mode never applies there.
- **Audited.** The human-review receipt in `~/.aida/review-receipts/` and the
  verdict's recorder attestation both carry `solo_human: true`. `aida pr ship`
  re-reads the user config at merge time, honours a solo approval only when
  its receipt also records it, and prints a line naming the mode when it
  merges on one. `aida doctor` and `aida awaiting` print
  `review: solo-human mode ON (self-approval permitted for TTY humans)` while
  the mode is on.

This is a separate, durable setting. It is unrelated to `aida solo`, which
sets a short-lived presence for the advisor code gate.

## Deterministic review preparation (`aida review prepare`) — trace:STORY-3076 | ai:antigravity

Both `/aida-review` and `/aida-code-review` use `aida review prepare` to build their file inventories.

Git is required in every mode. Workspace mode compares local changes with HEAD and includes non-ignored untracked files. Range mode uses the merge base of the supplied refs (target defaults to HEAD). PR mode needs forge base/head metadata and local revisions. Commit mode needs the commit and its parent. Scan mode uses `git ls-files --cached --others --exclude-standard` under the selected paths.

The optional CLI ledger check accounts for each reviewable file as reviewed or skipped with a reason. Merge gates operate independently.

1. **SHA-256-Sealed Inventory & 100% File Coverage (`--verify-coverage <ledger.json>`)**:
   - Lists policy exemptions in `excluded_files` and files that cannot be reviewed in `unreviewed_files`. Binary, non-regular, unreadable and unsplittable files count in the coverage denominator. The report names each under **NOT REVIEWED**.
   - Seals the scope with `inventory_sha256` and records whether the file contains the literal `trace:` marker, without validating an ID.
   - When `--verify-coverage` is passed, `aida review prepare` fails closed unless 100% of `reviewable_files` are explicitly marked `reviewed` or `skipped` (with a non-empty reason).
2. **Zero-LLM Token-Budgeted Semantic Batching**:
   - A same-stem heuristic groups likely source and test companions. The default cap is 12,000 estimated tokens per batch. Preparation, ledger verification and live review use the same plan for tracked ranges. Over-cap textual patches are split into bounded target-line windows, packing consecutive hunks where they fit. The live runner must return reviewed coverage for every window before the file earns credit. A missing or skipped window leaves the file NOT REVIEWED and yields exit 6 on an otherwise successful run. Companions include `foo_test`, `test_foo`, JUnit-style `FooTest` (with `src/test/` mirroring `src/main/`) and HDL testbenches `foo_tb` or `tb_foo`.
3. **Core Playbooks + Whole-File Substring Security Facets**:
   - Matches files against built-in language playbooks (`rust`, `cargo_toml`, `go`, `typescript_js`, `python`, `c_cpp`, `java_kotlin`, `matlab`, `hdl_rtl`, `shell`, `sql`, `config_data`) layered beneath optional project rules in `.aida/review-rules.toml`.
   - For Rust files, injects an always-on core checklist (~250 tokens mapped directly to AIDA's finding classes: `fail-open`, `absent-evidence-reads-as-good`, `perf`, `portability`, `contract-drift`, `incomplete-fix`, `untested-path`) and appends conditional facets (`rust_unsafe_ffi`, `rust_async_concurrency`, `rust_io_subprocess_security`, `rust_macros` distilled from the Rust API Guidelines, ANSSI Secure Rust, and Tokio) **only** when their substrings appear anywhere in the reviewed files, including unchanged lines and comments.
4. **Two-Pass Snippet Line-Anchoring (`--anchor-findings <findings.json>`) & Observation Citations**:
   - Resolves quoted `existing_code` snippets to exact 1-based `(start_line, end_line)` spans against the pinned target git revision (`git show <sha>:<path>`). A separate library-only verifier checks `[[obs-NNNNNN]]` evidence citations.
   - Also supports full-directory audits without a git diff via `aida review prepare --scan --path <dir>` for `/aida-code-review`.

### Running the review with an agent (`--run-review`)

`aida review prepare --pr <N> --run-review` (or `--from <REF> --run-review`) sends each batch to a review agent, then anchors its findings to exact lines. It needs a range: `--pr` or `--from`. Workspace, commit and scan modes are refused. `.aida/review-rules.toml` and the project's `[agents]` reviewer seat are read from the merge base, never from the change under review, so a change cannot loosen its own review. Your global `~/.aida/agents.toml` also applies to the seat.

The finder agent is chosen in this order:

1. `--agent claude`, `--agent codex` or `--agent agy`. agy runs only when you name it here: it is never the default and never the automatic challenger until its tool confinement is verified.
2. `AIDA_REVIEW_RUNNER_CMD`, when set and non-empty: your own command runs both passes, with `AIDA_REVIEW_PASS` set to `review` or `challenger`.
3. `vendor` in `[agents]`, read only from trusted config: the merge base's `.aida/agents.toml`, then the merge base's `.aida/config.toml`, then your `~/.aida/agents.toml` (claude or codex only). The checkout under review is never read, so a change cannot pick its own reviewer.
4. claude, the built-in default.

The command first prints the agent it picked, for example `Reviewing with Claude Code (pass --agent codex to use the Codex CLI).`, adding `set in your agent settings` when `[agents] vendor` chose it.

Codex and agy run inside a bubblewrap sandbox. Before any batch, the review checks that the sandbox can start; a missing `bwrap` refuses with an install hint, and a sandbox that cannot start (for example, unprivileged user namespaces turned off) refuses with a message pointing at `aida doctor --fix-sandbox`. The check never skips the sandbox. A challenger whose sandbox cannot start is unavailable, so the finder's findings stay unchallenged (exit 4).

A finding outside the inventory, a finding or coverage row outside its batch, unparsable agent output or a failed finder run refuses the whole run. A file the agent does not report as reviewed stays unaccounted, so coverage verification fails.

### Reasoning effort (`--effort`, `--challenger-effort`, `--profile`)

`--profile <fast|balanced|thorough>` (or `review_profile` in `.aida/review-rules.toml` at the merge base) selects a preset default effort while keeping batching (`8`), Pass-0 lookup (`on`, cap `4`), and `--follow-up` (`off`) identical: `fast` defaults to `medium`, `balanced` (the built-in default) sets no effort override, and `thorough` defaults to `xhigh`. Both `--profile` and the merge base's `review_profile` are validated; an unknown or empty value refuses even when overridden.

The finder's effort is the first of these that is set:

1. `--effort <LEVEL>`.
2. `AIDA_REVIEW_EFFORT`.
3. `default_effort` in `.aida/review-rules.toml` at the merge base (an explicit `default_effort` beats `--profile`).
4. The active review profile (`--profile` or merge-base `review_profile`).
5. The effort of the `[agents]` reviewer seat for that vendor.

The model follows the same order (without step 4) with `--model`, `AIDA_REVIEW_MODEL` and `default_model`.

Every level, from every source, is checked against an allowlist before any agent starts. A bad value refuses the run even when a higher source overrides it. claude accepts `low`, `medium`, `high`, `xhigh` and `max`. codex and a custom `AIDA_REVIEW_RUNNER_CMD` accept `low`, `medium`, `high` and `xhigh`. A model name is up to 128 characters of letters, digits and `._:/-`, and cannot start with `-`.

The challenger's effort uses its own order: `--challenger-effort`, `AIDA_REVIEW_CHALLENGER_EFFORT`, `challenger_effort` in `.aida/review-rules.toml` (which beats `--profile`), the active review profile, then the challenger vendor's reviewer seat. It is checked against the challenger vendor's allowlist. The finder's flags, variables and defaults never reach the challenger, so one vendor's model is never passed to another.

### Adversarial challenge (`--adversarial`, `--challenger-agent`)

With `--adversarial`, a second agent tries to reproduce each finding and refutes the ones the code does not have. Refuted findings are listed apart with the challenger's reason and marked suppressed in SARIF.

AIDA picks the challenger from the installed vendors. It prefers a vendor that is not named in the change's `[AI:<tool>]` commit tags and is not the finder's vendor. When no installed vendor qualifies, the finder's own vendor challenges, and the report's Note says so: a same-vendor challenge is weaker evidence than a cross-vendor one. Under `AIDA_REVIEW_RUNNER_CMD`, your command runs the challenger pass too.

`--challenger-agent claude|codex` is the operator's override. It wins over the automatic pick, so no commit tag in the change can steer it. The report's Note records the override. When the override is the finder's own vendor, the Note, the bundle and the progress message label it `same-vendor challenger (<vendor>)`, the weaker evidence described above. It is refused when that vendor is not on PATH, and it does not apply under `AIDA_REVIEW_RUNNER_CMD`.

### Partial review: challenger unavailable

A Challenger chunk's initial call, strict-JSON repair and splits share one
deadline. Each dispatch receives the remaining allowance. Findings still
unresolved when the deadline expires stay unchallenged.

The Challenger prompt and response byte figures in review telemetry are
estimates, labeled `challenger_byte_counts_are_estimates` in JSON. A failed
launch may contribute prompt bytes, and stdout from a failed call may be absent.

An unparseable reply leaves unresolved findings in its own batch unchallenged.
Later batches still get Challenger calls, even if the reply used up the
chunk's repair allowance. A failed preflight, a runner failure before the
probe replies, or an authentication or quota error stops later dispatch.
The report retains the first failure and identifies any later stop reason
and the findings skipped. SARIF marks unchallenged findings with
`unchallenged: true`.

The `--write` report, SARIF file and any permitted `--post-comment` are still
written. The run exits with code 4 if findings remain unchallenged and no
earlier exit gate takes precedence. With zero findings, a preflight failure
appears in the report and the run can succeed.

### Resuming the challenger (`--resume-challenger`)

An adversarial run that saves its SARIF under `.aida/reviews/` also saves the finder's findings beside it, as `<sarif>.finder.json`. To repeat only the challenger pass, for example after it timed out, run the same command with `--resume-challenger <that file>`. The finder does not run again.

The file is untrusted input. It must be a regular file inside the repository with no other hard link, at most 16 MiB, and in the expected format. Its change, base, file inventory and exclusions must equal this run's. Every finding must name a file of this run's batch, and the file must hold exactly one result for each of this run's batches. Anything else refuses the run before any agent starts. The run never falls back to running the finder.

The file is only read. The run refuses when `--write`, `--sarif`, `--html` or `--patch` names the file itself or an alias of it. A resumed run cannot post (`--post-comment`) and cannot be combined with `--follow-up` or `--second-finder`.

The saved file holds findings only, not the finder's per-file coverage. A resumed run therefore cannot verify coverage. It reports coverage as failed and exits non-zero. Read its verdicts from the report and SARIF.

### Gating (`--fail-on`) and exit codes

`--fail-on <critical|high|medium|low>` fails the run when any finding meets or exceeds that severity. It needs `--run-review` or `--anchor-findings`. Refuted and unchallenged findings still count: a challenger can explain a finding but cannot silently clear a gate. A finding with an unknown or empty severity counts as `critical`.

| Exit code | Meaning |
|---|---|
| 0 | The review completed and no gate failed. |
| 1 | `--fail-on` matched, coverage verification failed, or the run was refused. |
| 3 | Not used by `aida review prepare`. It is the `--auto-complete` drive's hard failure. |
| 4 | Partial review: the challenger was unavailable. The finder report and SARIF are still written. |
| 5 | Nothing to review: no files changed in the range, commit or working tree, so no file was reviewed and no agent was started. The report says so, and SARIF marks the run as not successful with zero files reviewed. |
| 6 | Not a pass: some changed files could not be reviewed, because a window lacked reviewed coverage or the file was unsplittable, unreadable, binary or non-regular. The error, the report (a NOT REVIEWED section), `--json` (`coverage_verification.passed: false`, with each file in `not_reviewable_by_batch`) and SARIF (`executionSuccessful: false`, one error notification per file) all name each file and why. These files count in the coverage denominator. SARIF encodes each path as the findings' locations are (percent-encoded, relative to `%SRCROOT%`). Without `--run-review` or `--verify-coverage`, a listing exits 6 only when no changed file can be reviewed at all; a listing that still has files to batch exits 0 and marks the rest NOT REVIEWED. Files excluded by policy (generated files, lockfiles, vendored code, your exclude patterns, secret paths, deletions) need no review and do not cause exit 6. |

When more than one applies, exit code 1 wins, then 6, then 4: a `--fail-on` match beats unreviewed files, and unreviewed files beat an unavailable challenger. No other `aida review prepare` path exits 4.

### Output paths and scan paths

`--write` and `--sarif` must point inside the repository. A relative path starts at the project root. An absolute path outside the repository, a path with `..`, and a path into `.git` are refused, and no symlink is followed.

`--scan --path <DIR_OR_FILE>` takes relative paths inside the repository. A path that starts with `-`, contains `..` or is absolute is refused. Paths are passed to git as literal pathspecs, so `*`, `?`, `[` and `:(...)` match only files with those characters in their names and are never treated as globs or pathspec magic.

### Posting the report (`--post-comment`)

`aida review prepare --pr <N> --post-comment` posts the Markdown report as a comment on change N. Posting is outward-facing, so it happens only when you pass the flag. It is refused without `--pr`, and no environment variable, review-rules setting, seat or CI default turns it on.

It is also refused when agy is the finder or the challenger. agy's tool confinement in print mode has not been verified, and it may read files outside the review, so its output is not published. For the same reason the automatic challenger pick never chooses agy; name it with `--challenger-agent agy`.

codex and agy review runners run inside bubblewrap (`bwrap`). The runner gets an empty home directory holding only the vendor's own sign-in files, read-only: `~/.codex/auth.json` and `~/.codex/config.toml` (or the same files under `CODEX_HOME`) for codex, and `~/.gemini/antigravity-cli/antigravity-oauth-token` and `settings.json` for agy. It also gets an empty working directory, the network, and read-only `/usr`, `/bin` and `/lib*`. From `/etc` it gets only the TLS and DNS files: `/etc/ssl`, `/etc/ca-certificates`, `/etc/resolv.conf`, `/etc/hosts` and `/etc/nsswitch.conf`. It cannot see the repository, your other files under your home directory such as `~/.ssh`, `~/.aws` or `~/.config`, or other checkouts. When `bwrap` is not on `PATH`, or cannot run on the host, the run fails rather than run unconfined.

The comment is also refused when any producer of the findings could quote a secret, because a diff that tells the reviewer to quote one could then publish it. That covers codex and agy as the finder or the challenger (even confined, each can still read its own sign-in token), a custom runner set with `AIDA_REVIEW_RUNNER_CMD` (never confined), and findings imported with `--anchor-findings`, whose producer AIDA cannot verify. Only a `--run-review` whose finder and challenger are claude, which runs with no tools, can post. This check runs after the run, so the local report (the `--write` file or standard output) and the `--sarif` file are still written (each file readable only by you), and the command then exits with the refusal and posts nothing.
<!-- trace:BUG-2783 | ai:claude -->

The comment goes through AIDA's forge client for the origin, the same one that reads the `--pr` metadata. AIDA makes no separate forge CLI or HTTP call for it.

Agent text in the report never renders as Markdown. Each finding's message and each challenger reason sits in a code block whose fence is longer than any backtick run in the text. Paths, severities and categories are code spans. Mentions, HTML, links and headings in that text show up as literal characters.

On GitHub the body goes to `gh` on standard input, not the command line, so a large report cannot overflow the argument limit. A comment is capped at 60,000 characters, under GitHub's 65,536 limit. Space for the closing note is set aside first. The rest is filled in a fixed order: the new-waiver audit, the other waiver diagnostics, the linked acceptance criteria, the summary, coverage and findings, then the skipped-finding details. The file inventory comes last, so it is trimmed first. Each section keeps its place in the comment. A cut falls on a line boundary, and any open code block is closed. A closing note says how many findings and skipped-finding details were left out. It also gives the full report's location: the `--write` file, else the `--sarif` file.

The comment is posted before the `--fail-on` and coverage checks, so a run that fails those checks still publishes its findings, unless one of the refusals above applies.
<!-- trace:STORY-3120 | ai:claude -->

## Related

- [`docs/lifecycle.md`](lifecycle.md) — the spec states and the Done→Completed merge transition this review gates.
- [`docs/advanced/autonomous-drain.md`](advanced/autonomous-drain.md) — the `--auto-complete` / `--no-human` orchestrator in depth.
- [`docs/internal/architecture/autonomy-and-escalation.md`](internal/architecture/autonomy-and-escalation.md) — the implementer → advisor → human escalation cascade.
- `aida review <SPEC>` — the human/advisor review verb (STORY-553).
