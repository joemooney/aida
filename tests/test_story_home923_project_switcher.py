import pathlib
import re
import subprocess
import tempfile
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


class TestStoryHome923ProjectSwitcherJs(unittest.TestCase):
    def test_select_project_preserves_unsaved_editor_buffer_and_stale_tab_isolation(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        m = re.search(r"<script>([\s\S]*?)</script>", html)
        self.assertIsNotNone(m, "review_workbench.html missing <script> block")
        script = m.group(1)

        refresh_match = re.search(
            r"async function refreshProjectPickerBranches\(\)\s*\{[\s\S]*?\n\}",
            script,
        )
        fn_match = re.search(
            r"async function selectProject\(index\)\s*\{[\s\S]*?\n\}",
            script,
        )
        self.assertIsNotNone(refresh_match, "refreshProjectPickerBranches function not found")
        self.assertIsNotNone(fn_match, "selectProject function not found")

        harness = f"""
const app = {{
  stateGeneration: 1,
  projects: [{{ index: 0, name: "alpha", branch: "main" }}, {{ index: 1, name: "beta", branch: "main" }}],
  activeProjectIndex: 0,
  findings: [{{ id: 1 }}, {{ id: 2 }}],
  selectedId: 1,
  editingId: 1,
  editDraft: "alpha initial draft",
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
function renderProjectMenu() {{}}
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
    app.stateGeneration += 1;
  }}
}}

let responses = [
  {{ state: {{ repo_name: "beta", active_project_index: 1, findings: [{{ id: 1 }}] }} }},
  {{ state: {{ repo_name: "alpha", active_project_index: 0, findings: [{{ id: 1 }}, {{ id: 2 }}] }} }},
  {{ state: {{ repo_name: "beta", active_project_index: 1, findings: [{{ id: 1 }}] }} }},
  {{ state: {{ repo_name: "alpha", active_project_index: 0, findings: [{{ id: 2 }}] }} }},
];
let inflightEditHook = null;
async function apiJson(method, path, payload) {{
  if (method === "GET" && path === "/api/projects") {{
    // Simulate a second tab having switched the server to Beta (index 1).
    return {{
      active_project_index: 1,
      projects: [{{ index: 0, name: "alpha", branch: "feat/a" }}, {{ index: 1, name: "beta", branch: "feat/b" }}],
    }};
  }}
  if (method !== "POST" || path !== "/api/select-project") throw new Error("unexpected call");
  if (inflightEditHook) {{
    const hook = inflightEditHook;
    inflightEditHook = null;
    hook();
  }}
  return responses.shift();
}}

{refresh_match.group(0)}
{fn_match.group(0)}

(async () => {{
  // 1. Stale tab isolation (two tabs with overlapping finding ID #1):
  //    Another tab switched server to Beta, then this Alpha tab refreshes the project picker.
  //    Alpha must keep activeProjectIndex === 0 and must NOT misfile Alpha's draft under Beta!
  await refreshProjectPickerBranches();
  if (app.activeProjectIndex !== 0) {{
    throw new Error(`Stale tab overwrote hydrated activeProjectIndex: ${{app.activeProjectIndex}}`);
  }}

  // 2. Typing while switch Alpha -> Beta is in flight: final draft text is captured,
  //    and Beta's overlapping finding #1 does NOT receive Alpha's draft!
  inflightEditHook = () => {{ app.editDraft = "alpha final draft typed mid-switch"; }};
  await selectProject(1);
  if (app.editingId !== null || app.editDraft !== "") {{
    throw new Error("Beta with overlapping finding ID #1 must not inherit Alpha's editor state");
  }}
  if (app.projectEditorBuffers[1] !== undefined) {{
    throw new Error("Alpha draft was misfiled under Beta");
  }}
  // Start editing Beta's finding #1 too.
  app.editingId = 1;
  app.editDraft = "beta unsaved edit";

  // 3. Return Beta -> Alpha: Alpha's mid-switch final draft for #1 is restored verbatim!
  await selectProject(0);
  if (app.editingId !== 1 || app.editDraft !== "alpha final draft typed mid-switch") {{
    throw new Error(`Alpha unsaved draft lost on return: editingId=${{app.editingId}} draft=${{app.editDraft}}`);
  }}

  // 4. Switch back to Beta: Beta's unsaved draft for #1 is restored verbatim!
  await selectProject(1);
  if (app.editingId !== 1 || app.editDraft !== "beta unsaved edit") {{
    throw new Error(`Beta unsaved draft lost on return: editingId=${{app.editingId}} draft=${{app.editDraft}}`);
  }}

  // 5. Return to Alpha when #1 was newly excluded: stale buffer is dropped cleanly.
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
