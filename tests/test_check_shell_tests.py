"""Exercise shell test coverage against small workflows and the repository."""
# trace:TASK-4435 | ai:codex
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/check-shell-tests.py"
CHECK = runpy.run_path(str(SCRIPT))


class ShellTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.workflows = self.root / ".github/workflows"
        self.workflows.mkdir(parents=True)
        (self.root / "tests").mkdir()

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True, capture_output=True)

    def schedule(self, steps, filename="ci.yml"):
        path = self.workflows / filename
        path.write_text("jobs:\n  build:\n    steps:\n" + steps)
        return CHECK["invocations"]([path])

    def test_runnable_commands(self):
        names = self.schedule("""      - run: |
          bash tests/test_one.sh
          ./tests/test_two.sh
          bash tests/test_three.sh || failed+=(test_three.sh)
          sh "./tests/test_four.sh" # quoted path
""")
        self.assertEqual(names, {"test_one.sh", "test_two.sh", "test_three.sh", "test_four.sh"})

    def test_comment_is_not_a_run(self):
        names = self.schedule("""      - run: |
          # bash tests/test_hidden.sh
          echo "bash tests/test_message.sh"
""")
        self.assertEqual(names, set())

    def test_a_line_that_is_not_run(self):
        hidden = "bash tests/test_hidden.sh"
        for before, after in (
            ("cat <<'EOF'", "EOF"),
            ("cat <<-EOF | tee x", "EOF"),
            ("echo start; if false; then echo skipped", "fi"),
            ("true && echo ok", ""),
            ("false || echo ok", ""),
            ("echo x | cat", ""),
            ("true & wait", ""),
            ("failed=(); if false; then echo skipped", "fi"),
            ("if false; then", "fi"),
            ("for x in; do", "done"),
            ("while false; do", "done"),
            ("case x in y)", ";; esac"),
            ("nobody() {", "}"),
            ("function nobody {", "}"),
            ("(false && ", ")"),
            ("false && \\", ""),
            ("false &&", ""),
            ("echo 'first", "'"),
            ("exit 0", ""),
        ):
            with self.subTest(before=before):
                body = ["bash tests/test_shown.sh", before, hidden, after]
                lines = "".join(f"          {line}\n" for line in body)
                names = self.schedule("      - run: |\n" + lines)
                self.assertEqual(names, {"test_shown.sh"})

    def test_a_test_behind_an_operator(self):
        for line in (
            "echo x; bash tests/test_hidden.sh",
            "false && bash tests/test_hidden.sh",
            "true || bash tests/test_hidden.sh",
            "echo x | bash tests/test_hidden.sh",
            "if false; then bash tests/test_hidden.sh; fi",
        ):
            with self.subTest(line=line):
                names = self.schedule(f"      - run: |\n          {line}\n")
                self.assertEqual(names, set())

    def test_simple_lines_before_a_test(self):
        names = self.schedule("""      - run: |
          failed=()
          export WHO="if CI"
          echo ";" 2>&1
          export MSG="one; two"
          if_ready --exit
          bash tests/test_one.sh || failed+=(test_one.sh)
""")
        self.assertEqual(names, {"test_one.sh"})

    def test_disabled_step(self):
        names = self.schedule("""      - if: ${{ false }}
        run: bash tests/test_disabled.sh
""")
        self.assertEqual(names, set())

    def test_disabled_job(self):
        path = self.workflows / "other.yaml"
        path.write_text("""jobs:
  disabled:
    if: false
    steps:
      - run: bash tests/test_disabled.sh
""")
        self.assertEqual(CHECK["invocations"]([path]), set())

    def test_missing_exception_file(self):
        errors = list(CHECK["problems"](set(), set(), {"test_old.sh": "old fixture"}))
        self.assertEqual(len(errors), 1)
        self.assertIn("test_old.sh", errors[0])
        self.assertIn("Remove", errors[0])

    def test_scheduled_exception(self):
        names = self.schedule("      - run: bash tests/test_old.sh\n")
        errors = list(CHECK["problems"](names, names, {"test_old.sh": "old fixture"}))
        self.assertEqual(len(errors), 1)
        self.assertIn("test_old.sh", errors[0])
        self.assertIn("Remove", errors[0])

    def test_new_tracked_test_without_a_step(self):
        self.git("init", "-q")
        for name in CHECK["KNOWN_RED"]:
            (self.root / "tests" / name).touch()
        (self.root / "tests/test_scheduled.sh").touch()
        self.schedule("      - run: bash tests/test_scheduled.sh\n", "other.yaml")
        self.git("add", ".")
        (self.root / "tests/test_untracked.sh").touch()
        (self.root / "tests/test_new.sh").touch()
        self.git("add", "tests/test_new.sh")
        result = subprocess.run(
            [sys.executable, str(SCRIPT)], cwd=self.root, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("tests/test_new.sh", result.stderr)
        self.assertIn("Add a runnable workflow step", result.stderr)
        self.assertEqual(len(result.stderr.splitlines()), 1)

    def test_repository(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT)], cwd=ROOT, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
