"""Behavioral tests for SARIF relatedLocations jump links in Review Workbench (STORY-HOME-925).
trace:STORY-b6b1278890774ef993d2ebc327862470-925 | ai:antigravity
"""
import json
import re
import shutil
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WORKBENCH_HTML = ROOT / "aida-cli-lib/src/review_workbench.html"


def extract_script(html: str) -> str:
    matches = re.findall(r"<script[^>]*>(.*?)</script>", html, re.S)
    assert matches, "no <script> block found in review_workbench.html"
    return max(matches, key=len)


class TestStoryHome925RelatedLocations(unittest.TestCase):
    def test_related_locations_html_escapes_and_encodes_editor_uri(self):
        node = shutil.which("node")
        if not node:
            raise unittest.SkipTest("node executable not available on PATH")
        script = extract_script(WORKBENCH_HTML.read_text(encoding="utf-8"))
        rel_start = script.index("function renderRelatedLocationsHtml(")
        rel_end = script.index("function openFileInPrDiff(")
        ed_start = script.index("function editorUriFor(")
        ed_end = script.index("function dismissRequiresReason(")
        harness = f"""
const app = {{ projectRoot: "/home/dev/my repo", editorScheme: "vscode" }};
function escapeHtml(s) {{
  return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;");
}}
{script[ed_start:ed_end]}
{script[rel_start:rel_end]}
const emptyHtml = renderRelatedLocationsHtml({{ related_locations: [] }});
const rendered = renderRelatedLocationsHtml({{
  related_locations: [
    {{ path: "src/callee#1.rs", start_line: 14, end_line: 18, message: "Callee <script>xss</script>" }}
  ]
}});
console.log(JSON.stringify({{ emptyHtml, rendered }}));
"""
        proc = subprocess.run([node, "-e", harness], capture_output=True, text=True, timeout=15, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        self.assertEqual(out["emptyHtml"], "")
        self.assertIn('data-rel-path="src/callee#1.rs"', out["rendered"])
        self.assertIn('data-rel-line="14"', out["rendered"])
        self.assertIn("L14–18", out["rendered"])
        self.assertIn("vscode://file/home/dev/my%20repo/src/callee%231.rs:14:1", out["rendered"])
        self.assertIn("&lt;script&gt;xss&lt;/script&gt;", out["rendered"])
        self.assertNotIn("<script>xss</script>", out["rendered"])


if __name__ == "__main__":
    unittest.main()
