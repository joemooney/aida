# trace:BUG-3141 | ai:codex
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SHARED = ("reserved-paths.toml", "review-rules.toml", "regen-check-map.toml")


def ignored(root):
    paths = [f".aida/{name}" for name in SHARED]
    result = subprocess.run(["git", "check-ignore", "--no-index", *paths],
                            cwd=root, capture_output=True, text=True)
    if result.returncode != 1:
        result.check_returncode()
    return result.stdout.splitlines()


class SharedFiles(unittest.TestCase):
    def test_repository(self):
        self.assertEqual(ignored(ROOT), [])
        tracked = subprocess.check_output(
            ["git", "ls-files", ".aida/web-sessions.sqlite3"], cwd=ROOT)
        self.assertEqual(tracked, b"")

    def test_missing_exception(self):
        with tempfile.TemporaryDirectory() as root:
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            rules = (ROOT / ".gitignore").read_text()
            Path(root, ".gitignore").write_text(rules.replace("!.aida/review-rules.toml\n", ""))
            self.assertEqual(ignored(root), [".aida/review-rules.toml"])
