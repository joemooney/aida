import pathlib, re, subprocess, unittest

HTML_PATH = pathlib.Path(__file__).resolve().parents[1] / "aida-cli-lib" / "src" / "review_workbench.html"


# trace:STORY-b6b1278890774ef993d2ebc327862470-935 | ai:antigravity
class TestStoryHome935PrFilesSummaryTable(unittest.TestCase):
    def run_workbench(self, scenario):
        script = re.search(r"<script>([\s\S]*?)</script>", HTML_PATH.read_text(encoding="utf-8")).group(1)
        fn = lambda n: re.search(rf"(?:async )?function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script).group(0)
        keydown = re.search(r'document\.addEventListener\("keydown", e => \{[\s\S]*?\n\}\);', script).group(0)
        harness = "\n".join([
            *[fn(n) for n in ("escapeHtml", "isTypingElement", "modalIsOpen", "stepPrFileSelection", "getVisiblePrFiles", "computePrFileSummaryRows", "sortPrFileSummaryRows", "renderDiffstatBarHtml", "renderFilesSummaryTableHtml", "renderFilesView", "loadLineComments")],
            r"""
const crPath = "src/weird\rname.rs";
const files = [
  { path: "src/clean_small.rs", status: "modified", additions: 2, deletions: 1, is_binary: false, confirmed_count: 0, high_count: 0 },
  { path: "src/hotspot.rs", status: "modified", additions: 10, deletions: 5, is_binary: false, confirmed_count: 2, high_count: 1 },
  { path: "assets/logo.png", status: "added", additions: 0, deletions: 0, is_binary: true, confirmed_count: 0, high_count: 0 },
  { path: crPath, old_path: "src/old<img>.rs", status: "renamed", additions: 40, deletions: 10, is_binary: false, confirmed_count: 2, high_count: 0 },
  { path: "src/removed.rs", status: "deleted", additions: 0, deletions: 30, is_binary: false, confirmed_count: 0, high_count: 0 },
];
const findings = [
  { id: 1, path: "src/hotspot.rs", mode: "confirmed", severity: "high" },
  { id: 2, path: "src/hotspot.rs", mode: "confirmed", severity: "medium" },
  { id: 3, path: "src/hotspot.rs", mode: "refuted", severity: "critical" },
  { id: 4, path: crPath, mode: "confirmed", severity: "medium" },
  { id: 5, path: crPath, mode: "confirmed", severity: "low" },
];
const lineComments = [
  { id: "lc-1", path: "src/hotspot.rs", outdated: false },
  { id: "lc-2", path: "src/hotspot.rs", outdated: true },
  { id: "lc-3", path: "src/clean_small.rs", outdated: false },
];
const app = {
  page: "files", busy: false, editingId: null, selectedId: null, prDiffLoading: false, prDiffError: null,
  prDiff: { total_files: 5, total_additions: 52, total_deletions: 46, base_ref: "aaaaaaa", head_ref: "bbbbbbb", files },
  filesFilter: "all", filesSearch: "", filesCollapsedDirs: {}, filesSortKey: "findings", filesSortDir: "desc",
  selectedFilePath: null, fileDiffCache: new Map(), fileDiffErrors: new Map(), fileDiffLoadingPath: null, findings, lineComments,
  lineCommentsLoaded: true, lineCommentsLoadingSeq: null, lineCommentsSeq: 0, lineCommentsWarning: null,
};
const openedPaths = [], docListeners = {};
function loadPrFileDiff(p) { openedPaths.push(p); app.selectedFilePath = p; }
function getVisibleFindings() { return []; }
function showToast() {} function renderAll() {} function renderDetail() {} function toggleShortcutHelpModal() {}
function parseNodes(html, attr) {
  const re = new RegExp(`${attr}="([^"]*)"`, "g"), out = [];
  let m; while ((m = re.exec(html))) {
    const key = attr.replace(/^data-/, "").replace(/-([a-z])/g, (_, c) => c.toUpperCase()), handlers = {};
    out.push({
      dataset: { [key]: m[1].replace(/\r/g, "\n") }, handlers,
      addEventListener(t, cb) { (handlers[t] ||= []).push(cb); },
      focus() { document.activeElement = this; },
    });
  }
  return out;
}
function mkContainer() {
  return { _html: "", nodes: {}, get innerHTML() { return this._html; }, set innerHTML(v) {
    if (Object.values(this.nodes).flat().includes(document.activeElement)) document.activeElement = null;
    this._html = v;
    this.nodes = Object.fromEntries(["data-files-overview", "data-files-dir", "data-file-idx", "data-files-sort", "data-files-row-idx"].map(a => [`[${a}]`, parseNodes(v, a)]));
    const btn = id => v.includes(`id="${id}"`) ? { handlers: {}, addEventListener(t, cb) { (this.handlers[t] ||= []).push(cb); } } : null;
    els.btnBackToFilesSummary = btn("btnBackToFilesSummary"); els.btnRetryFileDiff = btn("btnRetryFileDiff");
  }, querySelectorAll(sel) { return this.nodes[sel] || []; } };
}
const els = { filesRailList: mkContainer(), filesDetailMount: mkContainer(), filesRangeSummary: { innerHTML: "", textContent: "" }, modalBackdrop: { classList: { contains: () => false } } };
global.document = { getElementById: id => els[id] || null, addEventListener: (t, cb) => { (docListeners[t] ||= []).push(cb); } };
let pendingChordKey = null, pendingChordTimer = null;
""",
            keydown,
            scenario,
        ])
        proc = subprocess.run(["node", "-"], input=harness, capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, f"node failed:\n{proc.stdout}\n{proc.stderr}")
        self.assertIn("PASS", proc.stdout)

    def test_summary_table_real_handlers_cr_path_keyboard_and_all_files_recovery(self):
        self.run_workbench(r"""
// 1. REAL renderFilesView + row/rail click handlers preserve \r in path (never read path from HTML).
renderFilesView();
const out = els.filesDetailMount.innerHTML;
for (const bad of ["<img", "data-files-row-select="]) if (out.includes(bad)) throw new Error("bad html: " + bad);
for (const exp of ["5 files", "1 added · 2 modified · 1 deleted · 1 renamed", "Total (5)", "+52", "-46", "Binary", "1H", "1M", "1L", "💬 1", "💬 2", "src/old&lt;img&gt;.rs"]) {
  if (!out.includes(exp)) throw new Error("missing: " + exp);
}
const rowNodes = els.filesDetailMount.querySelectorAll("[data-files-row-idx]");
if (rowNodes.length !== 5) throw new Error("expected 5 summary rows");
rowNodes[1].handlers.click[0]();
if (openedPaths.at(-1) !== crPath) throw new Error("row click mangled CR path");
els.filesRailList.querySelectorAll("[data-file-idx]")[2].handlers.click[0]();
if (openedPaths.at(-1) !== crPath) throw new Error("rail click mangled CR path");

// 2. REAL keydown handler from overview: "[" opens last file, "]" opens first file, also with filter.
const press = key => docListeners.keydown[0]({ key, target: { tagName: "DIV" }, preventDefault() {} });
app.selectedFilePath = null; press("[");
if (openedPaths.at(-1) !== "src/removed.rs") throw new Error("[ overview failed: " + openedPaths.at(-1));
app.selectedFilePath = null; press("]");
if (openedPaths.at(-1) !== "src/clean_small.rs") throw new Error("] overview failed: " + openedPaths.at(-1));
app.filesFilter = "findings"; app.selectedFilePath = null; press("[");
if (openedPaths.at(-1) !== crPath) throw new Error("[ filtered overview failed");
app.selectedFilePath = null; press("]");
if (openedPaths.at(-1) !== "src/hotspot.rs") throw new Error("] filtered overview failed");

app.selectedFilePath = null; app.filesSearch = "  HOTSPOT  ";
renderFilesView();
const filtered = els.filesDetailMount.innerHTML;
for (const exp of ["1 of 5 files", "Total (1)", "+10", "-5"]) {
  if (!filtered.includes(exp)) throw new Error("missing filtered summary: " + exp);
}
if (els.filesDetailMount.querySelectorAll("[data-files-row-idx]").length !== 1) throw new Error("expected one filtered row");

// 3. "All Files" stays visible & clickable when filter shows 0 files, while loading, and when file diff failed.
app.filesFilter = "all"; app.filesSearch = "no-such-file"; app.selectedFilePath = "src/hotspot.rs"; app.fileDiffLoadingPath = "src/hotspot.rs";
renderFilesView();
if (els.filesRailList.querySelectorAll("[data-files-overview]").length !== 1 || !els.btnBackToFilesSummary) throw new Error("All Files missing on 0-match+loading");
els.btnBackToFilesSummary.handlers.click[0]();
if (app.selectedFilePath !== null) throw new Error("Back from loading did not clear selection");

app.selectedFilePath = "src/hotspot.rs"; app.fileDiffLoadingPath = null; app.fileDiffErrors.set("src/hotspot.rs", "boom");
renderFilesView();
if (els.filesRailList.querySelectorAll("[data-files-overview]").length !== 1 || !els.btnBackToFilesSummary) throw new Error("All Files missing on failed file diff");
els.filesRailList.querySelectorAll("[data-files-overview]")[0].handlers.click[0]();
if (app.selectedFilePath !== null) throw new Error("Rail All Files click during 0-match filter failed");

const bar = renderDiffstatBarHtml(99, 1, false);
if ((bar.match(/diff-bar-blk/g) || []).length !== 5 || !bar.includes("diff-bar-add") || !bar.includes("diff-bar-del")) throw new Error("bad diffstat bar");
console.log("PASS");
""")

    # trace:STORY-3673 | ai:codex
    def test_line_comment_loading_failure_partial_and_zero_through_request_handler(self):
        self.run_workbench(r"""
const assert = require("node:assert/strict");
const html = () => els.filesDetailMount.innerHTML;
let reply;
function explorerApi(method, path) {
  assert.equal(method, "GET");
  assert.equal(path, "/api/line-comments");
  return new Promise((resolve, reject) => { reply = { resolve, reject }; });
}
function expectUnknown(pattern) {
  assert.match(html(), pattern);
  assert.doesNotMatch(html(), /💬/);
}
(async () => {
  app.lineCommentsLoaded = false;
  app.lineComments = [];
  renderFilesView();
  let loading = loadLineComments(false);
  expectUnknown(/Loading line comments/);
  reply.reject(new Error("<img> offline"));
  await loading;
  expectUnknown(/Line comments unavailable: .*&lt;img&gt; offline/);
  assert.doesNotMatch(html(), /<img>/);

  loading = loadLineComments(true);
  expectUnknown(/Loading line comments/);
  reply.resolve({ comments: lineComments, warning: "<em> partial" });
  await loading;
  expectUnknown(/Line comments unavailable: &lt;em&gt; partial/);
  assert.doesNotMatch(html(), /<em>/);

  loading = loadLineComments(true);
  const stale = reply;
  const latest = loadLineComments(true);
  expectUnknown(/Loading line comments/);
  reply.resolve({ comments: [] });
  await latest;
  stale.resolve({ comments: lineComments, warning: "outdated response" });
  await loading;
  assert.doesNotMatch(html(), /Loading line comments|Line comments unavailable/);
  assert.equal((html().match(/💬 0/g) || []).length, files.length + 1);
  console.log("PASS");
})().catch(err => { console.error(err); process.exitCode = 1; });
""")

    def test_keyboard_sort_keeps_focus_on_replacement_header(self):
        self.run_workbench(r"""
const assert = require("node:assert/strict");
renderFilesView();
const sortButton = () => els.filesDetailMount.querySelectorAll("[data-files-sort]")
  .find(btn => btn.dataset.filesSort === "churn");
const original = sortButton();
original.focus();
// Native button keyboard activation dispatches a click with detail 0.
let cancelled = false;
docListeners.keydown[0]({ key: "Enter", target: original, preventDefault() { cancelled = true; } });
if (!cancelled) original.handlers.click[0]({ detail: 0 });
assert.notEqual(sortButton(), original);
assert.equal(document.activeElement, sortButton(), "focus must follow the replaced churn header");
const outside = { dataset: {} };
document.activeElement = outside;
sortButton().handlers.click[0]();
assert.equal(document.activeElement, outside, "sorting must leave focus outside the table alone");
console.log("PASS");
""")

    def test_sort_click_changes_column_and_reverses_churn_with_path_ties(self):
        self.run_workbench(r"""
const assert = require("node:assert/strict");
files[0].additions = 14; // Tie hotspot's churn while retaining fewer findings.
renderFilesView();
const clickSort = key => els.filesDetailMount.querySelectorAll("[data-files-sort]")
  .find(btn => btn.dataset.filesSort === key).handlers.click[0]();
function rowOrder() {
  openedPaths.length = 0;
  for (const row of els.filesDetailMount.querySelectorAll("[data-files-row-idx]")) row.handlers.click[0]();
  app.selectedFilePath = null;
  return [...openedPaths];
}
assert.deepEqual(rowOrder(), [files[1].path, crPath, files[4].path, files[0].path, files[2].path]);
clickSort("churn");
assert.deepEqual(rowOrder(), [crPath, files[4].path, files[0].path, files[1].path, files[2].path]);
clickSort("churn");
assert.deepEqual(rowOrder(), [files[2].path, files[0].path, files[1].path, files[4].path, crPath]);
for (const [column, expected] of [
  ["path", [2, 0, 1, 4, 3]],
  ["additions", [3, 0, 1, 4, 2]],
  ["deletions", [4, 3, 1, 0, 2]],
  ["findings", [1, 3, 4, 0, 2]],
]) {
  clickSort(column);
  assert.deepEqual(rowOrder(), expected.map(i => files[i].path), column);
}
console.log("PASS");
""")


if __name__ == "__main__":
    unittest.main()
