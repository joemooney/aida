import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
GUARD = ROOT / "scripts/check-review-imports.py"
BASELINE = Path("scripts/review-imports-baseline.json")
ENGINE = "aida-core/src/review_engine.rs"
PREPARE = "aida-cli-lib/src/review_prepare.rs"
PREPARE_CHILD = "aida-cli-lib/src/review_prepare/nested/helper.rs"


class ReviewImportsGuard(unittest.TestCase):
    def run_guard(self, root):
        return subprocess.run(
            [sys.executable, str(GUARD)], cwd=root, capture_output=True, text=True,
        )

    def fixture(self, baseline, sources):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, content in {BASELINE: json.dumps(baseline), **sources}.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
            return self.run_guard(root)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    def test_real_tree_passes(self):
        result = self.run_guard(ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # trace:TASK-HOME-2190.AC2 | ai:codex
    def test_new_store_import_in_copy_fails(self):
        baseline = json.loads((ROOT / BASELINE).read_text(encoding="utf-8"))
        engine = (ROOT / ENGINE).read_text(encoding="utf-8")
        result = self.fixture(baseline, {ENGINE: engine + "\nuse crate::store::load;\n"})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"{ENGINE}: new restricted import or path crate::store::load", result.stdout)

    # trace:TASK-HOME-2190.AC2 | ai:codex
    def test_new_launch_import_in_nested_module_fails(self):
        result = self.fixture({}, {PREPARE_CHILD: "use crate::{\n launch::{Runner as ReviewRunner}};"})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"{PREPARE_CHILD}: new restricted import or path crate::launch::Runner", result.stdout)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_vendor_and_store_paths_are_detected(self):
        result = self.fixture({}, {ENGINE: """
            use aida_core::{storage::Storage as ReviewStorage};
            use crate::storage::Storage;
            fn probe() {
                ::aida_core :: /* comment */ vendors :: settings();
                aida_core::store::load();
            }
        """})
        self.assertEqual(result.returncode, 1, result.stderr)
        for path in ("aida_core::storage::Storage as ReviewStorage [use]",
                     "crate::storage::Storage [use]",
                     "aida_core::vendors::settings [qualified]",
                     "aida_core::store::load [qualified]"):
            self.assertIn(f"{ENGINE}: new restricted import or path {path}", result.stdout)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_crate_root_storage_reexport_is_detected(self):
        result = self.fixture({}, {PREPARE: """
            use crate::Storage;
            use aida_core::Storage as CoreStorage;
        """})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"{PREPARE}: new restricted import or path crate::Storage [use]", result.stdout)
        self.assertIn(f"{PREPARE}: new restricted import or path aida_core::Storage as CoreStorage [use]",
                      result.stdout)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_unrelated_store_imports_pass(self):
        result = self.fixture({}, {ENGINE: """
            mod by_key { pub(super) struct Store; }
            use self::by_key::Store;
            use other::{api::{Store as ProjectStore}};
        """})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_macro_token_trees_pass(self):
        result = self.fixture({}, {PREPARE: """
            macro_rules! tokens { () => { use crate::Storage; } }
            const LABEL: &str = stringify!(use crate::launch::review_runner);
            const NESTED: &str = std::stringify!({ [use aida_core::storage;] });
        """})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # trace:TASK-4400 | ai:codex
    def test_unicode_macro_name_skips_token_data(self):
        result = self.fixture({}, {PREPARE: """
            macro_rules! probe_é { ($($data:tt)*) => { () } }
            fn probe() {
                probe_é!(use crate::launch::review_runner);
                probe_e\u0301!(use aida_core::storage);
            }
        """})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # trace:TASK-4400 | ai:codex
    def test_raw_keyword_identifiers_pass(self):
        result = self.fixture({}, {PREPARE: """
            mod r#use { pub fn r#match() -> u8 { 1 } }
            fn probe() -> u8 { r#use::r#match() }
        """})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # trace:TASK-4400 | ai:codex
    def test_scanner_error_reports_source_line_without_traceback(self):
        result = self.fixture({}, {PREPARE: "// heading\n\nuse crate::launch"})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"{PREPARE}:3: scanner error:", result.stderr)
        self.assertIn("missing ';' after use declaration", result.stderr)
        self.assertNotIn("Traceback", result.stdout + result.stderr)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_path_children_are_scanned_with_their_declared_module_context(self):
        child = "aida-cli-lib/src/review_finder_bundle.rs"
        grandchild = "aida-cli-lib/src/other/leaf.rs"
        runner = "crate::launch::review_runner::RunnerCall"
        result = self.fixture({child: {"use": [runner]}}, {
            PREPARE: """
                #[path = r#"review_finder_bundle.rs"#]
                #[cfg(test)]
                pub(crate) mod finder_bundle;
            """,
            child: f"""
                use {runner};
                #[path = "other/leaf.rs"]
                mod leaf;
                use super::super::Storage;
            """,
            grandchild: "use super::super::super::vendors::review_runner::ReviewVendor;",
        })
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"{child}: new restricted import or path crate::Storage (via super::super::Storage) [use]",
                      result.stdout)
        self.assertIn(f"{grandchild}: new restricted import or path crate::vendors::review_runner::ReviewVendor",
                      result.stdout)
        self.assertNotIn("disappeared", result.stdout)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_relative_imports_fail_even_when_absolute_import_is_baselined(self):
        runner = "crate::launch::review_runner::RunnerCall"
        result = self.fixture({PREPARE: {"use": [runner]}}, {PREPARE: f"""
            use {runner};
            use super::launch::review_runner::RunnerCall as AlternateRunnerCall;
            mod nested {{
                use super::super::Storage;
            }}
        """})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"{PREPARE}: new restricted import or path {runner} "
                      "(via super::launch::review_runner::RunnerCall) as AlternateRunnerCall [use]",
                      result.stdout)
        self.assertIn("crate::Storage (via super::super::Storage) [use]", result.stdout)

    # trace:TASK-HOME-2190.AC1 | ai:codex
    # trace:TASK-4400 | ai:codex
    def test_qualified_reference_does_not_allow_an_import(self):
        path = "crate::launch::review_runner::passthrough_bwrap"
        result = self.fixture({PREPARE: {"qualified": [path]}}, {PREPARE: f"""
            fn probe() {{
                use {path};
                {path}(&bin);
            }}
        """})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout.splitlines(),
                         [f"{PREPARE}: new restricted import or path {path} [use]"])

    # trace:TASK-HOME-2190.AC2 | ai:codex
    def test_disappeared_import_passes_with_shrink_hint(self):
        result = self.fixture({ENGINE: {"use": ["aida_core::store::Store"]}}, {ENGINE: """
            /* nested /* comment */ use aida_core::store::Store; */
            const EXAMPLE: &str = r#"use aida_core::store::Store;"#;
            // use aida_core::store::Store;
        """})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{ENGINE}: aida_core::store::Store disappeared; shrink {BASELINE}", result.stdout)


if __name__ == "__main__":
    unittest.main()
