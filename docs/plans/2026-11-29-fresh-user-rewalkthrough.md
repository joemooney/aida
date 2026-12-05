# Fresh-user re-walkthrough: verifying the F1-F15 fixes

<!-- trace:TASK-3974 | ai:claude -->

Date: 2026-11-29. Binary: `aida 0.16.0 (built 2026-11-29 02:42:12 -07:00, sha
c9ecbb6f7c)`, the live build of `main`. Baseline:
[2026-11-27 walkthrough](2026-11-27-fresh-user-walkthrough.md) (F1-F15). The
fixes landed under STORY-3253 (TASK-3952 to TASK-3961).

## Setup and rules

- The same method as the baseline. I acted as a new user and followed only
  `docs/getting-started.md`, the help text of the commands I ran, and what
  those commands printed.
- `HOME=$(mktemp -d)`, every command run under `env -i` with only `HOME`,
  `PATH` (`$HOME/.local/bin` plus system directories), `TERM`, `LANG`,
  `USER` and `TMPDIR`. There was no `~/.aida`, `~/.claude` or `~/.codex`, and
  no `AIDA_*` variables. Git identity was set with `git config --global` in
  the throwaway HOME.
- Project: a new git repository containing `greet.py` and `README.md`, with
  one commit.
- No credentials were copied. For the signed-out agent cases (F13, F14) I put
  only the `claude` and `codex` executables on `PATH` through symlinks. Their
  auth files were not copied.

Limitations:

- Outbound network is blocked in this lane (DNS fails). Option B's download
  could not succeed, so I used the page's documented offline route
  (`bash install.sh --archive ...`) with a tarball of the live `aida`,
  `aida-server` and `aida-porcelain`.
- Commands ran inside the lane's bubblewrap sandbox. Nested user namespaces
  are refused there, so the agent review runner, which itself runs inside
  bubblewrap, could not start (see the F14 row and spec `-085`). The host
  allows unprivileged user namespaces
  (`kernel.apparmor_restrict_unprivileged_userns = 0`), so a user at a real
  terminal on this host would not hit that error. Because no agent was
  signed in, no review ran to the end. That is the brief's "blocked" case:
  the page has no sign-in step to follow.
- The shell is not a TTY. For `aida list` and `aida show` I also ran the
  commands under `script` (a pseudo-terminal) at 80, 100 and 120 columns.

## Transcript (trimmed)

```text
## 1. Install (Option B)
$ curl -fsSL https://raw.githubusercontent.com/joemooney/aida/main/scripts/install.sh -o install.sh && bash install.sh
curl: (6) Could not resolve host: raw.githubusercontent.com          # exit 6, nothing run
$ bash install.sh                     # the same script, already present locally
Downloading https://github.com/joemooney/aida/releases/latest/download/aida-linux-x86_64.tar.gz
curl: (6) Could not resolve host: github.com
error: the download failed: https://github.com/joemooney/aida/releases/latest/download/aida-linux-x86_64.tar.gz
       Nothing was installed. Check your network or proxy, and that the release exists.
       Without direct access, download the release tarball from
       https://github.com/joemooney/aida/releases on another machine, copy it here, and run:
         bash install.sh --archive aida-linux-x86_64.tar.gz
exit=1
$ bash install.sh --archive aida-linux-x86_64.tar.gz
Extracting...
  installed ~/.local/bin/aida
  installed ~/.local/bin/aida-server
  installed ~/.local/bin/aida-porcelain and aida-flow
aida 0.16.0 (built 2026-11-29 02:42:12 -07:00, sha c9ecbb6f7c)
$ aida --help | wc -l
34                                    # was 491; init is on line 8
$ aida --help | head
AIDA — ask your codebase why
...
Getting started
  why  init  show  add  list  search  review prepare  graph  tui
More, grouped by topic ...
Run `aida help --all` for the full command list, ...

## 2. Initialize
$ git init -b main && git add -A && git commit -m initial
$ aida init --help | wc -l
194
$ aida init                           # 1.9 s, 54 lines, exit 0
  ✓ wrote codex hook wiring (15 file(s), .codex/hooks.json)
  ✓ wrote antigravity hook wiring (3 file(s), .agents/hooks.json)
  ✓ wrote .aida/project.toml — say what this project is (description, why it exists, liveness)
AIDA initialized ✓
  Storage: .aida-store                    your specs live here (git-tracked, synced with your code)
  1 files skipped (already exist, use --force to overwrite)
  ▶ The loop: capture → build → link → done.
    aida add "Build login page"    capture a task
      → AIDA will give it the ID TASK-10D80FB9BDD94E83A14E570A311AC5A5-001
        (the long middle part names this copy of the project, so IDs made in different copies never clash)
    aida list / … (TASK-…-001) in your commit message … / aida done TASK-…-001 / aida show TASK-…-001
  Optional: unattended agent runs need setup (11 items); see `aida doctor --lane-host` when you want them
  AIDA wrote these files to your project:
    .gitignore (65 lines) .aida/config.toml (537) .aida/project.toml (40) CLAUDE.md (46) AGENTS.md (396)
    .claude (130 files) .codex (15 files) .aida/discipline (30 files) docs/agents (9 files)
    docs/extending-skills.md docs/competitive-analysis (1 file) .agents/skills (56 files)
    in all: 247 files, 46410 lines
  They are not committed. Review them with `git status`, then save them with:
    git add .gitignore .aida/config.toml ... '.agents/skills/aida-*' && git commit -m 'chore: scaffold AIDA'
  (Scripts and CI can run `aida init --commit` instead.)
Project capabilities: local only (no origin remote) ...
⚠ config changed: .aida/config.toml — commit it with: git add .aida/config.toml && git commit -m "chore: update AIDA config"
$ command -v claude codex agy gemini  # none on PATH
$ git log --oneline main
c0656df initial                       # init committed nothing to main
$ <the printed git add ... && git commit -m 'chore: scaffold AIDA'>
[main 8cd5701] chore: scaffold AIDA

## 3. First spec
$ aida add "Greet by name with a configurable greeting" --description "## Acceptance
- greet() takes an optional greeting and defaults to Hello"
ℹ Issuing a node-local ID: no upstream is declared for this clone (run `aida node upstream <remote>`).
Added: TASK-10D80FB9BDD94E83A14E570A311AC5A5-001 - Greet by name with a configurable greeting
next[2]{cmd,to}:
  aida edit TASK-10d80fb9bdd94e83a14e570a311ac5a5-001 --status approved,approved
$ aida list
  TASK-10D80FB9BDD94E83A14E570A311AC5A5-001,(agreed id pending),Greet by name ...,draft,task,...
$ aida list                           # in an 80-column terminal
  ID                                        Type         Status        Priority   Title
  TASK-10D80FB9BDD94E83A14E570A311AC5A5-001 Task         ○ Draft       Medium     …
$ aida show TASK-10D80FB9BDD94E83A14E570A311AC5A5-001     # terminal
ID: TASK-10D80FB9BDD94E83A14E570A311AC5A5-001 (agreed id pending)
Title: Greet by name with a configurable greeting
Acceptance
• greet() takes an optional greeting and defaults to Hello
$ aida show TASK-1
error: "Requirement not found: TASK-1 (did you mean TASK-10D80FB9BDD94E83A14E570A311AC5A5-001?)"

## 4. First review
$ git switch -c greeting
$ git commit -am "feat: configurable greeting"
⚠ Warnings:                           # yellow, with ANSI codes, although stdout is not a TTY
  feat/fix commits should include requirement ID: (REQ-ID)
    Example: feat(auth): add login validation (TASK-12)
[greeting 9671ef8] feat: configurable greeting
$ git commit --allow-empty -m x       # a non-conventional subject, for comparison
hint: subjects in conventional format, like 'feat(auth): add login (TASK-12)', link commits to specs (optional).
$ aida review prepare --from main --specs TASK-10D80FB9BDD94E83A14E570A311AC5A5-001   # 0.04 s, exit 0
- **Mode**: `range`
- **Head**: `9671ef8737e5dbb5b9122f89279dc986702122e0`
- **Reviewable files**: 1 | **Excluded files**: 0 | **Batches**: 1
## Linked AIDA Requirement Acceptance Criteria
### `TASK-10D8…-001` — `Greet by name with a configurable greeting` (`Draft`)
  - greet() takes an optional greeting and defaults to Hello
## Reviewable File Inventory (100% Accountability Required)
- `greet.py` (modified, +6 / -3, ~108 tok, playbook:`python`, trace:no)
## Token-Budgeted Semantic Review Batches / ## Active Path-Scoped Review Playbooks  (python)
$ aida review prepare --from main --specs <a spec with no acceptance>
_No acceptance criteria; the review checks only general quality._
$ aida review prepare --help | head -12
Review a change with an AI agent and get line-anchored findings.
Common uses:
  aida review prepare --run-review --pr 42
  aida review prepare --run-review --from v1.2 --to v1.3
  aida review prepare --run-review --from main
Add --agent codex to choose the reviewer, or --sarif review.sarif ...
$ aida review prepare --run-review    # with an uncommitted edit
error: "--run-review reviews committed work against a base branch: commit your change, then run
`aida review prepare --run-review --from main` (or your base branch); to list uncommitted changes
without an agent review, run `aida review prepare` without --run-review"
$ aida review prepare --run-review --from HEAD   # same uncommitted edit; exit 5
## Nothing to review
Nothing to review: no files changed between `HEAD` (...) and 9671ef8737e5. You have uncommitted
changes, which a commit range does not include: commit them, then run this again.
No files were reviewed, so this is not a pass.
error: "Nothing to review: ... commit them, then run this again."
$ aida review prepare --run-review --from main   # clean tree, no claude on PATH; 0.05 s
run review: using claude from the built-in default (no [agents] vendor)
error: "reviewing with Claude Code needs the `claude` command, which is not on your PATH: install it
with `npm install -g @anthropic-ai/claude-code`, or pick another agent with --agent codex"
$ aida review prepare --run-review --from main   # claude on PATH, signed out; 0.46 s
run review: using claude from the built-in default (no [agents] vendor)
error: "claude is not signed in: run `claude` and use /login, then retry (claude said: Not logged in · Please run /login)"
$ aida review prepare --run-review --from main --agent codex   # codex on PATH, signed out; 0.10 s
run review: using codex from --agent
run review: codex sign-in check was inconclusive (review runner failed (exit status: 1); stderr: bwrap:
No permissions to create new namespace, ...); continuing
error: "codex finder pass, review batch 1: review runner failed (exit status: 1); stderr: bwrap: No
permissions to create new namespace, likely because the kernel does not allow non-privileged user namespaces. ..."
$ codex login status                  # run directly, outside AIDA
Not logged in
```

## F1-F15 verdicts

| # | Verdict | Evidence |
|---|---|---|
| F1 | fixed | `docs/getting-started.md` sections 3 and 4 give `aida add`/`list`/`show`, `review prepare --from main --specs <ID>`, and `--run-review` with the agent requirement (line 132). |
| F2 | fixed | Download failures exit non-zero (`curl: (6)`, exit 6; installer `error: the download failed ... Nothing was installed`, exit 1), and the error names the `--archive` route, which worked. |
| F3 | fixed | `aida --help` is 34 lines and leads with "Getting started"; `init` is on line 8. |
| F4 | fixed | Init prints one line, `Optional: unattended agent runs need setup (11 items); see aida doctor --lane-host`, and no FAIL lines. `aida doctor --lane-host` still prints `UsernsBlocked { hint: ... }`, but only when the user asks for it. |
| F5 | partial | Fixed: init commits nothing (`git log` shows only `initial`), and it lists the files with line counts and the `git add` command. Not fixed: with no agent on PATH it still writes `.claude`, `.codex` and Antigravity hook wiring, and `1 files skipped` does not name `README.md`. Spec `-083`. |
| F6 | partial | Fixed: init's example ID matches the issued ID, explains the long middle part, and getting started explains the long IDs. Not fixed: `ℹ Issuing a node-local ID: no upstream is declared ...`, `(agreed id pending)`, and lowercase IDs in the `next` commands. Spec `-084`. |
| F7 | fixed | Init's guide has no `role enter advisor`, `bypass confirmation` or `global roles installed` lines. |
| F8 | partial | Fixed: no red `✗ ... failed`, and getting started names the hook and `--no-hooks`. Not fixed: the page's own `feat: configurable greeting` commit gets a three-line yellow `⚠ Warnings:` block that mentions `(REQ-ID)`, not the "one `hint:` line" the page describes, and the hook emits ANSI codes when stdout is not a terminal. Spec `-082`. |
| F9 | fixed | `review prepare --help` opens with "Review a change with an AI agent and get line-anchored findings", gives three examples, and uses `--path src --path docs`. `aida review --help` still opens with "held spec", which is outside F9's scope. |
| F10 | fixed | `--run-review` with uncommitted work says to commit and then run `--run-review --from main`, or to run plain `prepare`. |
| F11 | fixed | Exit 5, `## Nothing to review`, "You have uncommitted changes ...", "this is not a pass". Minor: the same sentence is printed twice (report and `error:`). |
| F12 | partial | Fixed: a missing `claude` is reported in plain words before any work starts, with the install command and `--agent codex`. Not fixed: the start line `using claude from the built-in default (no [agents] vendor)`, and `finder pass, review batch 1` on the runner-failure path. Spec `-085`. |
| F13 | fixed | `claude is not signed in: run claude and use /login, then retry (claude said: Not logged in · Please run /login)`, in 0.46 s. |
| F14 | partial | Fixed: no silent hang; a `run review: using codex from --agent` line appears at once, and the command finishes in 0.10 s. Not verified: the "codex is not signed in" message, because the sign-in check could not start inside this lane's sandbox. It reported "inconclusive ... continuing" and the review then failed with raw `bwrap` stderr. Spec `-085`. |
| F15 | fixed | Code spans are consistent (`` `greet.py` ``, `` **Head**: `9671ef87…` `` with no padding), and a spec with no acceptance criteria shows `_No acceptance criteria; the review checks only general quality._` |

Summary: 10 fixed (F1, F2, F3, F4, F7, F9, F10, F11, F13, F15), 5 partial (F5, F6, F8, F12, F14), 0 regressed.

## New friction filed

Each item is a Draft child of STORY-3253, tagged `from-implementer:TASK-3974`.
All share the ID prefix `TASK-73022632D35647CCA3858B18AC0723E3`.

| Spec | Friction |
|---|---|
| `-081` | In an 80-column terminal, `aida list` reduces the title to `…`, because the 41-character node-local ID fills the row. |
| `-082` | Getting started's own `feat:` commit gets a three-line yellow warning (with `REQ-ID`), not the one `hint:` line the page promises. There are ANSI codes on non-TTY output (F8 residue). |
| `-083` | Init writes Claude, Codex and Antigravity surfaces with no agent CLI on PATH, although the help says "PATH detection", and it does not name the skipped file (F5 residue). |
| `-084` | `aida add`/`list`/`show` use node-local, upstream and agreed-id terms in a local-only project, and the `next` commands use a lowercase ID (F6 residue). |
| `-085` | `--run-review` has no sandbox check before it starts. When bubblewrap is unavailable, it reports an inconclusive sign-in and then fails with raw `bwrap` stderr in "finder pass, review batch 1" wording. Its start line says `(no [agents] vendor)`. Getting started does not mention bubblewrap (F12/F14 residue). |
| `-086` | Init ends with `⚠ config changed: .aida/config.toml — commit it with ...`, a second commit instruction that conflicts with the `git add` list printed just above it. |
| `-087` | Init writes `ecosystem-watch.md`, AIDA's own release-gate ledger that refers to `scripts/release.sh`, into a `competitive-analysis` folder under the user's docs. |

## What worked well

- Installing from the offline archive took one command, and the failed
  download told me exactly how to use it.
- `aida --help` is now as short and friendly as bare `aida`.
- Init no longer touches the user's branch. Its file list made the 46k-line
  footprint visible before I committed it.
- Every `--run-review` refusal I hit (uncommitted work, an empty range, a
  missing `claude`, a signed-out `claude`) said what to do next, in under a
  second.
- Getting started's sections 3 and 4 worked exactly as written, apart from
  the commit warning in `-082`.
