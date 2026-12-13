import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


GUARD = Path(__file__).resolve().parents[1] / "scripts/check-origin-main.py"
SOURCE = "aida-cli-lib/src/command.rs"
LITERAL = 'const BRANCH: &str = "origin/main";\n'


class OriginMainGuard(unittest.TestCase):
    def run_guard(self, counts, sources):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            (root / "scripts/origin-main-baseline.json").write_text(json.dumps(counts))
            for name, content in sources.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content)
            return subprocess.run(
                [sys.executable, str(GUARD)], cwd=root, capture_output=True, text=True,
            )

    # trace:TASK-HOME-2181.AC1 | ai:codex
    def test_rising_file_fails_even_when_another_falls(self):
        other = "aida-cli-lib/src/other.rs"
        result = self.run_guard({SOURCE: 1, other: 1}, {
            SOURCE: 'const BRANCHES: [&str; 2] = ["origin/main", "origin/main"];\n',
            other: "",
        })
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(SOURCE, result.stdout)
        self.assertIn("crate::default_branch", result.stdout)

    # trace:TASK-HOME-2181.AC1 | ai:codex
    def test_falling_file_passes_and_suggests_lowering_baseline(self):
        result = self.run_guard({SOURCE: 2}, {SOURCE: LITERAL})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(SOURCE, result.stdout)
        self.assertIn("lower the baseline", result.stdout)

    def test_comment_only_lines_and_test_files_do_not_count(self):
        test_only = "aida-cli-lib/src/isolated/tests.rs"
        result = self.run_guard({SOURCE: 1, "test_only": [test_only]}, {
            SOURCE: 'const BRANCH: &str = r#"https://host/origin/main"#;\n'
                    "   // origin/main\n"
                    "/// origin/main\n"
                    "/* nested /* comment */\n   origin/main\n*/\n",
            "aida-cli-lib/src/tests/example.rs": LITERAL,
            "aida-cli-lib/src/example_tests.rs": LITERAL,
            test_only: LITERAL,
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("lower the baseline", result.stdout)

    def test_new_file_with_a_literal_fails(self):
        result = self.run_guard({}, {SOURCE: LITERAL})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(SOURCE, result.stdout)
        self.assertIn("crate::default_branch", result.stdout)

    def test_production_module_with_test_prefix_is_checked(self):
        module = "aida-cli-lib/src/test_runner.rs"
        result = self.run_guard({}, {
            "aida-cli-lib/src/lib.rs": "mod test_runner;\n",
            module: LITERAL,
        })
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(module, result.stdout)
        self.assertIn("crate::default_branch", result.stdout)


if __name__ == "__main__":
    unittest.main()
