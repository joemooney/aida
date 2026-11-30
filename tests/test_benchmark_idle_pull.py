"""Exercise the BUG-2589 timing and child IO gate against local Git refs."""
# trace:BUG-2589 | ai:codex
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


BENCH = Path(__file__).resolve().parents[1] / "scripts/benchmark_idle_pull.py"


class IdlePullGate(unittest.TestCase):
    def sample(self, action):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            env = {"HOME": directory, "PATH": f"{root}:/usr/bin:/bin", "AIDA_LOG": "debug"}

            def git(*args):
                subprocess.run(["git", *args], cwd=root, env=env, check=True, capture_output=True)

            git("init", "-b", "main")
            git("-c", "user.name=Test", "-c", "user.email=t@example.org",
                "commit", "--allow-empty", "-m", "initial")
            git("branch", "upstream")
            git("branch", "--set-upstream-to=upstream")
            stub = root / "aida"
            stub.write_text(
                '#!/bin/sh\nset -eu\n[ "$1" = pull ]\n[ -z "${AIDA_LOG+x}" ]\n'
                '[ "$AIDA_PULL_TIMING" = 1 ]\n'
                'echo "[pull] code fetch: finished after 0s"\n'
                'echo "[pull] store fetch/merge: finished after 0s"\n' + action + "\n"
            )
            stub.chmod(0o755)
            return subprocess.run(
                [sys.executable, BENCH, root], cwd=root, capture_output=True, text=True,
                env=env,
            )

    def test_idle(self):
        result = self.sample("true")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_child_io(self):
        result = self.sample("dd if=/dev/zero of=/dev/null bs=1M count=10 status=none")
        self.assertEqual(result.returncode, 1)
        count = int(result.stdout.split("rchar=")[1].split()[0])
        self.assertGreater(count, 8 << 20)

    def test_failed_pull(self):
        result = self.sample("exit 42")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("42", result.stderr)

    def test_moved_head(self):
        result = self.sample("git -c user.name=T -c user.email=t@example.org "
                             "commit --allow-empty -m moved")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("moved during this sample", result.stderr)


if __name__ == "__main__":
    unittest.main()
