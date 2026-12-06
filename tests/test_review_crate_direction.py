"""Exercise the review direction guard against disposable Cargo workspaces."""
# trace:TASK-HOME-2112 | ai:codex
import importlib.util
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "review_direction", Path(__file__).resolve().parents[1] / "scripts/check-review-crate-direction.py")
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)
PACKAGES = ["aida-core", "aida-review", "aida-cli-lib"]
CLI = 'aida-cli-lib = { path = "../aida-cli-lib" }'
REVIEW = 'aida-review = { path = "../aida-review" }'


class ReviewCrateDirectionTests(unittest.TestCase):
    def check(self, tables=None, gate="", workspace="", extra=None):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = {Path("Cargo.toml"): f"[workspace]\nresolver = '2'\nmembers = {PACKAGES}\n{workspace}",
                     guard.GATE / "mod.rs": gate, guard.ALLOWLIST: "", **(extra or {})}
            for name, body in {**dict.fromkeys(PACKAGES, ""), **(tables or {})}.items():
                files[f"{name}/Cargo.toml"] = f"[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n{body}"
                files[f"{name}/src/lib.rs"] = ""
            for relative, contents in files.items():
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(contents if isinstance(contents, bytes) else contents.encode())
            return guard.violations(root, locked=False)

    def test_resolved_edges_in_all_dependency_kinds(self):
        for table in ("dependencies", "dev-dependencies", "build-dependencies", "dev_dependencies",
                      "build_dependencies", "target.'cfg(windows)'.dev_dependencies",
                      "target.'cfg(windows)'.build-dependencies"):
            with self.subTest(table=table):
                dep = CLI.replace("aida-cli-lib = {", 'cli = { package = "aida-cli-lib",')
                self.assertEqual(self.check({"aida-review": f"[{table}]\n{dep}"}),
                                 ["aida-review must not depend on aida-cli-lib"])
        self.assertEqual(self.check({"aida-core": f"[dev-dependencies]\n{REVIEW}"}),
                         ["aida-core must not depend on aida-review"])

    def test_implicit_and_replaced_path_dependencies(self):
        helper = {"aida-review": '[dependencies]\nhelper = {path = "../helper"}', "helper": ""}
        manifest = "[package]\nname = 'helper'\nversion = '0.1.0'\n"
        replacement = {"replacement/Cargo.toml": f"{manifest}[dependencies]\n{CLI}",
                       ".cargo/config.toml": '[source.crates-io]\nreplace-with = "fixture"\n[source.fixture]\ndirectory = "vendor"',
                       "vendor/helper/Cargo.toml": manifest, "vendor/helper/src/lib.rs": "",
                       "vendor/helper/.cargo-checksum.json": '{"files":{},"package":null}',
                       "replacement/src/lib.rs": ""}
        for tables, workspace, files in [
            ({**helper, "helper": f"[dependencies]\n{CLI}"}, "", None),
            ({"aida-review": '[dependencies]\nhelper = "=0.1.0"'},
             '[replace]\n"helper:0.1.0" = {path = "replacement"}', replacement)]:
            with self.subTest(workspace=workspace):
                self.assertEqual(self.check(tables, workspace=workspace, extra=files),
                                 ["aida-review must not depend on aida-cli-lib"])

    def test_gate_uses_resolved_library_and_extern_names(self):
        tables = {"aida-review": '[lib]\nname = "review_lib"', "aida-cli-lib": f"[dependencies]\n{REVIEW}"}
        self.assertIn("forbidden reference to review_lib", self.check(tables, "use r#review_lib::Storage;")[0])
        tables["aida-cli-lib"] = tables["aida-cli-lib"].replace(
            "aida-review = {", 'rv = { package = "aida-review",')
        self.assertIn("forbidden reference to rv", self.check(tables, "extern crate rv;")[0])

    def test_source_loads_are_refused(self):
        files = {"aida-cli-lib/review.inc": "", "aida-cli-lib/src/review.inc": "use aida_review::Storage;"}
        for source in ('#[path = "review.inc"] mod review;',
                       'mod inner { #[path = "../../review.inc"] mod review; }',
                       '# /*gap*/ [ /*gap*/ path = "review.inc"] mod review;',
                       '#[cfg_attr(unix, cfg_attr(unix, path = "review.inc"))] mod review;',
                       'include /* outer /* nested */ gap */ ! ("../review.inc");',
                       'include!(concat!(env!("OUT_DIR"), "/generated.rs"));',
                       'include_str!("review.inc");', 'include_bytes!("review.inc");', 'use std::include as load;'):
            with self.subTest(source=source):
                self.assertEqual(self.check(gate=source, extra=files), [f"{guard.GATE}/mod.rs:1: unapproved source load"])

    def test_clean_fixture_and_binary_data(self):
        gate = '/* include!("x"); */ const S: &str = r#"#[path] aida_review"#; fn aida_review_x() {}'
        self.assertEqual(self.check(gate=gate, extra={guard.GATE / "data.bin": b"\xff\x00"}), [])
