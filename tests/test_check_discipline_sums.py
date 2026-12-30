# trace:BUG-3124 | ai:codex
from pathlib import Path
import hashlib
import subprocess
import tempfile
import unittest


class DisciplineSums(unittest.TestCase):
    def test_bug_3124_append_only(self):
        script = Path("scripts/check-discipline-sums.py").resolve()
        with tempfile.TemporaryDirectory() as root:
            def run(*args):
                return subprocess.run(["python3", script, *args], cwd=root,
                                      capture_output=True, text=True)

            templates = Path(root, "aida-core/templates")
            guide = templates / ".aida/discipline/sub/name.md"
            guide.parent.mkdir(parents=True)
            guide.write_bytes(b"old")
            inventory = templates / "discipline-known-sums.txt"
            self.assertEqual(run("--add").returncode, 0)
            old = inventory.read_text()
            self.assertEqual(old, hashlib.sha256(b"old\n").hexdigest() + " sub/name.md\n")
            guide.write_bytes(b"old\n\n")
            self.assertEqual(run().returncode, 0)
            self.assertEqual(run("--add").returncode, 0)
            self.assertEqual(inventory.read_text(), old)
            guide.write_bytes(b"new")
            missing = run()
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("python3 scripts/check-discipline-sums.py --add", missing.stderr)
            self.assertEqual(run("--add").returncode, 0)
            both = inventory.read_text()
            self.assertIn(old, both)
            self.assertEqual(run().returncode, 0)
            self.assertEqual(run("--add").returncode, 0)
            self.assertEqual(inventory.read_text(), both)
