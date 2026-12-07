import pathlib
import re
import subprocess
import tempfile
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


class TestStoryHome923ProjectSwitcherJs(unittest.TestCase):
    def test_select_project_preserves_unsaved_editor_buffer_per_project(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        m = re.search(r"<script>([\s\S]*?)</script>", html)
        self.assertIsNotNone(m, "review_workbench.html missing <script> block")
        script = m.group(1)

        # Extract the production selectProject function directly from review_workbench.html.
        fn_match = re.search(
            r"async function selectProject\(index\)\s*\{[\s\S]*?\n\}",
            script,
        )
        self.assertIsNotNone(fn_match, "selectProject function not found")
        select_project_src = fn_match.group(0)

        harness = f"""
const app = {{
  activeProjectIndex: 0,
  findings: [{{ id: 1 }}, {{ id: 2 }}],
  selectedId: 1,
  editingId: 1,
  editDraft: "unsaved custom fix draft for alpha",
  projectEditorBuffers: {{}},
  page: "workbench",
  hubData: null,
  hubLoading: false,
  hubSelectedWorkItem: null,
  hubFetchingWorkItemKey: null,
  commentsOpen: {{}},
  explainCollapsed: {{}},
}};
let prCommentModalInstance = 0;
let renderCount = 0;
const toasts = [];
function toggleProjectMenu() {{}}
function beginRunLoad() {{ return true; }}
function closeModal() {{}}
function clearToasts() {{}}
function resetExplorer() {{}}
function render() {{ renderCount += 1; }}
function loadHubData() {{}}
function showToast(msg) {{ toasts.push(msg); }}
function endRunLoad(nextState) {{
  if (nextState) {{
    app.activeProjectIndex = nextState.active_project_index;
    app.findings = nextState.findings;
  }}
}}

let responses = [
  {{ state: {{ repo_name: "beta", active_project_index: 1, findings: [{{ id: 10 }}] }} }},
  {{ state: {{ repo_name: "alpha", active_project_index: 0, findings: [{{ id: 1 }}, {{ id: 2 }}] }} }},
  {{ state: {{ repo_name: "beta", active_project_index: 1, findings: [{{ id: 10 }}] }} }},
  {{ state: {{ repo_name: "alpha", active_project_index: 0, findings: [{{ id: 2 }}] }} }},
];
async function apiJson(method, path, payload) {{
  if (method !== "POST" || path !== "/api/select-project") throw new Error("unexpected call");
  return responses.shift();
}}

{select_project_src}

(async () => {{
  // 1. Switch Alpha -> Beta while editing #1: Alpha draft is saved, Beta starts clean.
  await selectProject(1);
  if (app.editingId !== null || app.editDraft !== "") {{
    throw new Error("Beta should not inherit Alpha's editor state");
  }}
  // Start editing Beta #10 too.
  app.editingId = 10;
  app.editDraft = "beta unsaved edit";

  // 2. Return Beta -> Alpha: Alpha's unsaved draft for #1 is restored verbatim!
  await selectProject(0);
  if (app.editingId !== 1 || app.editDraft !== "unsaved custom fix draft for alpha") {{
    throw new Error(`Alpha unsaved draft lost on return: editingId=${{app.editingId}} draft=${{app.editDraft}}`);
  }}

  // 3. Switch back to Beta: Beta's unsaved draft for #10 is also restored!
  await selectProject(1);
  if (app.editingId !== 10 || app.editDraft !== "beta unsaved edit") {{
    throw new Error(`Beta unsaved draft lost on return: editingId=${{app.editingId}} draft=${{app.editDraft}}`);
  }}

  // 4. Return to Alpha when #1 was newly excluded: stale buffer is dropped cleanly.
  await selectProject(0);
  if (app.editingId !== null || app.projectEditorBuffers[0] !== undefined) {{
    throw new Error("Excluded finding's editor buffer must be dropped");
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
