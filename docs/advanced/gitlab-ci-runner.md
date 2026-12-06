# GitLab mirror CI runner — host setup

The self-hosted GitLab mirror (`gitlab.joemooney.com`, project `ai/aida`) runs
its pipeline on a single docker-executor runner. Since STORY-1216 the pipeline
is **incremental**: nothing is downloaded per job, the checkout persists
between jobs, and cargo's target dir lives on the host. This page is the
host-side recipe that `.gitlab-ci.yml` assumes.

## 1. Builder image (`ci/Dockerfile`)

Toolchain, `clippy` + `rustfmt`, `cargo-nextest`, the cross targets and the apt packages the
workspace needs are baked into one image. Build it on the runner host:

```bash
sudo podman build -t localhost/aida-ci:1.92-2 -f ci/Dockerfile ci/
```

`.gitlab-ci.yml` references `localhost/aida-ci:1.92-2` and the runner is
configured with `pull_policy = ["if-not-present"]`, so the image is used from
the host's podman store — no registry, no per-run pull. When you change the
Dockerfile (new Rust pin, new apt package) **bump the tag** in both places so
a stale local image is never reused silently.

## 2. Persistent checkout + cargo cache

Two host directories are mounted into every job container:

| Host path                     | In container | Purpose |
|-------------------------------|--------------|---------|
| `/var/cache/aida-ci/builds`   | `/builds`    | the git checkout persists → `GIT_STRATEGY: fetch` is a fetch, not a clone |
| `/var/cache/aida-ci/cache`    | `/ci-cache`  | `CARGO_HOME` (registry) + `CARGO_TARGET_DIR` persist → incremental builds |

Create them once:

```bash
sudo mkdir -p /var/cache/aida-ci/builds /var/cache/aida-ci/cache
```

The GitLab `cache:` block is gone — the zip/unzip round-trip of a multi-GB
`target/` was itself minutes per job.

## 3. Runner config (`/etc/gitlab-runner/config.toml`)

```toml
concurrent = 2

[[runners]]
  executor = "docker"
  [runners.docker]
    image = "localhost/aida-ci:1.92-2"
    pull_policy = ["if-not-present"]
    volumes = ["/cache",
               "/var/cache/aida-ci/builds:/builds",
               "/var/cache/aida-ci/cache:/ci-cache"]
```

`concurrent = 2` on purpose: the box has 6 cores, and more slots only pile up
cold builds (the 2026-09-18 validation hit load 45 with eight slots). Each slot
pairs its persistent checkout with `/ci-cache/target-v2-$CI_CONCURRENT_ID`.
Keeping targets slot-local matters: Cargo fingerprints contain source paths,
so sharing one target between the runner's `concurrent-0` and `concurrent-1`
checkout roots made the slots repeatedly recompile each other's crates. The
separate `verify` and `test` jobs can use both slots without that churn.

Incremental state is never removed by rustc once its crate hash stops being
used, so each builder job first runs `ci/prune-target-cache` on its own slot:
incremental crate directories unused for 7 days are removed, then the least
recently used ones while the slot exceeds 60 GiB, and, as a last resort, the
whole slot is cleared if it still exceeds the cap. Only that slot's job can
hold the slot, so the prune never races a build. Tune it with the
`AIDA_CI_CACHE_MAX_AGE_DAYS` and `AIDA_CI_CACHE_SLOT_CAP_GIB` CI variables.
On the runner host, `aida doctor check disk-headroom` (and the scheduled
disk-headroom guard) reports `/var/cache/aida-ci` once it exceeds 150 GiB;
set `[doctor.disk_headroom] ci_cache_dir` and `ci_cache_max_gib` (0 disables)
to change that.
<!-- trace:TASK-3910 | ai:claude -->

The guard also lists top-level directories outside `target-v2-*` and their
sizes when their combined size exceeds `ci_cache_stale_warn_gib` (default 10,
in `[doctor.disk_headroom]`). This report requires a complete scan within the
walk budget and leaves the cache untouched.
<!-- trace:TASK-HOME-2124 | ai:codex -->

The pipeline sets `GIT_CLEAN_FLAGS: none`. The checkout and Cargo target are
deliberately persistent, and cleaning the checkout caused Cargo to recompile
unchanged workspace crates after GitLab refreshed their mtimes. Build outputs
are in `/ci-cache/target-v2-*`, not the checkout. The `v2` namespace discarded
artifacts produced by the original unsafe blanket hash-to-time scheme. If the
runner workspace ever needs
a clean reset, stop the runner and clean that project's directory explicitly
rather than putting an unconditional clean back on every pipeline.

GitLab Runner still performs a forced checkout even without `git clean`, which
can refresh tracked-file and directory mtimes. Before each builder job,
`ci/restore-git-mtimes` compares the new checkout with the last checkout whose
verify job succeeded in that slot-local target directory. The success marker is
written only after every verify command passes; GitLab Runner recreates the
repository metadata, so its reflog is not durable enough for this purpose.
Changed paths retain their fresh checkout time so Cargo must rebuild them;
unchanged regular files and directories receive a deterministic past mtime
derived from their Git blob or tree ID. Directories matter because
Cargo recursively watches paths such as `aida-core/templates/`; restoring only
file mtimes still reruns that crate's build script after every forced checkout.
On an exact-SHA retry the helper also normalizes `.git/HEAD` and `.git/index`,
which are watched by the CLI build-stamp script. This is intentionally not a
blanket hash-to-time transform: giving a changed file an older synthetic mtime
can make Cargo incorrectly reuse stale output.

Gotchas learned the hard way:

- `gitlab-runner register` run as your user writes `~/.gitlab-runner/config.toml`;
  the systemd service reads `/etc/gitlab-runner/config.toml`. Register with
  `sudo`, or copy the `[[runners]]` block across. The service hot-reloads.
- Docker on this host is the podman shim (`/var/run/docker.sock` →
  `/run/podman/podman.sock`); the docker executor works because the service
  runs as root. There is no `docker` group.
- A push to the mirror's `main` no longer runs the merge gates. Each GitHub
  merge mirrors to `main` after GitHub CI already passed on that commit, so
  re-running verify / test / bwrap-confinement there only duplicated it and
  competed with MR pipelines and implementer lanes for this host's disk. The
  `main` pipeline is **nightly** instead (see section 4). The gate jobs are
  `interruptible: true` and the workflow sets
  `auto_cancel: on_new_commit: interruptible`, so a new push to an MR cancels
  the previous run of that MR.
- The merge-hold gate job (`aida-merge-hold-gate`, included from
  `aida-core/templates/gitlab-ci-merge-hold-gate.yml`) is alpine-based with
  `needs: []` and no cache, so it runs in seconds regardless of the above.

## 4. Nightly `main` pipeline (one-time setup)

The merge gates (verify, test, bwrap-confinement) run for:

- merge-request pipelines (unchanged);
- scheduled pipelines on the default branch (`$CI_PIPELINE_SOURCE == "schedule"`);
- manual runs from the UI (`$CI_PIPELINE_SOURCE == "web"`, CI/CD > Pipelines >
  Run pipeline).

A plain push to `main` runs none of them. Release jobs still run on `vN` tags.

Create the schedule once in the GitLab UI: **CI/CD > Schedules > New schedule**,
interval pattern daily (for example `0 3 * * *`, pick an hour when no
implementer lanes run), target branch `main`, active. Nothing in the
repository creates it.

<!-- trace:TASK-B6B1278890774EF993D2EBC327862470-141 | ai:claude -->

<!-- trace:STORY-1216 | ai:claude -->
<!-- trace:TASK-1274 | ai:codex -->
