"""Run on a settled primary checkout: python3 scripts/benchmark_idle_pull.py STORE.

STORE is the active orphan-store checkout. The 8 MiB logical and 1 MiB
storage budgets (per direction) are provisional limits for BUG-2589.
"""
# trace:BUG-2589 | ai:codex
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import time


def snapshot(store):
    def ref(path, name):
        return subprocess.check_output(
            ["git", "-C", path, "rev-parse", "--verify", name], text=True
        ).strip()

    return ref(".", "HEAD"), ref(".", "@{upstream}"), ref(store, "HEAD")


def counters():
    return {
        key: int(value)
        for key, value in (line.split(":") for line in Path("/proc/self/io").read_text().splitlines())
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("store")
    store = parser.parse_args().store
    before = snapshot(store)
    if before[0] != before[1]:
        parser.error("code HEAD must match its upstream")
    # Linux charges waited-for children to the parent, including nested Git
    # commands. Keep Git snapshot probes outside the measured interval.
    with tempfile.TemporaryFile(mode="w+b") as log:
        env = dict(os.environ, AIDA_PULL_TIMING="1")
        env.pop("AIDA_LOG", None)
        initial = counters()
        start = time.monotonic()
        result = subprocess.run(
            ["aida", "pull"],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        elapsed = time.monotonic() - start
        final = counters()
        log.seek(0)
        phases = set()
        for raw in log:
            line = raw.decode(errors="replace").rstrip()
            print(line)
            for phase in ("code fetch", "store fetch/merge"):
                if f"[pull] {phase}: finished after " in line:
                    phases.add(phase)
    limits = dict(rchar=8 << 20, wchar=8 << 20, read_bytes=1 << 20, write_bytes=1 << 20)
    print(f"elapsed={elapsed:.3f}s (limit <10s)")
    within_budget = elapsed < 10
    for key, limit in limits.items():
        delta = final[key] - initial[key]
        print(f"{key}={delta} bytes (limit {limit})")
        within_budget &= delta <= limit
    result.check_returncode()
    if len(phases) != 2:
        parser.exit(1, "missing code or store fetch timing in this sample\n")
    if before != snapshot(store):
        parser.exit(1, "code, upstream or store moved during this sample\n")
    return 0 if within_budget else 1


if __name__ == "__main__":
    raise SystemExit(main())
