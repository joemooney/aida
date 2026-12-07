import pathlib
import re
import subprocess
import tempfile
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


class TestStoryHome923ProjectSwitcherJs(unittest.TestCase):
    def test_confirm_discard_disabled_during_switch_and_stale_tab_reload_only(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        # No per-project saved editor buffer state or nonexistent render() call may remain.
        self.assertNotIn("projectEditorBuffers", html)

        m = re.search(r"<script>([\s\S]*?)</script>", html)
        self.assertIsNotNone(m, "review_workbench.html missing <script> block")
        script = m.group(1)

        def extract_fn(name, is_async=False):
            prefix = "async " if is_async else ""
            fm = re.search(rf"{prefix}function {name}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script)
            self.assertIsNotNone(fm, f"{name} function not found")
            return fm.group(0)

        mark_stale_src = extract_fn("markTabProjectStale")
        refresh_src = extract_fn("refreshProjectPickerBranches", is_async=True)
        disable_src = extract_fn("setFixEditorDisabled")
        select_src = extract_fn("selectProject", is_async=True)

        harness = f"""
const elements = {{
  fixEditor: {{ disabled: false, value: "alpha draft" }},
  actSaveDraft: {{ disabled: false }},
  actSaveApply: {{ disabled: false }},
  staleProjectBanner: {{ style: {{ display: "none" }} }},
  staleProjectBannerText: {{ textContent: "" }},
  btnReloadStaleTab: {{ dataset: {{}}, addEventListener() {{}} }},
}};
global.document = {{
  getElementById(id) {{ return elements[id] || null; }},
  querySelectorAll() {{ return []; }},
}};
let confirmAnswer = false;
let confirmCalls = 0;
global.window = {{
  confirm(msg) {{ confirmCalls += 1; return confirmAnswer; }},
  location: {{ reload() {{}} }},
}};

const app = {{
  stateGeneration: 1,
  projects: [{{ index: 0, name: "alpha", branch: "main" }}, {{ index: 1, name: "beta", branch: "main" }}],
  activeProjectIndex: 0,
  findings: [{{ id: 1 }}],
  selectedId: 1,
  editingId: 1,
  editDraft: "alpha unsaved draft",
  switchingProject: false,
  tabStaleProject: false,
  page: "workbench",
  hubData: null,
  hubLoading: false,
  hubSelectedWorkItem: null,
  hubFetchingWorkItemKey: null,
  commentsOpen: {{}},
  explainCollapsed: {{}},
}};
let prCommentModalInstance = 0;
let postCalls = 0;
let sawDisabledDuringSwitch = false;
function toggleProjectMenu() {{}}
function renderProjectMenu() {{}}
function beginRunLoad() {{ return true; }}
function closeModal() {{}}
function clearToasts() {{}}
function resetExplorer() {{}}
function loadHubData() {{}}
function showToast() {{}}
function endRunLoad(nextState) {{
  if (nextState) {{
    app.activeProjectIndex = nextState.active_project_index;
    app.findings = nextState.findings;
    app.stateGeneration += 1;
  }}
}}

let projectsResponse = {{
  active_project_index: 0,
  projects: [{{ index: 0, name: "alpha", branch: "main" }}, {{ index: 1, name: "beta", branch: "main" }}],
}};
async function apiJson(method, url, payload) {{
  if (app.tabStaleProject) throw new Error("stale tab blocked");
  if (method === "GET" && url === "/api/projects") return projectsResponse;
  if (method === "POST" && url === "/api/select-project") {{
    postCalls += 1;
    // Verify editor is disabled and switchingProject is true while request is in flight!
    sawDisabledDuringSwitch = elements.fixEditor.disabled === true && app.switchingProject === true;
    return {{ state: {{ repo_name: "beta", active_project_index: 1, findings: [{{ id: 1 }}] }} }};
  }}
  throw new Error("unexpected request");
}}

{mark_stale_src}
{refresh_src}
{disable_src}
{select_src}

(async () => {{
  // 1. Unsaved text + Cancel: stays on Alpha, keeps draft, sends zero requests.
  confirmAnswer = false;
  await selectProject(1);
  if (confirmCalls !== 1 || postCalls !== 0 || app.activeProjectIndex !== 0 || app.editingId !== 1) {{
    throw new Error("Cancel must stay on Alpha with draft intact");
  }}

  // 2. Unsaved text + Confirm: editor disabled during switch, draft discarded (never carried to Beta's #1).
  confirmAnswer = true;
  await selectProject(1);
  if (!sawDisabledDuringSwitch) {{
    throw new Error("Editor must be disabled while project switch is loading");
  }}
  if (app.activeProjectIndex !== 1 || app.editingId !== null || app.editDraft !== "" || app.switchingProject) {{
    throw new Error("Confirmed switch must discard draft and switch cleanly");
  }}

  // 3. Two tabs with overlapping finding ID #1: another tab switches server back to Alpha (0)
  //    while this tab is on Beta (1). refreshProjectPickerBranches keeps activeProjectIndex === 1,
  //    marks tab stale with Reload banner, and blocks further switches!
  projectsResponse = {{
    active_project_index: 0,
    projects: [{{ index: 0, name: "alpha", branch: "main" }}, {{ index: 1, name: "beta", branch: "main" }}],
  }};
  await refreshProjectPickerBranches();
  if (app.activeProjectIndex !== 1 || !app.tabStaleProject || elements.staleProjectBanner.style.display !== "flex") {{
    throw new Error("Stale tab must keep its index, set tabStaleProject, and show reload banner");
  }}
  const postsBefore = postCalls;
  await selectProject(0);
  if (postCalls !== postsBefore) {{
    throw new Error("Stale tab must not send project switch requests");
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
