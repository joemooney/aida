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
CLI_EDGE = "aida-review must not depend on aida-cli-lib, directly or through a workspace crate"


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
            self.assertIn(CLI_EDGE, self.check(deps=deps), deps)

    def test_legacy_dependency_tables_are_rejected(self):
        for table in ("dev_dependencies", "build_dependencies", "target.'cfg(unix)'.dev_dependencies"):
            found = self.check(deps={"aida-review": f'[{table}]\naida-cli-lib = {{ path = "../aida-cli-lib" }}'})
            self.assertEqual(found, [CLI_EDGE], table)

    def test_implicit_path_members_are_followed(self):
        def helper(dep):
            return {"helper/Cargo.toml": f'[package]\nname = "helper"\n[dependencies]\n{dep}\n'}
        direct, inherited = {"aida-review": 'helper = { path = "../helper" }'}, {"aida-review": "helper.workspace = true"}
        shared = '[workspace.dependencies]\nhelper = { path = "helper" }\n'
        patched = '[patch.crates-io]\nhelper = { path = "helper" }\n'
        bad = helper('aida-cli-lib = { path = "../aida-cli-lib" }')
        self.assertEqual(self.check(direct, bad), [CLI_EDGE])
        self.assertEqual(self.check(inherited, bad, shared), [CLI_EDGE])
        self.assertEqual(self.check({"aida-review": 'helper = "1"'}, bad, patched), [CLI_EDGE])
        self.assertEqual(self.check(direct, helper('aida-core = { path = "../aida-core" }')), [])

    def test_explicitly_loaded_sources_are_scanned(self):
        gate, use = "aida-cli-lib/src/gate", "pub use aida_review::Storage;\n"
        for load, target in (('#[path = "review.inc"] mod review;', f"{gate}/review.inc"),
                             ('#[path = "../x.inc"]\nmod review;', "aida-cli-lib/src/x.inc"),
                             ('#[cfg_attr(unix, path = "../x.rs")] mod review;', "aida-cli-lib/src/x.rs"),
                             ('include!("../x.inc");', "aida-cli-lib/src/x.inc")):
            files = {f"{gate}/mod.rs": load, target: use}
            self.assertEqual(self.check(sources=files), [f"{target}:1: {gate} must not reference aida_review"], load)
            self.assertEqual(self.check(sources={**files, target: "fn ok() {}\n"}), [], load)
        self.assertEqual(len(self.check(sources={"aida-core/src/lib.rs": 'include!("x.inc");', "aida-core/src/x.inc": use})), 1)
        for load in ('include!(concat!("x", ".inc"));', '#[path = "missing.rs"] mod m;'):
            self.assertIn("cannot be followed", "".join(self.check(sources={f"{gate}/mod.rs": load})), load)

    def test_review_loading_gate_sources_is_rejected(self):
        for crate in ("aida-review", "aida-term"):
            for load in ('#[path = "{}"] mod g;', 'include!("{}");'):
                source = {f"{crate}/src/lib.rs": load.format("../../aida-cli-lib/src/gate/mod.rs")}
                self.assertIn(f"must stay inside {crate}", "".join(self.check(sources=source)), source)
        quoted = '// #[path = "gone.rs"]\nconst S: &str = "include!(\\"gone.rs\\")"; const Q: char = \'"\';\n'
        inside = {"aida-review/src/lib.rs": quoted + '#[path = "a.inc"] mod a;', "aida-review/src/a.inc": ""}
        self.assertEqual(self.check(sources=inside), [])

    def test_renames_and_missing_inventory_are_rejected(self):
        renamed = 'rv = { package = "aida-review", version = "0.17" }'
        self.assertEqual(len(self.check(deps={"aida-cli-lib": renamed})), 1)
        self.assertEqual(len(self.check(deps={"aida-cli-lib": "rv.workspace = true"},
                                        workspace=f"[workspace.dependencies]\n{renamed}\n")), 1)
        self.assertRaises(ValueError, self.check, deps={"aida-review": None})
        self.assertRaises(ValueError, self.check, sources={"aida-cli-lib/src/gate/mod.rs": None})
