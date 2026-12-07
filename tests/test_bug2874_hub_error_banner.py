"""Behavioral tests for Home Base inline error banner on review & sync failures (BUG-2874).
trace:BUG-2874 | ai:antigravity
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


class TestBug2874HubErrorBanner(unittest.TestCase):
    def test_review_and_sync_errors_render_banner_toast_and_dismiss(self):
        node = shutil.which("node")
        if not node:
            raise unittest.SkipTest("node executable not available on PATH")
        html = WORKBENCH_HTML.read_text(encoding="utf-8")
        script = extract_script(html)
        start = script.index("function renderHubErrorBannerHtml(")
        end = script.index("function renderHubView()")
        helpers = script[start:end]

        # Confirm both doHubSync and doHubReviewPr invoke recordHubActionError.
        self.assertIn("Sync failed:", script)
        self.assertIn("Worktree review failed:", script)
        self.assertGreaterEqual(script.count("recordHubActionError("), 3)

        harness = f"""
function escapeHtml(s) {{
  return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;");
}}
{helpers}
const state = {{ hubError: null }};
let renders = 0;
const toasts = [];
const renderFn = () => {{ renders += 1; }};
const toastFn = (msg, _a, isErr) => {{ toasts.push({{ msg, isErr }}); }};

recordHubActionError(state, "Worktree review failed: <script>boom</script>", renderFn, toastFn);
const reviewBanner = renderHubErrorBannerHtml(state.hubError);

recordHubActionError(state, "Sync failed: remote rejected", renderFn, toastFn);
const syncBanner = renderHubErrorBannerHtml(state.hubError);

dismissHubError(state, renderFn);
const afterDismiss = renderHubErrorBannerHtml(state.hubError);

console.log(JSON.stringify({{ renders, toasts, reviewBanner, syncBanner, afterDismiss, finalErr: state.hubError }}));
"""
        proc = subprocess.run([node, "-e", harness], capture_output=True, text=True, timeout=15, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        self.assertEqual(out["renders"], 3)
        self.assertEqual(len(out["toasts"]), 2)
        self.assertTrue(all(t["isErr"] for t in out["toasts"]))
        self.assertIn("btnDismissHubError", out["reviewBanner"])
        self.assertIn("&lt;script&gt;boom&lt;/script&gt;", out["reviewBanner"])
        self.assertNotIn("<script>boom</script>", out["reviewBanner"])
        self.assertIn("Sync failed: remote rejected", out["syncBanner"])
        self.assertEqual(out["afterDismiss"], "")
        self.assertIsNone(out["finalErr"])


if __name__ == "__main__":
    unittest.main()
