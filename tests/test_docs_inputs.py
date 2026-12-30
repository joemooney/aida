"""Exercise the document scanner and the actual CI selector."""
# trace:BUG-3095 | ai:codex
import contextlib
import io
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml

from tests.test_gdma_ci import adapter

ROOT = Path(__file__).resolve().parents[1]
GUARD = runpy.run_path(ROOT / "scripts/check-docs-inputs.py")
WORKFLOW = ".github/workflows/ci.yml"
# Paths inside the temporary repository, independent of the real docs inventory.
GUIDE = (Path("docs") / "guide.md").as_posix()


class DocumentInputs(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        self.write("crate/Cargo.toml")
        self.write(GUIDE)
        self.write("docs/sample.txt")
        self.write("CLAUDE.md")
        self.write(WORKFLOW, "  input_docs:\n    - 'other/**'\n")

    def write(self, name, body=""):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body)
        subprocess.run(["git", "add", "--", name], cwd=self.root, check=True)

    def scan(self, expected, fixtures=None):
        log = io.StringIO()
        with contextlib.redirect_stdout(log), contextlib.redirect_stderr(log):
            code = GUARD["check"](self.root, fixtures or {})
        self.assertEqual(code, expected, log.getvalue())
        return log.getvalue()

    def test_multiline_include_and_coverage(self):
        self.write("crate/src/lib.rs", f'\ninclude_str!(\n    "../../{GUIDE}"\n);')
        output = self.scan(1)
        self.assertIn("crate/src/lib.rs:2", output)
        self.assertIn(f"- '{GUIDE}'", output)
        self.write(WORKFLOW, f'  input_docs:\n    - "{GUIDE}"\n')
        self.scan(0)

    def test_manifest_and_directory(self):
        self.write("crate/src/lib.rs", '''
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"), "/../docs/", "sample.txt",
            ));
        ''')
        self.assertIn("docs/sample.txt", self.scan(1))
        self.write("crate/src/lib.rs", 'include_dir!("../../docs");')
        output = self.scan(1)
        for name in (GUIDE, "docs/sample.txt"):
            self.assertIn(name, output)

    def test_test_reads(self):
        self.write("tests/read.py", f"open('{GUIDE}')")
        self.write("tests/read.sh", 'cat "../docs/sample.txt"')
        output = self.scan(1)
        self.assertIn("tests/read.py:1", output)
        self.assertIn("tests/read.sh:1", output)

    def test_bare_name_needs_root_in_same_statement(self):
        self.write("lib.rs", 'let dir = repo_root(); read("CLAUDE.md");')
        self.scan(0)
        for root in ('repo_root()', 'workspace_root()', 'env!("CARGO_MANIFEST_DIR")'):
            with self.subTest(root=root):
                self.write("lib.rs", f'read({root}\n.join("CLAUDE.md"));')
                self.assertIn("CLAUDE.md", self.scan(1))
        self.write("lib.rs")
        self.write("tests/read.py", 'Path(__file__).parent.parent / "CLAUDE.md"')
        self.scan(1)

    def test_untracked_fixture_is_only_a_note(self):
        untracked = Path("docs") / "temp.md"
        (self.root / untracked).touch()
        self.write("lib.rs", f'write("{untracked}", "");')
        log = self.scan(0)
        self.assertIn("lib.rs:1", log)
        self.assertIn("1 unresolved read", log)

    def test_stale_exception(self):
        exceptions = {("lib.rs", GUIDE): "sample output"}
        self.write("lib.rs", f'write("{GUIDE}", "");')
        self.scan(0, exceptions)
        self.write("lib.rs")
        self.assertIn("unused fixture", self.scan(1, exceptions))

    def test_unknown_includes_fail(self):
        for arg in ('"missing.md"', 'path!()'):
            self.write("lib.rs", f'include_str!({arg});')
            self.assertIn("lib.rs:1: unresolved include", self.scan(1))

    def test_missing_filter(self):
        self.write(WORKFLOW, "  full_ci:\n    - '**'\n")
        with self.assertRaisesRegex(SystemExit, "input_docs"):
            self.scan(1)


class Selection(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflow = yaml.safe_load((ROOT / WORKFLOW).read_text())
        cls.steps = {s.get("id"): s for s in workflow["jobs"]["build"]["steps"]}

    def test_selection(self):
        step = self.steps["changes"]
        cases = [
            ("true", "false", "github-hosted", "true"),
            ("false", "true", "github-hosted", "true"),
            ("false", "", "github-hosted", "true"),
            ("", "false", "github-hosted", "true"),
            ("false", "false", "self-hosted", "true"),
            ("false", "false", "github-hosted", "false"),
        ]
        for full, docs, runner, expected in cases:
            with self.subTest(full=full, docs=docs, runner=runner), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "output"
                values = {
                    "${{ runner.environment }}": runner,
                    "${{ steps.paths.outputs.full_ci }}": full,
                    "${{ steps.paths.outputs.input_docs }}": docs,
                }
                env = {key: values[value] for key, value in step["env"].items()}
                env["GITHUB_OUTPUT"] = str(output)
                subprocess.run(["bash", "-ec", step["run"]], env=env, check=True)
                self.assertEqual(output.read_text(), f"full_ci={expected}\n")

    def test_adapter_uses_same_filters(self):
        docs = adapter.input_docs(self.steps["paths"])
        self.assertEqual(set(docs), GUARD["patterns"]((ROOT / WORKFLOW).read_text()))
        for path, expected in [
            ((Path("docs") / "plain.md").as_posix(), False),
            ("aida-core/templates/example.md", True),
            (".aida/discipline/example.md", True),
            ("CLAUDE.md", True),
        ]:
            result = subprocess.CompletedProcess([], 0, stdout=path.encode() + b"\0")
            with self.subTest(path=path), patch.object(adapter.subprocess, "run", return_value=result):
                self.assertEqual(adapter.full_ci("base", docs), expected)
