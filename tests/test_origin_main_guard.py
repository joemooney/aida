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

    def test_rising_file_fails_even_when_another_falls(self):
        other = "aida-cli-lib/src/other.rs"
        result = self.run_guard({SOURCE: 1, other: 1}, {
            SOURCE: 'const BRANCHES: [&str; 2] = ["origin/main", "origin/main"];\n',
            other: "",
        })
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(SOURCE, result.stdout)
        self.assertIn("crate::default_branch", result.stdout)

    def test_falling_file_passes_and_suggests_lowering_baseline(self):
        result = self.run_guard({SOURCE: 2}, {SOURCE: LITERAL})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(SOURCE, result.stdout)
        self.assertIn("lower the baseline", result.stdout)

    def test_comment_only_lines_and_test_files_do_not_count(self):
        result = self.run_guard({SOURCE: 1}, {
            SOURCE: 'const BRANCH: &str = r#"https://host/origin/main"#;\n'
                    "   // origin/main\n"
                    "/// origin/main\n"
                    "/* nested /* comment */\n   origin/main\n*/\n",
            "aida-cli-lib/src/tests/example.rs": LITERAL,
            "aida-cli-lib/src/example_tests.rs": LITERAL,
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("lower the baseline", result.stdout)

    def test_new_file_with_a_literal_fails(self):
        result = self.run_guard({}, {SOURCE: LITERAL})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(SOURCE, result.stdout)
        self.assertIn("crate::default_branch", result.stdout)
