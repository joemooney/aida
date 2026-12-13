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
    def test_vendor_path_and_store_type_import_are_detected(self):
        result = self.fixture({}, {ENGINE: """
            use other::{api::{Store as ProjectStore}};
            fn probe() {
                ::aida_core :: /* comment */ vendors :: settings();
                aida_core::store::load();
            }
        """})
        self.assertEqual(result.returncode, 1, result.stderr)
        for path in ("other::api::Store", "aida_core::vendors::settings", "aida_core::store::load"):
            self.assertIn(f"{ENGINE}: new restricted import or path {path}", result.stdout)

    # trace:TASK-HOME-2190.AC2 | ai:codex
    def test_disappeared_import_passes_with_shrink_hint(self):
        result = self.fixture({ENGINE: ["aida_core::store::Store"]}, {ENGINE: """
            /* nested /* comment */ use aida_core::store::Store; */
            const EXAMPLE: &str = r#"use aida_core::store::Store;"#;
            // use aida_core::store::Store;
        """})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{ENGINE}: aida_core::store::Store disappeared; shrink {BASELINE}", result.stdout)


if __name__ == "__main__":
    unittest.main()
