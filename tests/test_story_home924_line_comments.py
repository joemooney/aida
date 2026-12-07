import pathlib
import re
import subprocess
import tempfile
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


class TestStoryHome924LineCommentsJs(unittest.TestCase):
    def test_production_escape_html_and_line_comment_renderer(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        m = re.search(r"<script>([\s\S]*?)</script>", html)
        self.assertIsNotNone(m, "review_workbench.html missing <script> block")
        script = m.group(1)

        # Extract the REAL production escapeHtml and renderLineCommentCardHtml helpers directly.
        esc_match = re.search(r"function escapeHtml\(s\)\s*\{[\s\S]*?\n\}", script)
        card_match = re.search(r"function renderLineCommentCardHtml\(c\)\s*\{[\s\S]*?\n\}", script)
        self.assertIsNotNone(esc_match, "production escapeHtml not found")
        self.assertIsNotNone(card_match, "production renderLineCommentCardHtml not found")

        harness = f"""
{esc_match.group(0)}
{card_match.group(0)}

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
  if (out.includes(raw)) {{
    throw new Error(`Unescaped payload survived production escapeHtml: ${{raw}}\\n${{out}}`);
  }}
}}
for (const expected of [
  'data-line-comment-id="lc-&quot; onclick=&quot;evil()"',
  'data-lc-author="Mallory &lt;script&gt;alert(1)&lt;/script&gt; &quot;x&quot; &#39;y&#39;"',
  'title="from commit &quot;abc&quot; &lt;tag&gt;"',
  '&lt;img src=x onerror=alert(2)&gt; &amp; &quot;quoted&quot; &#39;single&#39;',
  'Outdated',
]) {{
  if (!out.includes(expected)) {{
    throw new Error(`Expected escaped fragment missing: ${{expected}}\\n${{out}}`);
  }}
}}
console.log("PASS");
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
