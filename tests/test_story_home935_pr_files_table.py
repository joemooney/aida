import pathlib
import re
import subprocess
import tempfile
import unittest


HTML_PATH = pathlib.Path(__file__).resolve().parents[1] / "aida-cli-lib" / "src" / "review_workbench.html"


# trace:STORY-b6b1278890774ef993d2ebc327862470-935 | ai:antigravity
class TestStoryHome935PrFilesSummaryTable(unittest.TestCase):
    def test_summary_table_sorting_totals_escaping_and_navigation(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        script = re.search(r"<script>([\s\S]*?)</script>", html).group(1)
        fn = lambda n, a=False: re.search(
            rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script
        ).group(0)
        harness = "\n".join(
            [
                fn("escapeHtml"),
                fn("computePrFileSummaryRows"),
                fn("sortPrFileSummaryRows"),
                fn("renderDiffstatBarHtml"),
                fn("renderFilesSummaryTableHtml"),
                r"""
const files = [
  { path: "src/clean_small.rs", status: "modified", additions: 2, deletions: 1, is_binary: false, confirmed_count: 0, high_count: 0 },
  { path: "src/hotspot.rs", status: "modified", additions: 10, deletions: 5, is_binary: false, confirmed_count: 2, high_count: 1 },
  { path: "assets/logo.png", status: "added", additions: 0, deletions: 0, is_binary: true, confirmed_count: 0, high_count: 0 },
  { path: 'src/evil"<script>alert(1)</script>.rs', old_path: 'src/old<img>.rs', status: "renamed", additions: 40, deletions: 10, is_binary: false, confirmed_count: 2, high_count: 0 },
  { path: "src/removed.rs", status: "deleted", additions: 0, deletions: 30, is_binary: false, confirmed_count: 0, high_count: 0 },
];
const findings = [
  { id: 1, path: "src/hotspot.rs", mode: "confirmed", severity: "high" },
  { id: 2, path: "src/hotspot.rs", mode: "confirmed", severity: "medium" },
  { id: 3, path: "src/hotspot.rs", mode: "refuted", severity: "critical" },
  { id: 4, path: 'src/evil"<script>alert(1)</script>.rs', mode: "confirmed", severity: "medium" },
  { id: 5, path: 'src/evil"<script>alert(1)</script>.rs', mode: "confirmed", severity: "low" },
];
const lineComments = [
  { id: "lc-1", path: "src/hotspot.rs", outdated: false },
  { id: "lc-2", path: "src/hotspot.rs", outdated: true },
  { id: "lc-3", path: "src/clean_small.rs", outdated: false },
];
const rows = computePrFileSummaryRows(files, findings, lineComments);
const byHotspot = sortPrFileSummaryRows(rows, "findings", "desc");
if (byHotspot[0].file.path !== "src/hotspot.rs" || byHotspot[1].file.path !== 'src/evil"<script>alert(1)</script>.rs') {
  throw new Error("default hotspot sort must rank higher severity ahead on tied finding counts");
}
if (byHotspot[0].confirmed !== 2 || byHotspot[0].highTotal !== 1 || byHotspot[0].lineComments !== 1) {
  throw new Error("hotspot counts mismatch (refuted finding or outdated line comment miscounted)");
}
const byChurn = sortPrFileSummaryRows(rows, "churn", "desc");
if (byChurn[0].file.path !== 'src/evil"<script>alert(1)</script>.rs' || byChurn[1].file.path !== "src/removed.rs") {
  throw new Error("churn desc sort failed");
}
const byPathAsc = sortPrFileSummaryRows(rows, "path", "asc");
if (byPathAsc[0].file.path !== "assets/logo.png") throw new Error("path asc sort failed");

const htmlOut = renderFilesSummaryTableHtml({ total_files: 5 }, files, findings, lineComments, "findings", "desc");
for (const raw of ["<script>", "<img", 'data-files-row-select="src/evil"']) {
  if (htmlOut.includes(raw)) throw new Error("Unescaped HTML in summary table: " + raw);
}
for (const expected of [
  "5 files",
  "1 added · 2 modified · 1 deleted · 1 renamed",
  "Total (5)",
  "+52",
  "-46",
  "Binary",
  "1H",
  "1M",
  "1L",
  "💬 1",
  "💬 2",
  "src/old&lt;img&gt;.rs → src/evil&quot;&lt;script&gt;alert(1)&lt;/script&gt;.rs",
]) {
  if (!htmlOut.includes(expected)) throw new Error("Missing expected summary content: " + expected);
}
// Verify diffstat bar always produces 5 blocks for non-binary changes.
const bar = renderDiffstatBarHtml(99, 1, false);
if ((bar.match(/diff-bar-blk/g) || []).length !== 5 || !bar.includes("diff-bar-add") || !bar.includes("diff-bar-del")) {
  throw new Error("diffstat bar must show 5 blocks including both add and del for mixed changes");
}
console.log("PASS");
""",
            ]
        )
        with tempfile.NamedTemporaryFile("w", suffix=".js", delete=False, encoding="utf-8") as f:
            f.write(harness)
            js_path = f.name
        try:
            proc = subprocess.run(["node", js_path], capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 0, f"node failed:\n{proc.stdout}\n{proc.stderr}")
            self.assertIn("PASS", proc.stdout)
        finally:
            pathlib.Path(js_path).unlink(missing_ok=True)


if __name__ == "__main__":
    unittest.main()
