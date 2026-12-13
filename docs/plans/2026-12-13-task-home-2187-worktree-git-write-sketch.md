# Sketch: the git write set for a contained implementer in a linked worktree (TASK-HOME-2187)

Status: sketch for advisor signoff. No code. Parent: STORY-HOME-1062 AC3.

## 1. How a lane's writable paths are chosen today (main @ 5cb2620)

There are two launch shapes. `queue work` picks one from the vendor's containment posture
(`session/containment.rs:420` `containment_posture`; headless branch `session/headless.rs:590`).

**AIDA-contained (bwrap outer layer; Claude, Codex and agy).** `PreparedLaunch::prepare`
(`launch/contained.rs:940`) builds one `WriteProfile` (`contained.rs:214-364`):
- `contained.rs:1193` makes the lane root writable. `1196-1200` adds the main checkout's store/cache.
  `1201-1205` adds a recorded seat clone's cargo target. `1206` adds the launch's private state.
- `contained.rs:1267-1298` handles git metadata. For a **host-recorded seat clone** with no runtime
  policy, the clone's `.git` is writable, with `config`, `config.worktree`, `hooks`, `info` and
  `objects/info` pinned read-only (`1275-1292`). **Every other tree**, including a linked worktree,
  gets `<root>/.git` (the pointer file) and the worktree's admin dir read-only (`1294-1297`).
  The main checkout's `.git`, which is the common dir, is read-only in the same loop (`base == main`).
- bwrap argv: `contained.rs:311-349` (`--ro-bind / /`, then `--bind-fd`/`--ro-bind-fd` per mount).
- **Codex** gets the same mount list again as a native permissions profile
  (`contained.rs:350-363` `native()`, written at `1434` or `codex_auth.rs:309`, selected by
  `default_permissions="aida"` at `contained.rs:1691`). Codex's own policy can only narrow it.
- **Claude** settings: `claude_contained_settings_json` (`session/containment.rs:1073`) renders
  `contained_write_set` (`containment.rs:927-1047`). Every spelling of `<main>/.git` is denied
  explicitly (`945-964`, `main_git_deny_paths` at `1244`; BUG-1982).
- **agy** is outer-only, with `raw_git_writes = false` (`containment/vendors.toml`; checked at
  `containment/mod.rs:269`).

**Native Codex (posture not `aida`).** Codex `workspace-write` plus one `--add-dir` per grant
(`codex_native_sandbox.rs:56-61`, `78-119`). No `.git` is ever granted (`:34-46`, `:106`), because
Codex 0.166 re-protects every `.git` at run time. The host commits a native seat's work after
the lane exits (`ship_from_seat.rs:474` `post_exit_commit`, `seat_clone.rs:5953`).

## 2. The minimal write set for a linked worktree

Notation: `C` = common dir (`<main>/.git`), `A` = `C/worktrees/<name>` (this worktree's admin dir),
`B` = the lane's local branch. Assumes the files ref backend (the reftable case is in §4).

| Path | Mode | Why it is needed / why nothing broader |
|---|---|---|
| `A/` | rw | `HEAD`, `index`, `index.lock`, `logs/HEAD`, `ORIG_HEAD`, `COMMIT_EDITMSG` and `FETCH_HEAD` are all per-worktree. Commit and switch write them through `*.lock` + rename in `A`, so the directory itself must be writable, not single files. |
| `A/commondir`, `A/gitdir`, `A/locked`, `A/config.worktree` | ro pin | Rewriting them would point host git somewhere else or unlock pruning (the BUG-2016 class). This mirrors the clone carve-out at `contained.rs:1282-1292`. |
| `A/aida-objects/` (inside `A`, no extra grant) | rw | A lane-private object directory: `GIT_OBJECT_DIRECTORY=A/aida-objects`, with `GIT_ALTERNATE_OBJECT_DIRECTORIES=C/objects` read-only. A commit must write loose objects. A writable `C/objects` would let the lane rename a new file over an existing loose object or pack, which plants content behind an existing ID in the host repository. If the lane unsets the variable, git falls back to `C/objects`, gets EROFS, and the commit fails closed. |
| `C/refs/heads/aida-lane/<lane>/` | rw | A ref update writes `<ref>.lock` in the ref's **parent directory** and then renames it, so one branch file cannot be granted alone. A flat `refs/heads/` grant would let the lane write `main` and other worktrees' branches. It could also create a loose ref that shadows a packed-only branch. A per-lane directory is the smallest unit git can update, and the host creates it empty before launch. |
| `C/logs/refs/heads/aida-lane/<lane>/` | rw | `core.logAllRefUpdates` defaults to true in a non-bare repository, and a failed reflog append fails the ref update. |

The local branch is `aida-lane/<lane>/<branch>`. The lane pushes it explicitly with
`git push origin HEAD:refs/heads/<branch>`, so the **remote** branch name and the PR head stay unchanged.

**Not granted, each one deliberately:**
- `C/config`: `push -u` and `branch --set-upstream-to` take `C/config.lock`, which needs `C/` itself.
- `C/packed-refs`: only needed to delete a packed ref or to run `pack-refs`.
- `C/objects`: see the object row in the table.
- `C/refs/remotes`: a fetch writes `C/refs/remotes`. Under §5 open question 4, the push's
  tracking-ref update may fail without failing the push.
- Not granted either: `C/refs/heads` outside the lane's directory, `C/hooks`, `C/info`, and
  every other `C/worktrees/*`.

The launcher sets `gc.auto=0` and `maintenance.auto=false` through `GIT_CONFIG_COUNT` (through
`shell_environment_policy.set` for Codex, `contained.rs:1681-1689`). Without it, an auto gc that
cannot write `packed-refs` prints warnings.

**Host import.** Before the host reads the lane's branch (after the lane exits, or before host
publication), it copies the objects from `A/aida-objects` into `C/objects` **re-hashed by type**
(`cat-file --batch` read back, then `hash-object -w -t <type>`). A lane therefore cannot plant
an object under an ID it does not hash to. Then the host empties the directory.

**Seat clones are different and need no change.** A clone's `.git` is both its common and its
admin dir and is private to that one lane. The existing whole-`.git` grant with pinned
`config`/`hooks`/`info`/`objects/info` (`contained.rs:1281-1292`) stays as it is.

## 3. Why this repository does not hit it, and an adopter does

Here, contained seats default to **private clones**: `[contained] seat_tree` is unset, which
means `clone` (`seat_clone.rs:74-104`; created at `session_start.rs:2994-3066`). Native Codex
lanes leave commits to the host (§1), and operator scripts relay the rest. An adopter gets a
**linked worktree** in these cases:
- no `origin` remote (`session_start.rs:2508-2530`, `default_clone_fallback`);
- a clone from origin that fails or times out (`seat_clone.rs:287-292`, fallback at `session_start.rs:3043-3064`);
- `seat_tree = "worktree"`, a review session, or re-entry with `--path`;
- an uncontained or native Codex launch, which always gets a worktree (`seat_clone.rs:111-116`).

In each of these cases `contained.rs:1294-1297` leaves `A` and `C` read-only. The adopter's
"started by hand" Codex never went through an AIDA launch, so it cannot be fixed in launch
code. S5's guide page should say to use `aida queue work`.

## 4. The refusal (before start, nothing spawned)

The preflight is a pure function run before any state is created (next to `contained.rs:1194-1195`).
It returns the first missing permission. The launch prints this text and exits non-zero:

```
cannot start the <vendor> implementer in <worktree>: it needs write access to <permission>, and <reason>.
Nothing was started. Give the seat a private clone (an `origin` remote and `[contained] seat_tree = "clone"`), or start it from a normal terminal.
```

The `<permission>` values are fixed strings:
- `this worktree's git admin directory <A>`
- `the lane branch directory <C>/refs/heads/aida-lane/<lane>`

`<reason>` is one of:

| Case | `<reason>` |
|---|---|
| agy (`raw_git_writes = false`) | `this agent's sandbox never grants git metadata writes` |
| native Codex posture | `Codex's own sandbox keeps every .git directory read-only` |
| reftable ref backend (`extensions.refStorage = reftable`) | `this repository stores branches in one reftable stack, so one lane's branch cannot be granted alone` |
| `A` or `C` path unpinnable (symlink, hard link, or a character the Claude rules cannot express, BUG-1982) | `its path cannot be granted exactly` |
| `A` fails `is_linked_worktree_gitdir` (`contained_boundary.rs:878`) | `the worktree's .git pointer does not lead to a worktree of this checkout` |

This applies only to implementer launches that publish. A reviewer or other read-only role keeps today's read-only behavior and is never refused.

## 5. Tests

These run under `aida lane job run`. The fixture is a temp main repository, `git worktree add`
for W1 and W2, and a bare `file://` remote that the test seam adds as a writable root.
1. **Worktree happy path.** Run contained `prepare` for W1 and run a script in the lane:
   `git switch -c aida-lane/<lane>/x`, one commit, `git push origin HEAD:refs/heads/x`.
   Assert that `C/refs/heads/aida-lane/<lane>/x` exists, that the bare remote has the commit,
   and that the host import puts the commit into `C/objects` with `git fsck` clean.
2. **Must-fail.** Same script, with the `C/refs/heads/aida-lane/<lane>` grant removed through the
   seam. The branch or commit step exits non-zero with `Read-only file system` and no ref appears.
   A second variant removes `A` and shows the commit failing.
3. **Sibling stays read-only.** From the W1 lane, writing `C/worktrees/w2/HEAD`, `C/refs/heads/main`
   and `C/config` each fails with EROFS. All three files are byte-identical afterwards.
4. **Refusal unit tests.** One per §4 row, asserting the exact text and that no state directory was created.

## 6. Slices (both touch the trust boundary: supervised, Claude, merged by Joe or the advisor)

- **S1 (about 250 lines):** a pure `linked_worktree_git_write_set(main, worktree, lane)` that returns
  grants, pins and env, or the refusal. Contains the §4 text and the §5.4 tests. No mount changes.
- **S2 (about 300 lines):** wire S1 into `contained.rs:1267-1298` and the Claude settings
  (`containment.rs:927-1047`). Covers the host-created lane ref directory, the host import step,
  and tests §5.1 to §5.3. If S2 goes over 300 lines, split out the host import step.

## 7. Rejected alternatives

- `danger-full-access` or `--dangerously-bypass-approvals-and-sandbox`: this removes the boundary instead of scoping it.
- Making all of `C` writable: the lane could rewrite `C/config` (`core.hooksPath`, `core.fsmonitor`),
  hooks, and other worktrees' admin dirs, which is host code execution.
- Flat `C/refs/heads` with every other existing ref pinned read-only: a loose ref can still
  shadow a packed-only branch (e.g. `main` after `pack-refs`).
- Writable `C/objects`: an existing loose object or pack could be replaced (§2).
- Clone-only (always refuse worktrees): fails the no-origin adopter, which is the likely first-day case.
- Host commits for worktrees as well, as native Codex does today: this does not meet the AC
  "create its branch, commit and push from its worktree". It stays the fallback for native Codex.

## Open questions for the advisor

1. Is the local `aida-lane/<lane>/<branch>` name, with an unchanged remote branch name, acceptable for worktree lanes?
2. Should the lane-private object directory and host import go ahead, or should a writable `C/objects` minus `objects/pack` and `objects/info` be accepted as a known integrity risk?
3. Claude's sandbox: can an `allowWrite` on `A` and the lane ref directory sit under the BUG-1982 `<main>/.git` deny? The deny may win, which would mean narrowing the deny to named paths.
4. Measure on git ≥2.40 whether a refused tracking-ref update after `push` changes the exit status.
5. How does the lane get push credentials inside the boundary? This is out of this write set. Today the host publishes.
6. Which fallback did the adopter actually hit (no origin, posture, or the hand start)? S5 and a doctor check may cover it.
