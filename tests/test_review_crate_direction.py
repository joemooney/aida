"""Negative fixtures for the aida-review dependency-direction guard; disposable trees only."""
# trace:TASK-HOME-2112 | ai:claude
import importlib.util
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "review_direction", Path(__file__).resolve().parents[1] / "scripts/check-review-crate-direction.py")
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)
CLEAN = {"aida-core": "", "aida-term": 'aida-core = "0.17"', "aida-review": 'aida-term = "0.17"',
         "aida-cli-lib": 'aida-review = "0.17"'}


class ReviewCrateDirectionTests(unittest.TestCase):
    def check(self, deps=None, sources=None, workspace=""):
        deps = {name: body for name, body in {**CLEAN, **(deps or {})}.items() if body is not None}
        files = {"Cargo.toml": f"[workspace]\nmembers = {sorted(deps)}\n{workspace}",
                 "aida-core/src/lib.rs": "", "aida-cli-lib/src/gate/mod.rs": "", **(sources or {})}
        for name, body in deps.items():
            table = "" if body.startswith("[") else "[dependencies]\n"
            files[f"{name}/Cargo.toml"] = f'[package]\nname = "{name}"\n{table}{body}\n'
        with tempfile.TemporaryDirectory() as tmp:
            for rel, text in files.items():
                if text is not None:
                    (Path(tmp) / rel).parent.mkdir(parents=True, exist_ok=True)
                    (Path(tmp) / rel).write_text(text)
            return guard.violations(Path(tmp))

    def test_repository_and_clean_fixture_pass(self):
        self.assertEqual(guard.violations(), [])
        self.assertEqual(self.check(), [])
        self.assertEqual(self.check(sources={"aida-core/src/a.rs": "// aida-review\nfn aida_review_x() {}\n"}), [])

    def test_gate_and_core_references_are_rejected(self):
        found = self.check(sources={"aida-cli-lib/src/gate/tests/x.rs": "fn f() {\n    aida_review::run();\n}\n"})
        self.assertEqual(found, ["aida-cli-lib/src/gate/tests/x.rs:2: aida-cli-lib/src/gate must not reference aida_review"])
        self.assertEqual(len(self.check(sources={"aida-core/tests/t.rs": "use aida_review as r;\n"})), 1)
        self.assertEqual(len(self.check(deps={"aida-core": '[dev-dependencies]\naida-review = "0.17"'})), 1)

    def test_review_reaching_cli_lib_is_rejected(self):
        for deps in ({"aida-review": 'aida-cli-lib = "0.17"'},
                     {"aida-review": '[dev-dependencies]\ncli = { package = "aida-cli-lib", version = "0.17" }'},
                     {"aida-review": "[target.'cfg(unix)'.build-dependencies]\naida-cli-lib = \"0.17\""},
                     {"aida-term": 'aida-cli-lib = "0.17"'}):
            self.assertIn("aida-review must not depend on aida-cli-lib, directly or through a workspace crate",
                          self.check(deps=deps), deps)

    def test_renames_and_missing_inventory_are_rejected(self):
        renamed = 'rv = { package = "aida-review", version = "0.17" }'
        self.assertEqual(len(self.check(deps={"aida-cli-lib": renamed})), 1)
        self.assertEqual(len(self.check(deps={"aida-cli-lib": "rv.workspace = true"},
                                        workspace=f"[workspace.dependencies]\n{renamed}\n")), 1)
        self.assertRaises(ValueError, self.check, deps={"aida-review": None})
        self.assertRaises(ValueError, self.check, sources={"aida-cli-lib/src/gate/mod.rs": None})
