"""Exercise the document scanner and the actual CI selector."""
# trace:BUG-3095 | ai:codex
import contextlib
import fnmatch
import io
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml

from tests.test_gdma_ci import SELECTION, adapter

ROOT = Path(__file__).resolve().parents[1]
GUARD = runpy.run_path(ROOT / "scripts/check-docs-inputs.py")
WORKFLOW = ".github/workflows/ci.yml"
# Paths inside the temporary repository, independent of the real docs inventory.
GUIDE = (Path("docs") / "guide.md").as_posix()
FILTERS = yaml.safe_load((ROOT / WORKFLOW).read_text())["jobs"]["build"]["steps"]
FILTERS = yaml.safe_load(next(step for step in FILTERS if step.get("id") == "paths")["with"]["filters"])


class DocumentInputs(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        self.write("crate/Cargo.toml")
        self.write(GUIDE)
        self.write("docs/sample.txt")
        self.policy()

    def policy(self, docs=("other/**",), full=None):
        filters = {"input_docs": list(docs), "full_ci": FILTERS["full_ci"] if full is None else full}
        step = {"id": "paths", "with": {"filters": yaml.safe_dump(filters)}}
        self.write(WORKFLOW, yaml.safe_dump({"jobs": {"build": {"steps": [step]}}}))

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
        self.policy([GUIDE])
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

    def test_root_documents(self):
        self.write("crate/lib.rs", 'let page = read("CONTRIBUTING.md");')
        self.write("tests/read.py", 'Path("CONTRIBUTING.md").read_text()')
        self.policy(["CONTRIBUTING.md"])
        self.write("CONTRIBUTING.md")
        self.scan(0)
        # Without a reader too, and for a new one.
        self.write("crate/lib.rs")
        self.write("tests/read.py")
        self.write("CHANGES.md")
        self.assertIn("repository root: uncovered CHANGES.md", self.scan(1))
        self.policy(["CHANGES.md"])
        self.assertIn("repository root: uncovered CONTRIBUTING.md", self.scan(1))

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
        self.assertIn("lines [], found 0, expected 1", self.scan(1, exceptions))

    def test_unknown_includes_fail(self):
        for arg in ('"missing.md"', 'path!()'):
            self.write("lib.rs", f'include_str!({arg});')
            self.assertIn("lib.rs:1: unresolved include", self.scan(1))

    def test_missing_filter(self):
        self.policy([])
        with self.assertRaisesRegex(SystemExit, "input_docs"):
            self.scan(1)

    def test_unreadable_excludes(self):
        for rules in ([], ["**"], ["**", "!bad*"], ["**", None]):
            with self.subTest(rules=rules), self.assertRaisesRegex(ValueError, "full_ci"):
                self.policy(full=rules)
                self.scan(1)

    def test_metadata_includes(self):
        for name in (".gitignore", "LICENSE"):
            self.write(name)
            self.write("lib.rs", f'include_str!("{name}");')
            self.assertIn(f"lib.rs:1: uncovered {name}", self.scan(1))
        self.policy(full=["**", "!other/**"])
        self.scan(0)

    def test_python_parts(self):
        for base, expr, target in [
            ('ROOT = Path(__file__).resolve().parent.parent', 'ROOT / "docs" / "guide.md"', GUIDE),
            ('ROOT = Path(__file__).resolve().parents[1]', '(ROOT / "docs" / "guide.md").read_text()', GUIDE),
            ('REPO = pathlib.Path(__file__).parents[1]', '(REPO / "docs" / "sample.txt").read_text()', "docs/sample.txt"),
            ('ROOT: Path = Path(__file__).resolve().parents[1]', '(ROOT / "docs" / "guide.md").read_text()', GUIDE),
            ('ROOT = Path(__file__).parents[1]', 'site = ROOT / "docs"\n(site / "guide.md").read_text()', GUIDE),
        ]:
            with self.subTest(expr=expr):
                self.write("tests/read.py", f"{base}\n{expr}")
                self.assertIn(f"tests/read.py:{2 + expr.count(chr(10))}: uncovered {target}", self.scan(1))

    def test_python_unknown_part(self):
        self.write("tests/read.py", "ROOT = Path(__file__).parents[1]\n\n(ROOT / name).read_text()")
        self.assertIn("note: tests/read.py:3: unresolved read 'ROOT / name'", self.scan(0))

    def test_bare_names_are_noted(self):
        for name, text in [
            ("crate/lib.rs", 'let page = helper("guide.md");'),
            ("tests/read.py", 'helper("guide.md")'),
            ("tests/read.sh", 'cat "guide.md"'),
            ("tests/read.sh", "cat guide.md"),
        ]:
            with self.subTest(name=name):
                self.write(name, text)
                self.assertIn(f"note: {name}:1: unresolved read 'guide.md'", self.scan(0))

    def test_shell_variables(self):
        for expr in (f'cat "$ROOT/{GUIDE}"', f'cat ${{ROOT}}/{GUIDE}', f'(cd "$HERE/../{GUIDE}")'):
            with self.subTest(expr=expr):
                self.write("tests/read.sh", f"set -e\n{expr}\n")
                self.assertIn(f"tests/read.sh:2: uncovered {GUIDE}", self.scan(1))
        self.scan(0, {("tests/read.sh", GUIDE): "file in a temporary folder"})
        # Without quotes too, but not in a comment.
        self.write("tests/read.sh", f"cat {GUIDE}\ngrep x ./{GUIDE}\ncat < {GUIDE}\n  # see {GUIDE}\n")
        output = self.scan(1)
        for line in (1, 2, 3):
            self.assertIn(f"tests/read.sh:{line}: uncovered {GUIDE}", output)
        self.assertNotIn("tests/read.sh:4", output)
        self.policy([GUIDE])
        self.scan(0)

    def test_rust_parts(self):
        root = 'Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()'
        for expr in (f'{root}.join("docs").join("guide.md")',
                     f'let base = {root};\nbase.join("docs")\n    .join("guide.md")',
                     'let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");\n'
                     'base.join("docs").join("guide.md")',
                     'let base: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");\n'
                     'base.join("docs").join("guide.md")'):
            with self.subTest(expr=expr):
                self.write("crate/lib.rs", expr)
                line = 2 if expr.startswith("let") else 1
                self.assertIn(f"crate/lib.rs:{line}: uncovered {GUIDE}", self.scan(1))

    def test_fixture_count(self):
        source = "review_blocking.rs"
        exceptions = {(source, GUIDE): (1, "mock review paths")}
        mock = f'at(class, Some("{GUIDE}"));'
        self.write(source, mock)
        self.scan(0, exceptions)
        self.write(source, f'{mock}\nstd::fs::read_to_string("{GUIDE}");')
        self.assertIn(f"{source}: {GUIDE} lines [1, 2], found 2, expected 1", self.scan(1, exceptions))
        self.write(source)
        self.assertIn(f"{source}: {GUIDE} lines [], found 0, expected 1", self.scan(1, exceptions))

    def test_nested_suites(self):
        read = f'open("{GUIDE}")'
        for name in ("scripts/tool/tests/test_it.py", "scripts/tool/tests/data/helper.py", "tools/test/run.py",
                     "ci/test_one.py"):
            with self.subTest(name=name):
                self.write(name, read)
                self.assertIn(f"{name}:1: uncovered {GUIDE}", self.scan(1))
                self.write(name)
        # Not a test: a script beside one, and what is delivered to other projects.
        self.write("scripts/tool/run.py", read)
        self.write("aida-core/templates/tests/test_it.py", read)
        self.scan(0)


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
                    "${{ github.event_name }}": "pull_request",
                    "${{ github.ref }}": "refs/pull/1/merge",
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
        self.assertEqual(docs, FILTERS["input_docs"])
        self.assertEqual(set(docs), GUARD["patterns"]((ROOT / WORKFLOW).read_text())[0])
        for path, expected in [
            ((Path("docs") / "plain.md").as_posix(), False),
            ("aida-core/templates/example.md", True),
            (".aida/discipline/example.md", True),
            ("CLAUDE.md", True),
        ]:
            result = subprocess.CompletedProcess([], 0, stdout=path.encode() + b"\0")
            with self.subTest(path=path), patch.object(adapter.subprocess, "run", return_value=result):
                self.assertEqual(adapter.full_ci("base", docs), expected)

    def test_real_diffs(self):
        docs = adapter.input_docs(self.steps["paths"])
        skipped = adapter.excludes(FILTERS)
        template = "aida-core/templates/commands/aida-advise.md"
        plain = Path("docs") / "plain.md"
        for paths, expected in [
            ([".gitignore"], True),
            (["docs/getting-started.md"], True),
            ([template], True),
            ([plain], False),
            ([plain, template], True),
        ]:
            with self.subTest(paths=paths), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)

                def git(*args):
                    return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

                git("init", "-q")
                git("config", "user.name", "Document tests")
                git("config", "user.email", "docs@example.invalid")
                for name in paths:
                    target = root / name
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text("before\n")
                git("add", "-f", ".")
                git("commit", "-qm", "base")
                base = git("rev-parse", "HEAD")
                for name in paths:
                    (root / name).write_text("after\n")
                git("commit", "-qam", "change")
                changed = git("diff", "--name-only", f"{base}...HEAD").splitlines()
                self.assertCountEqual(changed, map(str, paths))

                def matches(path, rules):
                    return any(fnmatch.fnmatchcase(path, rule) or
                               fnmatch.fnmatchcase(path, rule.removeprefix("**/")) for rule in rules)

                full = any(not matches(path, skipped) for path in changed)
                inputs = any(matches(path, FILTERS["input_docs"]) for path in changed)
                output = root / "output"
                for event, ref, selected in (
                        ("pull_request", "refs/pull/1/merge", expected),
                        ("push", "refs/heads/main", True),
                        ("push", "refs/heads/other", expected)):
                    env = {"EVENT": event, "REF": ref, "RUNNER": "github-hosted", "FULL_CI": str(full).lower(),
                           "INPUT_DOCS": str(inputs).lower(), "GITHUB_OUTPUT": str(output)}
                    self.assertEqual(set(self.steps["changes"]["env"]), set(env) - {"GITHUB_OUTPUT"})
                    output.write_text("")
                    subprocess.run(["bash", "-ec", self.steps["changes"]["run"]], env=env, check=True)
                    self.assertEqual(output.read_text(), f"full_ci={str(selected).lower()}\n", (event, ref))
                with patch.object(adapter, "ROOT", root):
                    self.assertEqual(adapter.full_ci(base, docs, skipped), expected)

    def test_gitlab_job_selects_the_tier(self):
        """The whole adapter on a real repository: which diffs reach a full-only step."""
        template = "aida-core/templates/commands/aida-advise.md"
        mark = {"if": "steps.changes.outputs.full_ci == 'true'", "run": "touch full-tier-ran"}
        job = {"strategy": {"matrix": {"shard": ["gates"]}}, "steps": [*SELECTION, mark]}
        for event, branch in (("merge_request_event", None), ("push", "other"), ("push", "main")):
            plain = (Path("docs") / "plain.md").as_posix()
            for name, moved, expected in ((template, None, True), ("README.md", None, True), (plain, None, False),
                                          (template, plain, True), (plain, (Path("docs") / "other.md").as_posix(), False)):
                with self.subTest(event=event, branch=branch, name=name, moved=moved), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)

                    def git(*args):
                        return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

                    for path, text in ((WORKFLOW, yaml.safe_dump({"jobs": {"build": job}})), (name, "before")):
                        (root / path).parent.mkdir(parents=True, exist_ok=True)
                        (root / path).write_text(text)
                    git("init", "-q")
                    git("config", "user.name", "Document tests")
                    git("config", "user.email", "docs@example.invalid")
                    git("add", "-f", ".")
                    git("commit", "-qm", "base")
                    base = git("rev-parse", "HEAD")
                    git("update-ref", "refs/remotes/origin/main", base)
                    if moved:
                        (root / moved).parent.mkdir(parents=True, exist_ok=True)
                        git("mv", name, moved)
                    else:
                        (root / name).write_text("after")
                    git("commit", "-qam", "change")
                    environ = {"CI_PIPELINE_SOURCE": event}
                    if event == "push":
                        environ.update(CI_COMMIT_BEFORE_SHA=base, CI_COMMIT_BRANCH=branch)
                    with patch.object(adapter, "ROOT", root):
                        self.assertEqual(adapter.main(["--lane", "gates"], environ=environ), 0)
                    self.assertEqual((root / "full-tier-ran").exists(), expected or branch == "main")
