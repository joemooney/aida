# AIDA Storage Modes

**Setup/storage review**: 29 October 2026. Start with the [operator guide](../operator-setup.md); backend-specific legacy details remain scoped below.

<!-- trace:TASK-B6B1278890774EF993D2EBC327862470-112 | ai:codex -->

AIDA's recommended deployment is **git-canonical with a SQLite read cache**. Other modes exist for backwards compatibility (legacy single-file YAML / standalone SQLite). The PostgreSQL backend was removed after v0.17.0; see [PostgreSQL (removed)](#postgresql-removed). This document explains all options and how to choose.

## TL;DR

```
Default:                                      aida init
                                              → orphan branch + cache view

Multi-repo workspace (one store, many repos): aida init --sibling

Legacy SQLite-canonical (deprecated):         aida init --centralized
```

---

## Overview

| Mode | IDs | Offline? | Multi-user? | Status |
|------|-----|----------|-------------|--------|
| [Git worktree (default)](#git-worktree-default) | Clone-local IDs; global IDs require enrollment | Yes | Yes (via git) | **Recommended** |
| [Git sibling](#git-sibling-repo) | Clone-local IDs; global IDs require enrollment | Yes | Yes (via git) | Recommended for multi-repo |
| [PostgreSQL](#postgresql-removed) | — | — | — | Removed after v0.17.0 |
| [Legacy SQLite](#legacy-sqlite-deprecated) | `FR-001` | Yes (solo) | Limited | Deprecated |
| [Legacy YAML](#legacy-yaml-deprecated) | `FR-001` | Yes (solo) | No | Deprecated |

---

## Git Worktree (default)

**Best for**: Solo developers and teams alike. The default for `aida init`.

```bash
cd my-project
git init       # if not already a git repo
aida init
```

**How it works**:
- Requirements live on an orphan git branch named `aida-store` (separate history from your code)
- One YAML file per requirement: `objects/<TYPE>/000/SPEC-ID.yaml`
- A worktree at `.aida-store/` (gitignored) is the live working copy
- A SQLite read cache at `.aida/cache.db` (gitignored, derived; bounded reads can report stale context) projects summary fields for fast list/filter/search
- Writes persist through the git-canonical backend and its derived cache. Cache freshness is checked against store revisions; bounded reads may label stale/deferred/busy context rather than promise a synchronous full rebuild.
- Default WORK clones allocate UUID-bound, per-type node-local IDs. Only an explicitly enrolled HOME clone may consume global blocks or promote IDs; cached blocks and shared metadata are not authority. These are clone allocation names, not privacy profiles or physical locations.
- Clone-local identity, counters and transport policy are shared by linked worktrees through the common Git directory. Store history, the cache and local operational evidence have different recovery and backup requirements.
- Read the [allocation and transport reference](../cli/07-project-setup.md) for source-backed policy and limitations; do not assume a pull/push automatically promotes IDs or provides a future hierarchical allocation/sharing protocol.

**Files**:
```
myproject/
├── .git/                                  ← code branch (main, etc.)
├── .aida/
│   ├── config.toml                        ← distributed-mode marker
│   └── cache.db                           ← SQLite read cache (gitignored)
├── .aida-store/                           ← worktree of aida-store branch (gitignored)
│   ├── metadata.yaml
│   └── objects/
│       ├── FR/000/FR-<node-uuid>-001.yaml
│       └── EPIC/000/EPIC-<node-uuid>-001.yaml
└── (your code)
```

**Sync to remote**:
```bash
cd .aida-store && git push -u origin aida-store
# Or via aida helper:
aida db sync --pull --push
```

**New developer setup**:
```bash
git clone <repo>
cd <repo-directory>
aida init                                  # or: aida node acquire; establish this clone before creating specs
aida list                                  # attaches available store history; inspect freshness labels
```

---

## Git Sibling Repo

**Best for**: Multi-repo workspaces where multiple code repos share one requirements store.

```bash
cd my-workspace
aida init --sibling --registry-remote git@github.com:org/aida-registry.git
```

**How it works**:
- The store lives in `../aida-store/` as a separate git repo, not as an orphan branch in your code repo
- The cache and canonical-store distinction still applies. Use `--attach` with the configured store path to join an existing sibling store without reseeding it; inspect allocation and transport for this exact attachment.

**Files**:
```
workspace/
├── code-repo-1/
│   ├── .aida/config.toml          ← points to ../aida-store
│   └── .aida/cache.db
├── code-repo-2/
│   ├── .aida/config.toml          ← points to ../aida-store
│   └── .aida/cache.db
└── aida-store/                    ← shared requirements (own git repo)
```

---

## PostgreSQL (removed)

Releases up to v0.17.0 could keep the store in a PostgreSQL database. That support was removed. Any command given a `postgres://` or `postgresql://` address with `--file` stops with an error that names v0.17.0, and so does `aida db migrate --from postgres` / `--to postgres`. The error never repeats the address.

To keep data that is still in a PostgreSQL database, export it once with the v0.17.0 binary, the last release with the support. Giving that release the address with `--file` does **not** work: it takes the address for a folder name. Name the database in a project registry file instead. Prepare the folder; type the address when asked:

```bash
# bash, with the v0.17.0 binary, outside any AIDA project
umask 077 && mkdir pg-export && cd pg-export &&
read -rsp 'PostgreSQL address: ' addr && echo &&
printf 'projects:\n  old:\n    path: "%s"\n    description: old\n' "$addr" > registry.yaml && unset addr
```

When `registry.yaml` is there, run the export:

```bash
AIDA_REGISTRY_PATH="$PWD/registry.yaml" aida -p old db migrate --from postgres --to yaml --output requirements.yaml
# or --to sqlite --output requirements.db
```

Type the address at the prompt, for example `postgres://user:password@host:5432/aida`. It is not shown and does not enter the shell history. If the password holds a double quote or a backslash, percent-encode it, as in any such address. `mkdir` stops the steps if `pg-export` already exists. `umask 077` stays in force in this shell, so only you can read `registry.yaml` and the exported file.

Before you retire the database, compare the number of specs: `SELECT count(*) FROM requirements;` in `psql` against the `Requirements:` line of `aida --file requirements.yaml db info`. Then delete `registry.yaml`, which holds the address and its password; delete it also when the export fails. Use `requirements.yaml` with the current release.

---

## Legacy SQLite (deprecated)

**Status**: Deprecated. `aida init --centralized` prints a warning. Use git-canonical instead.

```bash
# Only if you really need it:
aida init --centralized
# Creates requirements.db (SQLite, single file)
```

**Why it exists**: Pre-EPIC-1-001 default. Single SQLite file with optimistic locking; the pre-commit hook auto-exports to `requirements.yaml` for diffable history.

**Why you shouldn't use it for new projects**: No distributed support, no offline-friendly conflict resolution, no agent-readable per-object YAML, single point of contention for writes. The git-canonical store gives you all the same single-machine ergonomics plus everything else.

---

## Legacy YAML (deprecated)

**Status**: Deprecated. The standalone `requirements.yaml` mode predates SQLite-canonical and predates git-canonical by a wider margin.

**Why you shouldn't use it**: A monolithic YAML file forces full reload + full rewrite for every operation; concurrent edits can conflict. The git-canonical store gives you per-object YAML files (still diffable, with conflict handling for concurrent edits) plus the cache for query speed.

---

## Comparison Matrix

The separate `aida-web` project provides the dashboard and server.

| Feature | Git Worktree | Git Sibling | Legacy SQLite | Legacy YAML |
|---------|------|--------|-------------|-------------|
| **Default in `aida init`** | ✅ | --sibling | --centralized | (no longer offered) |
| **Concurrent writes** | Yes (per-file in git) | Yes (per-file in git) | Limited (file lock) | No |
| **Offline capable** | ✅ | ✅ | ✅ (solo) | ✅ (solo) |
| **Agent-readable YAML** | ✅ | ✅ | (yaml export only) | ✅ |
| **Cache-accelerated queries** | ✅ | ✅ | ❌ | ❌ |
| **Git history per object** | ✅ | ✅ | ❌ | ❌ |
| **Merge conflicts** | Rare (per-file) | Rare (per-file) | N/A | Frequent (monolithic file) |
| **Web dashboard** | Separate `aida-web` | Separate `aida-web` | Separate `aida-web` | Separate `aida-web` |
| **Multi-repo workspace** | ❌ | ✅ | ❌ | ❌ |
| **Node-namespaced IDs** | ✅ (`FR-<node-uuid>-001`) | ✅ (`FR-<node-uuid>-001`) | ❌ | ❌ |
| **Agreed short IDs (merge gate)** | Enrolled HOME only | Enrolled HOME only | ❌ | ❌ |
| **Setup complexity** | Trivial (`aida init`) | One extra flag | Trivial (`--centralized`) | Trivial (manual) |
| **Max practical scale** | ~100K reqs | ~100K reqs | ~100K reqs | ~500 reqs |

---

## Migration

```bash
# Export legacy backend → git-canonical store (one-time, idempotent)
aida db export-git -o aida-store

# Migrate between legacy backends (still works for backwards compat)
aida db migrate --from yaml --to sqlite
```

A first-class `aida db migrate --to git-canonical` command for legacy SQLite/YAML projects is planned but not yet shipped. For now, use `aida db export-git -o aida-store` followed by `aida init` (which creates the `.aida/config.toml` distributed marker).

---

## Choosing the Right Mode

```
Start here
    │
    ├── New project? → aida init  (git worktree, default)
    │
    ├── Multiple code repos sharing requirements?
    │       → aida init --sibling  (git sibling repo)
    │
    └── Existing project on legacy SQLite/YAML?
            → Continue using it (deprecated, still works)
            → Or migrate: aida db export-git -o aida-store && aida init
```

For most projects: `aida init` and don't think about it.

---

## Combining Modes

The git store is the canonical write-of-record; external systems can be derived projections.

**Git store + GitHub Issues sync**:
```bash
aida init
aida github config --repo org/project
aida github push FR-1-001       # creates GitHub issue from requirement
aida github pull                # imports GitHub issues as requirements
```

**Git store + GitLab / Jira sync**: same pattern via `aida gitlab` and `aida jira` subcommands (require corresponding feature flags).

### Allocation retry and duplicate-ID safeguards

The online store-allocation retry budget defaults to three attempts. Set a positive `[store.allocation] retry_max = N` in `.aida/config.toml` to change it. This is a retry control; it does not grant a WORK clone HOME allocation authority.

Store synchronization checks for duplicate `SPEC-ID` claims. If different objects claim the same ID, AIDA refuses to continue and prints recovery guidance rather than silently discarding one object's content. Preserve both objects and follow that guidance before retrying synchronization.
