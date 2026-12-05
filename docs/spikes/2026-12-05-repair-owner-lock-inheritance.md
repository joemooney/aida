<!-- trace:SPIKE-716 | ai:codex -->

# Repair owner-lock descriptor inheritance

SPIKE-716 examines whether the proposed per-lease lock K can establish that a
retained conflict-repair worker has exited. The source baseline is
`d0f141ded4dfa2e216f3ba8ae035b5cf6336b0da`, verified against the advertised
`origin/main` on 2026-12-05.

## Finding

An inherited K is unsuitable as a common worker-death signal across these
launch paths. AIDA's contained path drops unrelated descriptors before vendor
execution. A path that passes K through to descendants can keep the lock held
after the worker exits. Every duplicate of the same open file description can
also release the lock explicitly while the worker still lives. A hold therefore
cannot distinguish the worker from a surviving descendant, and successful lock
acquisition cannot establish that a worker with a duplicate has exited.
[Linux flock(2)](https://man7.org/linux/man-pages/man2/flock.2.html)

The repair fix in `db12a82c7473` (#4607) addresses S3. It checks the launch route
before reservation and rolls back the failed attempt's own reservation when the
tree is gone and no child spawned. On the pinned baseline, the repair journal
still rejects a matching reservation without prior-owner death evidence. S3
leaves the S1 liveness question open.
[Repair journal](../../aida-cli-lib/src/repair_journal.rs#L572)

## Spawn paths and descendants

The vendor measurements below come from the original **S1 SPIKE REPORT** on
BUG-2761 (2026-11-25 23:01:38 UTC, baseline `a387b7e8`).
Source observations use the December baseline. K is hypothetical in production
on that baseline. “Held after exit” refers to the inherited copy, after closing
the launcher's copy and observing worker exit.

| Path | K survives? | Held after worker exit? | Holder and evidence |
| --- | --- | --- | --- |
| AIDA bwrap containment | No for an unrelated K | No through this route | The launcher marks descriptors ≥3 close-on-exec and clears the flag only for the named launch descriptors. The host helper passes an explicit descriptor list. The original probe reproduced descriptor omission with a proxy. [Rust pre-exec](../../aida-cli-lib/src/launch/contained.rs#L2155), [host helper](../../aida-cli-lib/src/containment/contained_host.py#L692), [Linux close_range(2)](https://man7.org/linux/man-pages/man2/close_range.2.html) |
| Plain headless | Yes in an exec proxy given an inheritable descriptor | Released after the last close in the worker-only proxy. A surviving helper retained it. | Worker or inheriting descendant. The current holder capture writes a receipt on its own close-on-exec pipe and does not sweep unrelated FDs. [Headless dispatch](../../aida-cli-lib/src/session/headless.rs#L2878), [holder capture](../../aida-core/src/proc_identity.rs#L597) |
| Codex native sandbox | Observed through the bwrap exec boundary on codex-cli 0.167.0. Final sandboxed tool exec remains unverified. | Possible if a sandboxed descendant receives K and outlives the worker. Duration unmeasured. | Codex and its sandbox launch chain through bwrap. The original trace stopped at namespace setup. |
| Claude headless | Yes into Claude. The sampled Bash tool did not receive K. | Released within the next four-second poll after Claude exited. | Claude only in the original sample, with Claude sandboxing disabled. Sandboxed Claude and MCP children remain unverified. |
| Cargo, rustc and jobserver | The scratch build's rustc wrapper received K. The jobserver in that run used a pipe and had no separate daemon. | Released after the sampled build. | Cargo and the sampled wrapper while active. The wrapper was a proxy for an sccache client. |
| sccache-server | Inferred if the client inherits K and spawns a server that keeps it. | Possible for the lifetime of that server. Live retention and frequency remain unmeasured. | A newly spawned server could hold K. The original seat denied its socket creation. The helper proxy below demonstrates the general lifetime mechanism. |
| Git fsmonitor daemon | Unknown | Unknown | The original Git 2.43 host reported that its built-in daemon was unsupported. The result applies to that host configuration. |

## Reproduce the Linux lock behavior

Run the following in a Linux shell. It uses a temporary lock file. The worker
passes K to a helper that blocks on a pipe. The probe uses an independent open
file description for each acquisition attempt. An exit status of zero means
all three assertions passed.

```python
import fcntl
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

worker_code = """
import subprocess
import sys

lock, release_read = map(int, sys.argv[1:])
subprocess.Popen(
    [
        sys.executable, "-c", "import os, sys; os.read(int(sys.argv[1]), 1)",
        str(release_read),
    ],
    pass_fds=(lock, release_read),
)
"""

with tempfile.TemporaryDirectory() as scratch:
    path = Path(scratch) / "owner.lock"

    def locked():
        with path.open("r+b") as probe:
            try:
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            return False

    release_read, release_write = os.pipe()
    try:
        with path.open("x+b") as owner:
            fcntl.flock(owner, fcntl.LOCK_EX)
            fd = owner.fileno()
            subprocess.run(
                [sys.executable, "-c", worker_code, str(fd), str(release_read)],
                pass_fds=(fd, release_read), check=True, timeout=5,
            )
        assert locked(), "helper should retain K after worker and launcher close"
    finally:
        os.close(release_write)
        os.close(release_read)

    deadline = time.monotonic() + 5
    while locked() and time.monotonic() < deadline:
        time.sleep(0.01)
    assert not locked(), "K should be available once the helper closes its copy"

    with path.open("r+b") as owner:
        fcntl.flock(owner, fcntl.LOCK_EX)
        fd = owner.fileno()
        subprocess.run(
            [sys.executable, "-c",
             "import fcntl, sys; fcntl.flock(int(sys.argv[1]), fcntl.LOCK_UN)",
             str(fd)],
            pass_fds=(fd,), check=True, timeout=5,
        )
        assert not locked(), "duplicate unlocked K while the owner is still live"

print("helper retained K; final close released K; duplicate unlocked live K")
```

For the vendor evidence, see the original BUG-2761 comment's strace commands
and timed polls. Its scratch fixtures were lane-local. A host follow-up can
supply the missing end-to-end rows by running a disposable worker with K on a
known FD and tracing `execve,close,close_range,fcntl,ioctl`. Match the lock
inode and device in each process's `/proc/<pid>/fd` and inspect its
`fdinfo`. Probe independently with `flock -n -E 1 "$lock" true` while the
worker is alive and after reaping it. Record 0 as acquired, 1 as contention,
and other statuses as measurement errors. Compare cold and already running
sccache servers and record the sample count and duration before drawing
conclusions about frequency. Exercise sandboxed Codex and Claude on a host
that admits those paths, and exercise fsmonitor where it is supported.

## Decision for the advisor

The advisor's S1 signoff names a supervisor-held lock with a heartbeat as the
fallback. The original spike also measured a per-lane holder that kept K
outside the worker and released it after direct worker exit while a
grandchild survived. The advisor should decide which evidence is required for
release and whether the lifecycle boundary is the direct worker or the whole
process tree. If the latter is required, a supervisor lock alone leaves
descendant quiescence unverified. The lease and journal schema implications
remain part of the advisor's architecture review.
