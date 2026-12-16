"""BUG-2788: the live-bwrap watchdog kills and names a hanging test.

A fake libtest binary stands in for the cargo-built one: `--list` prints its
tests, `--exact <name>` runs one. `hangs_forever` sleeps forever and leaves a
grandchild `sleep` in its process group. trace:BUG-2788 | ai:claude
"""
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import time
import unittest

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "ci-live-test-watchdog.py"

FAKE = r'''#!/usr/bin/env python3
import os, subprocess, sys, time
TESTS = {"mod::quick_ok": "ok", "mod::fails": "fail", "mod::hangs_forever": "hang"}
IGNORED = ["mod::ignored_one"]
args = sys.argv[1:]
if "--list" in args:
    names = IGNORED if "--ignored" in args else list(TESTS) + IGNORED
    filters = [a for a in args if not a.startswith("--") and a != "terse"]
    for n in names:
        if not filters or any(f in n for f in filters):
            print(n + ": test")
    sys.exit(0)
name = args[args.index("--exact") + 1]
print("running " + name, flush=True)
kind = TESTS[name]
if kind == "hang":
    child = subprocess.Popen(["sleep", "1000"])
    open(os.path.join(os.path.dirname(sys.argv[0]), "grandchild.pid"), "w").write(str(child.pid))
    print("SKIP? no: stalled inside bwrap", flush=True)
    time.sleep(10**6)
if kind == "fail":
    print("assertion failed: the failing test's own output", flush=True)
    print("test result: FAILED. 0 passed; 1 failed;")
    sys.exit(101)
print("test result: ok. 1 passed; 0 failed;")
'''


class WatchdogTest(unittest.TestCase):
    def setUp(self):
        self.dir = pathlib.Path(tempfile.mkdtemp())
        self.binary = self.dir / "fake-test-bin"
        self.binary.write_text(FAKE)
        self.binary.chmod(0o755)
        self.log = self.dir / "live.log"
        self.results = self.dir / "live.results"
        self.pid_file = self.dir / "grandchild.pid"

    def run_watchdog(self, *extra):
        cmd = [sys.executable, str(SCRIPT), "--binary", str(self.binary), "--log", str(self.log),
               "--results", str(self.results), *extra, "mod::"]
        started = time.monotonic()
        proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, timeout=60)
        return proc, time.monotonic() - started

    def assert_grandchild_killed(self):
        pid = int(self.pid_file.read_text())
        for _ in range(50):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            # A killed but unreaped child of an exited parent is reparented and reaped.
            stat = pathlib.Path(f"/proc/{pid}/stat")
            if stat.exists() and stat.read_text().split()[2] == "Z":
                return
            time.sleep(0.1)
        self.fail(f"grandchild sleep {pid} survived the kill")

    def test_hanging_test_is_killed_and_named_within_its_timeout(self):
        proc, elapsed = self.run_watchdog("--test-timeout", "2", "--overall-timeout", "30", "--jobs", "3")
        out = proc.stdout
        self.assertEqual(proc.returncode, 1, out)
        self.assertLess(elapsed, 15, out)
        self.assertIn("::error::test mod::hangs_forever exceeded its 2s timeout; killed", out)
        self.assertRegex(out, r"watchdog: running tests: .*mod::hangs_forever \(\d+s\)")
        # The log tail and the stalled test's own output are printed before failing.
        self.assertIn(f"lines of {self.log}:", out)
        self.assertIn("lines of mod::hangs_forever:\nrunning mod::hangs_forever", out)
        self.assertLess(out.index("exceeded its 2s timeout"), out.index("watchdog: 1 of 3 ok"))
        # A failed test's own output reaches the console, not only the log file.
        self.assertIn("lines of mod::fails:\nrunning mod::fails\n"
                      "assertion failed: the failing test's own output", out)
        self.assertEqual(self.results.read_text().splitlines(), [
            "failed mod::fails", "timeout mod::hangs_forever",
            "ignored mod::ignored_one", "ok mod::quick_ok"])
        self.assertIn("--- mod::hangs_forever: timeout", self.log.read_text())
        self.assert_grandchild_killed()

    def test_overall_deadline_kills_running_and_names_the_unstarted(self):
        proc, elapsed = self.run_watchdog("--test-timeout", "60", "--overall-timeout", "2", "--jobs", "1")
        out = proc.stdout
        self.assertEqual(proc.returncode, 1, out)
        self.assertLess(elapsed, 15, out)
        self.assertRegex(out, r"::error::overall 2s deadline passed with 1 running and \d+ not started")
        self.assertIn("timeout mod::hangs_forever", self.results.read_text())
        self.assert_grandchild_killed()

    def test_all_passing_selection_exits_zero(self):
        cmd_filter = ["--test-timeout", "5"]
        proc = subprocess.run([sys.executable, str(SCRIPT), "--binary", str(self.binary), "--log",
                               str(self.log), "--results", str(self.results), *cmd_filter, "quick_ok"],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=30)
        self.assertEqual(proc.returncode, 0, proc.stdout)
        self.assertEqual(self.results.read_text(), "ok mod::quick_ok\n")

    def test_zero_match_filter_fails(self):
        proc = subprocess.run([sys.executable, str(SCRIPT), "--binary", str(self.binary), "--log",
                               str(self.log), "--results", str(self.results), "no_such_test"],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=30)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("no tests match", proc.stdout)


# A fake `cargo`: it runs the `--config target.'cfg(all())'.runner=[...]` runner
# on the fake test binary from a package directory with the env cargo adds,
# as real `cargo test` does. The binary's test fails without that env and cwd.
FAKE_CARGO = r'''#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
cfg = args[args.index("--config") + 1]
key, _, value = cfg.partition("=")
assert key == "target.'cfg(all())'.runner", key
pkg = os.environ["FAKE_PKG_DIR"]
os.chdir(pkg)
env = dict(os.environ, CARGO="/fake/cargo", CARGO_MANIFEST_DIR=pkg, FROM_CARGO_CONFIG_ENV="1")
runner = json.loads(value)
os.execve(runner[0], runner + [os.environ["FAKE_TEST_BIN"]], env)
'''

NEEDS_CARGO_ENV = r'''#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
if "--list" in args:
    if "--ignored" not in args:
        print("mod::needs_cargo_env: test")
    sys.exit(0)
ok = (os.environ.get("CARGO") == "/fake/cargo" and os.environ.get("FROM_CARGO_CONFIG_ENV") == "1"
      and os.getcwd() == os.environ["FAKE_PKG_DIR"] and os.environ.get("CALLER_ENV") == "kept")
print("env and cwd as cargo runs it:", ok)
print("test result: ok. 1 passed;" if ok else "test result: FAILED. 0 passed; 1 failed;")
sys.exit(0 if ok else 101)
'''


class CargoEnvTest(unittest.TestCase):
    def test_each_test_runs_with_the_binary_cwd_and_env_cargo_uses(self):
        d = pathlib.Path(tempfile.mkdtemp()).resolve()
        (d / "bin").mkdir()
        (d / "pkg").mkdir()
        for name, body in (("bin/cargo", FAKE_CARGO), ("test-bin", NEEDS_CARGO_ENV)):
            (d / name).write_text(body.replace("#!/usr/bin/env python3", f"#!{sys.executable}", 1))
            (d / name).chmod(0o755)
        # An explicit environment: the fake cargo comes first on PATH.
        env = {"PATH": os.pathsep.join([str(d / "bin"), "/usr/bin", "/bin"]),
               "FAKE_PKG_DIR": str(d / "pkg"), "FAKE_TEST_BIN": str(d / "test-bin"), "CALLER_ENV": "kept"}
        proc = subprocess.run([sys.executable, str(SCRIPT), "--cargo-test-args", "-p fake --lib",
                               "--log", str(d / "log"), "--results", str(d / "res"), "needs_cargo_env"],
                              cwd=d, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, timeout=30)
        self.assertEqual(proc.returncode, 0, proc.stdout)
        self.assertIn("watchdog: 1 of 1 ok", proc.stdout)
        self.assertEqual((d / "res").read_text(), "ok mod::needs_cargo_env\n")


class WorkflowStepTest(unittest.TestCase):
    def test_live_bwrap_step_has_a_15_minute_timeout_and_uses_the_watchdog(self):
        text = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
        step = re.search(r"- name: Live bwrap OS-wrap confinement gate\n(.*?)\n      - name:", text, re.S).group(1)
        self.assertRegex(step, r"\n        timeout-minutes: 15\n")
        self.assertEqual(step.count("scripts/ci-live-test-watchdog.py"), 2)
        self.assertNotIn("cargo test -p", step)
        self.assertIn("AIDA_REQUIRE_BWRAP_LIVE=1 AIDA_REQUIRE_CODEX_CONTAINMENT_LIVE=1", step)
        self.assertIn("SKIP (bwrap unavailable)", step)

    def test_live_bwrap_step_reuses_the_prebuilt_test_binaries(self):
        # BUG-2792: the step directly before builds exactly the gate's cargo
        # selections with hosted-runner line tables in both gate steps,
        # so the link fits in memory and the gate compiles nothing; the gate
        # refuses a rebuild and prints memory and disk first.
        # trace:BUG-2792 | ai:claude
        workflow = yaml.safe_load((ROOT / ".github" / "workflows" / "ci.yml").read_text())
        steps = workflow["jobs"]["build"]["steps"]
        names = [s.get("name") for s in steps]
        gate_at = names.index("Live bwrap OS-wrap confinement gate")
        prebuild, gate = steps[gate_at - 1], steps[gate_at]
        self.assertEqual(prebuild.get("name"), "Build live bwrap test binaries")
        self.assertEqual(prebuild["if"], gate["if"])
        lib_lane = steps[names.index("Build aida binary for lib unit tests")]
        run_tests = steps[names.index("Run tests")]
        cache = steps[names.index("Cache Rust dependencies")]
        self.assertEqual(
            lib_lane["env"]["CARGO_PROFILE_DEV_DEBUG"],
            "${{ runner.environment != 'self-hosted' && '0' || 'full' }}",
        )
        self.assertEqual(
            run_tests["env"]["CARGO_PROFILE_DEV_DEBUG"],
            "${{ startsWith(matrix.shard, 'lib-') && runner.environment != 'self-hosted' && '0' || 'full' }}",
        )
        self.assertIn("(startsWith(matrix.shard, 'lib-') && '-lib-nodebug')", cache["with"]["shared-key"])
        # Identical env in both steps, or the gate rebuilds. Plain-text cargo
        # output, or the no-recompile grep never matches. trace:TASK-3971 | ai:claude
        env = {
            "CARGO_PROFILE_DEV_DEBUG": "${{ runner.environment != 'self-hosted' && 'line-tables-only' || 'full' }}",
            "CARGO_TERM_COLOR": "never",
        }
        self.assertEqual(prebuild.get("env"), env)
        self.assertEqual(gate.get("env"), env)
        built = re.findall(r"^cargo test (.+) --no-run$", prebuild["run"], re.M)
        gated = re.findall(r"--cargo-test-args '([^']+)'", gate["run"])
        self.assertEqual(built, gated)
        self.assertEqual(len(gated), 2)
        self.assertIn("free -m; df -h .", gate["run"])
        self.assertIn("free -m; df -h .", prebuild["run"])
        self.assertEqual(gate["run"].count('| tee'), 2)
        self.assertIn("Compiling aida-(core|cli-lib) ", gate["run"])

    def test_live_bwrap_no_recompile_guard_matches_plain_but_not_colored_output(self):
        # TASK-3971: the gate's own grep pattern trips on a plain cargo
        # "Compiling" line and misses the ANSI-colored one, which is why the
        # step sets CARGO_TERM_COLOR=never. trace:TASK-3971 | ai:claude
        workflow = yaml.safe_load((ROOT / ".github" / "workflows" / "ci.yml").read_text())
        steps = workflow["jobs"]["build"]["steps"]
        gate = next(s for s in steps if s.get("name") == "Live bwrap OS-wrap confinement gate")
        patterns = re.findall(r"""grep -nE '([^']+)' "\$cargo_log\"""", gate["run"])
        self.assertEqual(len(patterns), 1, gate["run"])

        def guard_fires(line):
            return subprocess.run(
                ["grep", "-nE", patterns[0]], input=line + "\n", text=True,
                stdout=subprocess.DEVNULL,
            ).returncode == 0

        self.assertTrue(guard_fires("   Compiling aida-core v0.16.0 (/x)"))
        self.assertTrue(guard_fires("   Compiling aida-cli-lib v0.16.0 (/x)"))
        self.assertFalse(guard_fires("   Compiling aida-cli v0.16.0 (/x)"))
        self.assertFalse(guard_fires("\x1b[1m\x1b[32m   Compiling\x1b[0m aida-core v0.16.0 (/x)"))


if __name__ == "__main__":
    unittest.main()
