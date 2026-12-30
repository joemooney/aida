"""Exercise the CI selector and the GitLab adapter with real diffs."""
# trace:BUG-3095 | ai:codex
import fnmatch
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml

from tests.test_gdma_ci import SELECTION, adapter

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ".github/workflows/ci.yml"
FILTERS = yaml.safe_load((ROOT / WORKFLOW).read_text())["jobs"]["build"]["steps"]
FILTERS = yaml.safe_load(next(step for step in FILTERS if step.get("id") == "paths")["with"]["filters"])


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
        self.assertEqual(docs, FILTERS["input_docs"])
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
                env = {"RUNNER": "github-hosted", "FULL_CI": str(full).lower(),
                       "INPUT_DOCS": str(inputs).lower(), "GITHUB_OUTPUT": str(output)}
                subprocess.run(["bash", "-ec", self.steps["changes"]["run"]], env=env, check=True)
                self.assertEqual(output.read_text(), f"full_ci={str(expected).lower()}\n")
                with patch.object(adapter, "ROOT", root):
                    self.assertEqual(adapter.full_ci(base, docs, skipped), expected)

    def test_gitlab_job_selects_the_tier(self):
        """The whole adapter on a real repository: which diffs reach a full-only step."""
        template = "aida-core/templates/commands/aida-advise.md"
        mark = {"if": "steps.changes.outputs.full_ci == 'true'", "run": "touch full-tier-ran"}
        job = {"strategy": {"matrix": {"shard": ["gates"]}}, "steps": [*SELECTION, mark]}
        for event in ("merge_request_event", "push"):
            for name, expected in ((template, True), ("README.md", True), ((Path("docs") / "plain.md").as_posix(), False)):
                with self.subTest(event=event, name=name), tempfile.TemporaryDirectory() as tmp:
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
                    (root / name).write_text("after")
                    git("commit", "-qam", "change")
                    environ = {"CI_PIPELINE_SOURCE": event}
                    if event == "push":
                        environ["CI_COMMIT_BEFORE_SHA"] = base
                    with patch.object(adapter, "ROOT", root):
                        self.assertEqual(adapter.main(["--lane", "gates"], environ=environ), 0)
                    self.assertEqual((root / "full-tier-ran").exists(), expected)
