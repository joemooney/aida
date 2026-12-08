import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


@unittest.skipUnless(shutil.which("node"), "node executable not available on PATH")
class TestStoryHome924LineCommentsJs(unittest.TestCase):
    def test_production_escape_html_draft_redraw_survival_and_stale_response_guard(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        m = re.search(r"<script>([\s\S]*?)</script>", html)
        self.assertIsNotNone(m, "review_workbench.html missing <script> block")
        script = m.group(1)

        def extract_fn(name, is_async=False):
            prefix = "async " if is_async else ""
            fm = re.search(rf"{prefix}function {name}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script)
            self.assertIsNotNone(fm, f"production {name} not found")
            return fm.group(0)

        esc_src = extract_fn("escapeHtml")
        card_src = extract_fn("renderLineCommentCardHtml")
        comp_src = extract_fn("renderLineCommentComposerHtml")
        load_src = extract_fn("loadLineComments", is_async=True)
        submit_src = extract_fn("submitLineComment", is_async=True)

        harness = f"""
const app = {{
  page: "files",
  reviewerName: "Alice",
  defaultAuthor: "reviewer",
  prDiff: {{ base_ref: "1111111111111111111111111111111111111111", head_ref: "2222222222222222222222222222222222222222" }},
  lineComments: [],
  lineCommentsLoaded: false,
  lineCommentsWarning: null,
  lineCommentComposer: {{ draftId: 1, path: "src/a.rs", side: "new", line: 12, baseRef: "1111111111111111111111111111111111111111", headRef: "2222222222222222222222222222222222222222", saving: false }},
  lineCommentDraft: "still typing <draft> & \\"quote\\"",
  lineCommentDraftSeq: 1,
  lineCommentsSeq: 0,
}};
let redraws = 0;
function renderFilesView() {{ redraws += 1; }}

let getResolvers = [];
let postResolver = null;
let holdNextPost = false;
let failNextPost = false;
let capturedPostBody = null;
async function explorerApi(method, url, body) {{
  if (method === "GET" && url === "/api/line-comments") {{
    return new Promise(res => {{ getResolvers.push(res); }});
  }}
  if (method === "POST" && url === "/api/line-comment") {{
    capturedPostBody = body;
    if (holdNextPost) {{
      holdNextPost = false;
      return new Promise(res => {{ postResolver = res; }});
    }}
    if (failNextPost) throw new Error("the reviewed head commit changed");
    return {{ comments: [{{ id: "lc-new", path: body.path, side: body.side, line: body.line, body: body.body, author: body.author, outdated: false }}], warning: null }};
  }}
  throw new Error("unexpected call");
}}

{esc_src}
{card_src}
{comp_src}
{load_src}
{submit_src}

(async () => {{
  // 1. Production escapeHtml escapes XSS payloads in body, author, id, and attributes.
  const out = renderLineCommentCardHtml({{
    id: 'lc-" onclick="evil()',
    path: 'src/a.rs',
    side: 'new',
    line: 12,
    author: 'Mallory <script>alert(1)</script> "x" \\'y\\'',
    body: '<img src=x onerror=alert(2)> & "quoted" \\'single\\'',
    outdated: true,
    outdated_reason: 'from commit "abc" <tag>',
  }});
  for (const raw of ['<script>', '<img ', 'onclick="evil()', '<tag>', 'data-line-comment-id="lc-"']) {{
    if (out.includes(raw)) throw new Error(`Unescaped payload survived: ${{raw}}`);
  }}
  for (const expected of [
    'data-line-comment-id="lc-&quot; onclick=&quot;evil()"',
    'data-lc-author="Mallory &lt;script&gt;alert(1)&lt;/script&gt; &quot;x&quot; &#39;y&#39;"',
    '&lt;img src=x onerror=alert(2)&gt; &amp; &quot;quoted&quot; &#39;single&#39;',
    'Outdated',
  ]) {{
    if (!out.includes(expected)) throw new Error(`Missing escaped fragment: ${{expected}}`);
  }}

  // 2. Redraw while typing preserves app.lineCommentDraft inside the rendered textarea.
  const composerHtml = renderLineCommentComposerHtml("src/a.rs", "new", 12);
  if (!composerHtml.includes('still typing &lt;draft&gt; &amp; &quot;quote&quot;')) {{
    throw new Error(`Redraw lost typed composer draft:\\n${{composerHtml}}`);
  }}

  // 3. Failed save (e.g. 409 head changed) keeps composer open, re-enables editing, and sends
  //    the baseRef/headRef captured when the composer opened even if app.prDiff refreshed!
  app.prDiff.head_ref = "3333333333333333333333333333333333333333";
  failNextPost = true;
  let caught = false;
  try {{
    await submitLineComment(app.lineCommentComposer, app.lineCommentDraft);
  }} catch {{
    caught = true;
  }}
  if (!caught || !app.lineCommentComposer || app.lineCommentComposer.saving || !app.lineCommentDraft.includes("still typing")) {{
    throw new Error("Failed save must preserve typed text, open composer, and clear saving flag");
  }}
  if (!capturedPostBody || capturedPostBody.base_sha !== "1111111111111111111111111111111111111111" || capturedPostBody.head_sha !== "2222222222222222222222222222222222222222") {{
    throw new Error("POST /api/line-comment must send composer's captured base_sha and head_sha");
  }}

  // 4. Stale older GET response arriving AFTER a newer POST save must NOT overwrite newer comments!
  failNextPost = false;
  const slowGetPromise = loadLineComments(true);
  await submitLineComment(app.lineCommentComposer, app.lineCommentDraft);
  if (app.lineCommentComposer !== null || app.lineCommentDraft !== "") {{
    throw new Error("Successful own save must clear composer and draft");
  }}
  if (app.lineComments.length !== 1 || app.lineComments[0].id !== "lc-new") {{
    throw new Error("Successful save must update app.lineComments");
  }}
  getResolvers.shift()({{ comments: [], warning: "stale" }});
  await slowGetPromise;
  if (app.lineComments.length !== 1 || app.lineComments[0].id !== "lc-new") {{
    throw new Error("Stale GET response overwrote newer saved line comments!");
  }}

  // 5. While a save is pending: textarea & Save button render disabled across redraws; canceling
  //    and opening a brand-new draft on the SAME coordinate must NOT be cleared by the earlier save;
  //    and a concurrent GET started mid-save triggers a post-save reload so newer state wins.
  app.lineCommentComposer = {{ draftId: 2, path: "src/a.rs", side: "new", line: 12, baseRef: "1111111111111111111111111111111111111111", headRef: "3333333333333333333333333333333333333333", saving: false }};
  app.lineCommentDraft = "first draft";
  holdNextPost = true;
  const pendingSave = submitLineComment(app.lineCommentComposer, "first draft");
  const savingHtml = renderLineCommentComposerHtml("src/a.rs", "new", 12);
  if (!savingHtml.includes('id="lcComposerBody" rows="2" disabled ') || !savingHtml.includes('id="lcComposerSave" disabled ')) {{
    throw new Error("Pending save must disable textarea and Save button across redraws");
  }}
  const overlappingGet = loadLineComments(true);
  app.lineCommentComposer = {{ draftId: 3, path: "src/a.rs", side: "new", line: 12, baseRef: "1111111111111111111111111111111111111111", headRef: "3333333333333333333333333333333333333333", saving: false }};
  app.lineCommentDraft = "second independent draft";
  postResolver({{ comments: [{{ id: "lc-first", path: "src/a.rs", side: "new", line: 12, body: "first draft", author: "Alice", outdated: false }}], warning: null }});
  await pendingSave;
  if (!app.lineCommentComposer || app.lineCommentComposer.draftId !== 3 || app.lineCommentDraft !== "second independent draft") {{
    throw new Error("Earlier save cleared a newer draft opened on the same line!");
  }}
  // Overlapping GET returns stale pre-save snapshot -> ignored because post-save reload took a newer seq.
  getResolvers.shift()({{ comments: [], warning: null }});
  await overlappingGet;
  if (getResolvers.length !== 1) {{
    throw new Error("Post-save reload must be triggered when an overlapping GET advanced lineCommentsSeq");
  }}
  getResolvers.shift()({{ comments: [{{ id: "lc-first", path: "src/a.rs", side: "new", line: 12, body: "first draft", author: "Alice", outdated: false }}], warning: null }});
  await new Promise(r => setTimeout(r, 0));
  if (app.lineComments.length !== 1 || app.lineComments[0].id !== "lc-first") {{
    throw new Error("Post-save reload did not converge to committed comments");
  }}
  console.log("PASS");
}})().catch(err => {{ console.error(err); process.exit(1); }});
"""
        with tempfile.NamedTemporaryFile("w", suffix=".js", delete=False, encoding="utf-8") as f:
            f.write(harness)
            js_path = f.name
        try:
            proc = subprocess.run(["node", js_path], capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 0, f"node failed:\n{proc.stdout}\n{proc.stderr}")
            self.assertIn("PASS", proc.stdout)
        finally:
            pathlib.Path(js_path).unlink(missing_ok=True)

    def test_real_handlers_sync_and_saving_preserve_draft_until_report_changes(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        script = re.search(r"<script>([\s\S]*?)</script>", html).group(1)
        fn = lambda n, a=False: re.search(rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script).group(0)
        handlers = re.search(r'(  mount\.querySelectorAll\("\[data-lc-add\]"\)[\s\S]*?showToast\(`Save comment failed: \$\{err\.message\}`, null, true\);\n      \}\n    \}\);\n  \})', script).group(1)
        harness = f"""
const listeners = {{}}, el = (id) => ({{ id, value: "", style: {{}}, textContent: "", innerHTML: "", focus() {{}}, addEventListener(t, cb) {{ (listeners[id + ":" + t] ||= []).push(cb); }} }});
const els = Object.fromEntries(["navFilesCount","filesDetailMount","btnTopSync","sarifPicker","repoPill","btnSaveSarif","btnPrComment","lcComposerBody","lcComposerCancel","lcComposerSave"].map(k => [k, el(k)]));
const addBtn = {{ dataset: {{ lcAdd: "new:99" }}, addEventListener(t, cb) {{ listeners["add1:" + t] = [cb]; }} }};
const addBtn2 = {{ dataset: {{ lcAdd: "new:42" }}, addEventListener(t, cb) {{ listeners["add2:" + t] = [cb]; }} }};
const mount = {{ querySelectorAll(s) {{ return s === "[data-lc-add]" ? [addBtn, addBtn2] : []; }} }};
global.document = {{ getElementById(id) {{ return els[id] || null; }} }};
const app = {{ page: "files", sarifPath: "r1.sarif", reportGen: 0, reviewerName: "Alice", defaultAuthor: "r", prDiff: {{ base_ref: "1".repeat(40), head_ref: "2".repeat(40) }}, fileDiffCache: new Map(), fileDiffErrors: new Map(), lineComments: [], lineCommentsLoaded: false, lineCommentsWarning: null, lineCommentComposer: null, lineCommentDraft: "", lineCommentDraftSeq: 0, lineCommentsSeq: 0 }};
const fdiff = {{ path: "src/a.rs", base_ref: "1".repeat(40), head_ref: "2".repeat(40) }};
let rejectSave = null, confirmCalls = 0, confirmOk = false;
global.confirm = () => {{ confirmCalls += 1; return confirmOk; }};
global.fetch = async (url) => {{
  if (url === "/api/hub/sync") return {{ ok: false, status: 500, text: async () => JSON.stringify({{ error: "sync boom" }}) }};
  if (url.startsWith("/api/line-comment?")) return new Promise((_, rej) => {{ rejectSave = rej; }});
  return {{ ok: true, status: 200, text: async () => JSON.stringify({{ comments: [] }}) }};
}};
function renderFilesView() {{ wire(); }} function renderAll() {{}} function showToast() {{}} function loadPrDiff() {{}}
{fn("escapeHtml")}\n{fn("apiJson", True)}\n{fn("resetExplorer")}\n{fn("explorerApi", True)}\n{fn("hydrateState")}\n{fn("loadLineComments", True)}\n{fn("submitLineComment", True)}\n{fn("renderLineCommentComposerHtml")}
function wire() {{\n{handlers}\n}}
(async () => {{
  wire(); listeners["add1:click"][0](); listeners["add2:click"][0](); listeners["add1:click"][0]();
  if (confirmCalls !== 0) throw new Error("empty draft must not prompt confirm");
  els.lcComposerBody.value = "keep me"; listeners["lcComposerBody:input"].at(-1)();
  let err = ""; try {{ await apiJson("POST", "/api/hub/sync", {{}}); }} catch (e) {{ err = e.message; }}
  if (err !== "sync boom" || !app.lineCommentComposer || app.lineCommentDraft !== "keep me") throw new Error("failed sync lost draft");
  const saveClick = listeners["lcComposerSave:click"].at(-1)();
  if (!renderLineCommentComposerHtml("src/a.rs", "new", 99).includes('id="lcComposerCancel" disabled ')) throw new Error("cancel not disabled while saving");
  listeners["lcComposerCancel:click"].at(-1)(); listeners["add2:click"][0]();
  let syncErr = ""; try {{ await apiJson("POST", "/api/hub/sync", {{}}); }} catch (e) {{ syncErr = e.message; }}
  if (syncErr !== "Wait until the comment is saved") throw new Error("sync not blocked during save: " + syncErr);
  rejectSave(new Error("conflict")); await saveClick;
  if (!app.lineCommentComposer || app.lineCommentComposer.line !== 99 || app.lineCommentComposer.saving || app.lineCommentDraft !== "keep me") throw new Error("draft not editable after failed save");
  els.lcComposerBody.value = "edited after fail"; listeners["lcComposerBody:input"].at(-1)();
  if (app.lineCommentDraft !== "edited after fail") throw new Error("could not edit draft after failed save");
  confirmOk = false; listeners["add2:click"][0]();
  if (confirmCalls !== 1 || app.lineCommentComposer.line !== 99 || app.lineCommentDraft !== "edited after fail") throw new Error("confirm=false lost draft");
  confirmOk = true; listeners["add2:click"][0]();
  if (confirmCalls !== 2 || app.lineCommentComposer.line !== 42 || app.lineCommentDraft !== "") throw new Error("confirm=true did not open new line");
  els.lcComposerBody.value = "on line 42"; listeners["lcComposerBody:input"].at(-1)();
  hydrateState({{ sarif_path: "r2.sarif", repo_name: "r", git_ref: "HEAD", findings: [], discovered_sarifs: [] }});
  if (app.lineCommentComposer !== null || app.lineCommentDraft !== "") throw new Error("new report did not clear draft");
  console.log("PASS");
}})().catch(e => {{ console.error(e); process.exit(1); }});
"""
        with tempfile.NamedTemporaryFile("w", suffix=".js", delete=False, encoding="utf-8") as f:
            f.write(harness)
            js_path = f.name
        try:
            proc = subprocess.run(["node", js_path], capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 0, f"node failed:\n{proc.stdout}\n{proc.stderr}")
            self.assertIn("PASS", proc.stdout)
        finally:
            pathlib.Path(js_path).unlink(missing_ok=True)

    def test_pr_preview_copy_report_current_and_same_report_reload_save(self):
        script = re.search(r"<script>([\s\S]*?)</script>", HTML_PATH.read_text(encoding="utf-8")).group(1)
        fn = lambda n, a=False: re.search(rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script).group(0)
        handlers = re.search(r'(  mount\.querySelectorAll\("\[data-lc-add\]"\)[\s\S]*?showToast\(`Save comment failed: \$\{err\.message\}`, null, true\);\n      \}\n    \}\);\n  \})', script).group(1)
        js = "\n".join([
            'let holdCur = null, modalOpen = false, lastBodyHtml = "", curMode = "ok", saveUrl = null;',
            'const urls = [], previewBodies = [], cbHandlers = {}, copied = [], toasts = [], listeners = {};',
            'const mkEl = id => ({ id, value: "", textContent: "", innerHTML: "", style: {}, disabled: false, checked: false, focus() {}, addEventListener(t, h) { (listeners[id + ":" + t] ||= []).push(h); } });',
            'const els = Object.fromEntries(["navFilesCount","filesDetailMount","btnTopSync","sarifPicker","repoPill","btnSaveSarif","btnPrComment","lcComposerBody","lcComposerCancel","lcComposerSave"].map(k => [k, mkEl(k)]));',
            'const addBtn = { dataset: { lcAdd: "new:12" }, addEventListener(t, h) { listeners["add:" + t] = [h]; } };',
            'const mount = { querySelectorAll: s => s === "[data-lc-add]" ? [addBtn] : [] };',
            'const cbOutdated = { checked: false, addEventListener: (_, h) => { cbHandlers.outdated = h; } }, copyBtn = { disabled: false, addEventListener: (_, h) => { cbHandlers.copy = h; } };',
            'Object.defineProperty(global, "navigator", { value: { clipboard: { writeText: t => { copied.push(t); return Promise.resolve(); } } }, configurable: true });',
            'global.document = { getElementById: id => id === "pubIncludeOutdatedLc" ? cbOutdated : id === "mCopyPrComment" ? copyBtn : id === "modalBackdrop" ? { classList: { contains: () => modalOpen } } : id === "modalTitle" ? { textContent: modalOpen ? "PR comment preview" : "" } : els[id] || mkEl(id), querySelectorAll: () => [] };',
            'global.fetch = (u, o) => { urls.push(u);',
            '  if (u.startsWith("/api/report-current?")) { const mk = () => curMode === "offline" ? Promise.reject(new Error("server unreachable")) : curMode === "409" ? Promise.resolve({ ok: false, status: 409, text: async () => JSON.stringify({ error: "a newer report run is loaded" }) }) : Promise.resolve({ ok: true, status: 200, text: async () => JSON.stringify({ ok: true, report_run_id: app.reportRunId }) }); return curMode === "hold" ? new Promise(res => { holdCur = () => res(mk()); }) : mk(); }',
            '  if (u.startsWith("/api/line-comment?")) { saveUrl = u; const b = JSON.parse(o.body); return Promise.resolve({ ok: true, status: 200, text: async () => JSON.stringify({ comments: [{ id: "saved", path: b.path, side: b.side, line: b.line, body: b.body, author: b.author, outdated: false }] }) }); }',
            '  previewBodies.push(JSON.parse(o.body)); return Promise.resolve({ ok: true, status: 200, text: async () => JSON.stringify({ markdown: "md-" + previewBodies.length, markdown_bytes: 4, max_bytes: 60000, truncated: false, finding_count: 0, waiver_count: 0, line_comment_count: 1, outdated_line_comment_count: 2, finding_options: [] }) }); };',
            'const app = { page: "files", sarifPath: "run.sarif", reportRunId: 1, reportGen: 0, prCommentModalInstance: 0, selectedFilePath: "src/a.rs", reviewerName: "Alice", defaultAuthor: "r", prDiff: { base_ref: "b1", head_ref: "h1" }, lineCommentsSeq: 0, lineCommentDraftSeq: 0, lineComments: [], lineCommentsLoaded: false, lineCommentsWarning: null, lineCommentComposer: null, lineCommentDraft: "", fileDiffCache: new Map(), fileDiffErrors: new Map() };',
            'const fdiff = { path: "src/a.rs", base_ref: "b1", head_ref: "h1" };',
            'const PR_COMMENT_MODAL_TITLE = "PR comment preview"; function renderFilesView() { wire(); } function renderAll() {} function loadPrDiff() {} function loadLineComments() {} function openModal(t, b, f) { modalOpen = true; lastBodyHtml = b; copyBtn.disabled = String(f || "").includes("disabled"); } function closeModal() { modalOpen = false; } function showToast(m, _, err) { toasts.push({ m, err: !!err }); }',
            fn("escapeHtml"), fn("apiJson", True), fn("resetExplorer"), fn("explorerApi", True), fn("hydrateState"), fn("submitLineComment", True), fn("renderLineCommentComposerHtml"), fn("openPrCommentModal", True),
            f'function wire() {{\n{handlers}\n}}',
            'const tick = () => new Promise(r => setTimeout(r, 0));',
            '(async () => { await openPrCommentModal(); if (!modalOpen || !urls[0].includes("report=run.sarif&run_id=1") || previewBodies[0].include_outdated_line_comments !== false) throw new Error("init");',
            '  curMode = "hold"; const uBefore = urls.length; cbHandlers.copy(); if (copied.length !== 1 || copied[0] !== "md-1" || urls.length !== uBefore) throw new Error("copy sync");',
            '  await tick(); cbOutdated.checked = true; cbHandlers.outdated(); await tick(); if (previewBodies.length !== 2 || !lastBodyHtml.includes("md-2") || copyBtn.disabled) throw new Error("preview B");',
            '  curMode = "409"; holdCur(); await tick(); await tick(); if (copyBtn.disabled || toasts.length !== 0) throw new Error("superseded A touched B");',
            '  cbHandlers.copy(); await tick(); await tick(); if (!copyBtn.disabled || !toasts.some(t => t.err && t.m.includes("older or unchecked report"))) throw new Error("copy 409");',
            '  await openPrCommentModal(); copyBtn.disabled = false; curMode = "offline"; cbHandlers.copy(); await tick(); await tick(); if (!copyBtn.disabled || !toasts.some(t => t.err && t.m.includes("server unreachable"))) throw new Error("copy offline");',
            '  wire(); listeners["add:click"][0](); els.lcComposerBody.value = "keep across reload"; listeners["lcComposerBody:input"].at(-1)();',
            '  await openPrCommentModal(); hydrateState({ sarif_path: "run.sarif", report_run_id: 2, repo_name: "r", git_ref: "HEAD", findings: [], discovered_sarifs: [] });',
            '  if (modalOpen || app.reportRunId !== 2 || app.selectedFilePath !== "src/a.rs" || !app.lineCommentComposer || app.lineCommentDraft !== "keep across reload") throw new Error("same-report reload broke draft/file");',
            '  if (!renderLineCommentComposerHtml("src/a.rs", "new", 12).includes("keep across reload")) throw new Error("composer missing draft");',
            '  await listeners["lcComposerSave:click"].at(-1)();',
            '  if (saveUrl !== "/api/line-comment?report=run.sarif" || app.lineCommentComposer !== null || app.lineComments.length !== 1 || app.lineComments[0].body !== "keep across reload") throw new Error("real Save failed: " + saveUrl);',
            '  listeners["add:click"][0](); els.lcComposerBody.value = "drop on switch"; listeners["lcComposerBody:input"].at(-1)();',
            '  hydrateState({ sarif_path: "other.sarif", report_run_id: 3, repo_name: "r", git_ref: "HEAD", findings: [], discovered_sarifs: [] });',
            '  if (app.selectedFilePath !== null || app.lineCommentComposer !== null || app.lineCommentDraft !== "") throw new Error("different report did not reset"); console.log("PASS"); })().catch(e => { console.error(e); process.exit(1); });',
        ])
        proc = subprocess.run(["node", "-e", js], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, f"{proc.stdout}\n{proc.stderr}")
        self.assertIn("PASS", proc.stdout)


if __name__ == "__main__":
    unittest.main()
