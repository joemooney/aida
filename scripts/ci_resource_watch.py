"""Shared process watchdog for CI test commands."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time


def meminfo_mib(path='/proc/meminfo'):
    try:
        text = Path(path).read_text()
    except OSError:
        return {}
    return {k: int(v.split()[0]) // 1024 for k, v in (line.split(':', 1) for line in text.splitlines() if ':' in line)}


# trace:BUG-2871 | ai:codex
def oom_kills(path='/proc/vmstat'):
    """Kernel-wide count, used on dedicated runners with a memory floor."""
    try:
        for line in Path(path).read_text().splitlines():
            key, _, value = line.partition(' ')
            if key == 'oom_kill':
                return int(value)
    except (OSError, ValueError):
        pass
    return None


class ResourceWatch:
    """Fail a lane early, by name and cause, before the runner VM is reclaimed.

    A hosted runner that runs out of memory thrashes until GitHub kills it
    ("received a shutdown signal", exit 143) or the job hits its timeout.
    AIDA_CI_MEM_FLOOR_MIB: MemAvailable below it for STRIKES samples fails
    the lane. AIDA_CI_TEST_DEADLINE_SECS: fails it before the job timeout.
    Unset or 0 disables either check; the peak summary is printed regardless.
    trace:BUG-2768 | ai:claude
    """
    STRIKES = 3

    def __init__(self, shard, env=os.environ, clock=time.monotonic, meminfo=meminfo_mib):
        self.shard, self.clock, self.meminfo = shard, clock, meminfo
        self.floor = int(env.get('AIDA_CI_MEM_FLOOR_MIB') or 0)
        self.deadline = int(env.get('AIDA_CI_TEST_DEADLINE_SECS') or 0)
        self.start, self.low, self.min_avail, self.max_swap = clock(), 0, None, 0
        self.armed = bool(self.floor or self.deadline)

    def sample(self):
        """One sample; the failure cause, or None."""
        info = self.meminfo()
        avail = info.get('MemAvailable')
        if avail is not None:
            self.min_avail = avail if self.min_avail is None else min(self.min_avail, avail)
            self.max_swap = max(self.max_swap, info.get('SwapTotal', 0) - info.get('SwapFree', 0))
            self.low = self.low + 1 if self.floor and avail < self.floor else 0
        if self.low >= self.STRIKES:
            return (f'memory exhausted: MemAvailable {avail} MiB of {info.get("MemTotal")} MiB, '
                    f'under the {self.floor} MiB floor for {self.low} samples (swap used {self.max_swap} MiB)')
        return self.deadline_cause(self.clock(), 'still running')

    def deadline_cause(self, now, state):
        elapsed = now - self.start
        if self.deadline and elapsed >= self.deadline:
            return f'deadline: {state} after {int(elapsed)}s, past its {self.deadline}s budget'
        return None

    def poll_interval(self, period):
        if self.deadline:
            return min(period, max(0, self.deadline - (self.clock() - self.start)))
        return period

    def summary(self):
        return (f'# resource-watch {self.shard}: {int(self.clock() - self.start)}s, '
                f'min MemAvailable {self.min_avail} MiB, peak swap used {self.max_swap} MiB')


def run_watched(command, root, watch, period=5.0, *, stream=None, label=None, **popen):
    """(exit code, (stdout, stderr), failure cause) of command, killed in its own process group on a breach."""
    # Its own process group only when a check can kill it: unarmed (local)
    # runs stay in the terminal's group, so Ctrl+C still reaches cargo.
    before_oom = oom_kills() if watch.floor else None
    proc = subprocess.Popen(command, cwd=root, start_new_session=watch.armed, **popen)
    cause, done = [], threading.Event()

    def report(found, ending):
        cause.append(found)
        print(f'::error::CI ({label or watch.shard}): {found}{ending}', file=sys.stderr, flush=True)

    def guard():
        ticks = 0
        while not done.wait(watch.poll_interval(period)):
            found, ticks = watch.sample(), ticks + 1
            if ticks % 12 == 0:  # A reclaimed VM prints no summary; leave a trail.
                print(watch.summary(), flush=True)
            if found and not done.is_set():
                report(found, '; stopping the lane')
                # SIGTERM lets nextest stop its tests; SIGKILL whatever ignores it.
                for sig in (signal.SIGTERM, signal.SIGKILL):
                    try:
                        os.killpg(proc.pid, sig)
                    except ProcessLookupError:
                        return
                    if done.wait(10):
                        return
                return

    thread = threading.Thread(target=guard, daemon=True)
    thread.start()
    try:
        if stream is None:
            out = proc.communicate()
        else:
            stream(proc.stdout)
            proc.wait()
            out = (None, None)
        finished_at = watch.clock()
    except BaseException:  # A cancelled job must not leave the group running.
        if watch.armed:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        raise
    finally:
        done.set()
    thread.join()
    if not cause:
        found = watch.deadline_cause(finished_at, 'command finished')
        if not found and proc.returncode:
            after_oom = oom_kills() if before_oom is not None else None
            if after_oom is not None and after_oom > before_oom:
                found = 'memory exhausted: kernel OOM kill counter increased during the command'
            elif watch.armed and proc.returncode == -signal.SIGKILL:
                found = 'killed by SIGKILL, cause unknown'
        if found:
            report(found, '')
    return proc.returncode, out, cause[0] if cause else None
