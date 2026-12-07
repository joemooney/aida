import pathlib
import re
import subprocess
import tempfile
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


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
  lineCommentComposer: {{ path: "src/a.rs", side: "new", line: 12 }},
  lineCommentDraft: "still typing <draft> & \\"quote\\"",
  lineCommentsSeq: 0,
}};
let redraws = 0;
function renderFilesView() {{ redraws += 1; }}

let resolveSlowGet = null;
let failNextPost = false;
let capturedPostBody = null;
async function explorerApi(method, url, body) {{
  if (method === "GET" && url === "/api/line-comments") {{
    return new Promise(res => {{ resolveSlowGet = res; }});
  }}
  if (method === "POST" && url === "/api/line-comment") {{
    capturedPostBody = body;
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

  // 3. Failed save (e.g. 409 head changed) keeps composer open & typed text intact.
  failNextPost = true;
  let caught = false;
  try {{
    await submitLineComment("src/a.rs", "new", 12, app.lineCommentDraft);
  }} catch {{
    caught = true;
  }}
  if (!caught || !app.lineCommentComposer || !app.lineCommentDraft.includes("still typing")) {{
    throw new Error("Failed save must preserve typed text and open composer");
  }}
  if (!capturedPostBody || capturedPostBody.base_sha !== app.prDiff.base_ref || capturedPostBody.head_sha !== app.prDiff.head_ref) {{
    throw new Error("POST /api/line-comment must send displayed base_sha and head_sha");
  }}

  // 4. Stale older GET response arriving AFTER a newer POST save must NOT overwrite newer comments!
  failNextPost = false;
  const slowGetPromise = loadLineComments(true);
  await submitLineComment("src/a.rs", "new", 12, app.lineCommentDraft);
  if (app.lineCommentComposer !== null || app.lineCommentDraft !== "") {{
    throw new Error("Successful own save must clear composer and draft");
  }}
  if (app.lineComments.length !== 1 || app.lineComments[0].id !== "lc-new") {{
    throw new Error("Successful save must update app.lineComments");
  }}
  resolveSlowGet({{ comments: [], warning: "stale" }});
  await slowGetPromise;
  if (app.lineComments.length !== 1 || app.lineComments[0].id !== "lc-new") {{
    throw new Error("Stale GET response overwrote newer saved line comments!");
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


if __name__ == "__main__":
    unittest.main()
