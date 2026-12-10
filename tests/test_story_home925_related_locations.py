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
        rel_end = script.index("// trace:STORY-3625")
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

    def test_related_chip_and_full_diff_navigation(self):
        node = shutil.which("node")
        if not node:
            raise unittest.SkipTest("node executable not available on PATH")
        script = extract_script(WORKBENCH_HTML.read_text(encoding="utf-8"))
        bind = re.search(r'  mount.querySelectorAll\("\[data-rel-path\]"\)[\s\S]*?\n  \}\);', script)[0]
        harness = script[script.index("async function loadPrDiff("):script.index(
            "\n}", script.index("function renderFilesView(")) + 2]
        for name in ("escapeHtml", "editorUriFor", "renderPageVisibility"):
            harness += "\n" + re.search(rf"function {name}\([\s\S]*?\n\}}", script)[0]
        harness += "\nfunction bindChips(mount) {\n" + bind + "\n}"
        full_diff = re.search(r"btnOpenFullDiff\.addEventListener[^\n]+", script)[0]
        files_tab = re.search(r'document.getElementById\("navFilesBtn"\)\.addEventListener[\s\S]*?\n\}\);', script)[0]
        harness += f"\nfunction bindFullDiff(btnOpenFullDiff, f) {{ {full_diff} }}"
        harness += f"\nfunction bindFilesTab() {{ {files_tab} }}"
        harness += r"""
const assert = require("node:assert/strict");
const changed = "src/callee#1.rs", unchanged = "src/other.rs";
const app = {
  page: "workbench", projectRoot: "/my repo", editorScheme: "cursor", diffView: "unified",
  filesCollapsedDirs: {}, fileDiffCache: new Map(), fileDiffErrors: new Map(), fileDiffSeq: 0,
};
const file = { path: changed, status: "modified", additions: 1, deletions: 0 };
const container = () => ({ innerHTML: "", querySelectorAll: () => [] });
const rail = container(), detail = container(), row = { style: {}, scrollIntoView() { this.scrolled = true; } };
const navFilesBtn = { addEventListener(_, handler) { this.click = handler; }, classList: { toggle() {} } };
const document = {
  getElementById: id => ({ navFilesBtn, filesRailList: rail, filesDetailMount: detail, btnRetryFileDiff: { addEventListener() {} } })[id],
  querySelector: selector => detail.innerHTML.includes(selector.match(/\[(.*)\]/)[1]) ? row : null,
};
const window = { location: {} }, setTimeout = () => {}, loadLineComments = () => {};
let releaseDiff, pendingSummary, releaseSummary;
const detectLang = () => "", highlightCode = escapeHtml, requests = [];
async function explorerApi(method, url, body) {
  if (url === "/api/pr-diff") return pendingSummary || { files: [file], total_files: 1 };
  assert.equal(url, "/api/pr-file-diff");
  requests.push(body.path);
  if (body.path !== changed) throw new Error("File is outside the diff");
  return new Promise(resolve => { releaseDiff = resolve; });
}
function click(path, line) {
  let clickHandler;
  bindChips({ querySelectorAll: () => [{ dataset: { relPath: path, relLine: String(line) },
    addEventListener: (_, handler) => { clickHandler = handler; } }] });
  return clickHandler();
}
(async () => {
  const jumping = click(changed, 14);
  await new Promise(setImmediate);
  releaseDiff({ ...file, rows: [{ kind: "add", new_line: 14, text: "fn added() {}" }] });
  await jumping;
  assert.equal(app.selectedFilePath, changed);
  assert.equal(row.scrolled, true, "cited row did not scroll after render");
  assert.equal(row.style.outline, "2px solid var(--accent)");
  await click(changed, 99);
  assert.equal(window.location.href, "cursor://file/my%20repo/src/callee%231.rs:99:1");
  await click(unchanged, 7);
  assert.equal(window.location.href, "cursor://file/my%20repo/src/other.rs:7:1");
  assert.deepEqual(requests, [changed]);
  // Full PR Diff must select its file before either summary request settles.
  app.page = "workbench";
  app.prDiff = null;
  app.selectedFilePath = null;
  app.fileDiffCache.clear();
  pendingSummary = new Promise(resolve => { releaseSummary = resolve; });
  const fullDiff = { addEventListener(_, handler) { this.click = handler; } };
  bindFullDiff(fullDiff, { path: changed, start_line: 14 });
  bindFilesTab();
  const opening = fullDiff.click();
  assert.equal(app.page, "files");
  assert.equal(app.selectedFilePath, changed);
  navFilesBtn.click();
  releaseSummary({ files: [file], total_files: 1 });
  await new Promise(setImmediate);
  assert.deepEqual(requests, [changed, changed]);
  releaseDiff({ ...file, rows: [{ kind: "add", new_line: 14, text: "fn added() {}" }] });
  await opening;
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        proc = subprocess.run([node, "-e", harness], capture_output=True, text=True, timeout=15)
        self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == "__main__":
    unittest.main()
