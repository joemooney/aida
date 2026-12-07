"""Behavioral tests for click-a-line human review comments UI helpers (STORY-HOME-924).
trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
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


class TestStoryHome924LineComments(unittest.TestCase):
    def test_thread_rendering_and_composer_html_escape(self):
        node = shutil.which("node")
        if not node:
            raise unittest.SkipTest("node executable not available on PATH")
        script = extract_script(WORKBENCH_HTML.read_text(encoding="utf-8"))
        start = script.index("function renderHumanLineThreadHtml(")
        end = script.index("function renderInlineFindingCardHtml(")
        harness = f"""
function escapeHtml(s) {{
  return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;");
}}
function activeReviewerName() {{ return "joe"; }}
function formatShortTs(t) {{ return t; }}
{script[start:end]}
const threadHtml = renderHumanLineThreadHtml(
  {{ id: "lc-1", path: "src/auth.rs", line: 12, author: "alice<img src=x>", timestamp: "now", body: "Check <script>x</script>", status: "open" }},
  [{{ id: "lc-2", path: "src/auth.rs", line: 12, author: "bob", timestamp: "now", body: "Reply <b>ok</b>", parent_id: "lc-1", status: "open" }}],
  true
);
const composerHtml = renderLineComposerHtml("src/auth.rs", 12);
console.log(JSON.stringify({{ threadHtml, composerHtml }}));
"""
        proc = subprocess.run([node, "-e", harness], capture_output=True, text=True, timeout=15, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        self.assertIn("data-lc-status=\"lc-1\"", out["threadHtml"])
        self.assertIn("data-lc-next=\"resolved\"", out["threadHtml"])
        self.assertIn("data-lc-next=\"accepted\"", out["threadHtml"])
        self.assertIn("data-lc-next=\"rejected\"", out["threadHtml"])
        self.assertIn("&lt;script&gt;x&lt;/script&gt;", out["threadHtml"])
        self.assertNotIn("<script>x</script>", out["threadHtml"])
        self.assertIn("&lt;b&gt;ok&lt;/b&gt;", out["threadHtml"])
        self.assertIn("lc-reply-form", out["threadHtml"])
        self.assertIn("lineCommentForm", out["composerHtml"])
        self.assertIn("src/auth.rs:12", out["composerHtml"])


if __name__ == "__main__":
    unittest.main()
