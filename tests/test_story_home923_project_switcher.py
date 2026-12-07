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

        api_json_src = extract_fn("apiJson", is_async=True)
        load_hub_src = extract_fn("loadHubData", is_async=True)
        mark_stale_src = extract_fn("markTabProjectStale")
        refresh_src = extract_fn("refreshProjectPickerBranches", is_async=True)
        disable_src = extract_fn("setFixEditorDisabled")
        select_src = extract_fn("selectProject", is_async=True)

        harness = f"""
const elements = {{
  fixEditor: {{ disabled: false, readOnly: false, value: "alpha draft" }},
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
  projects: [{{ index: 0, name: "alpha", branch: "main" }}, {{ index: 1, name: "beta", branch: "main" }}, {{ index: 2, name: "gamma", branch: "main" }}],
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
  hubLoadSeq: 0,
  hubSelectedWorkItem: null,
  hubFetchingWorkItemKey: null,
  commentsOpen: {{}},
  explainCollapsed: {{}},
}};
let prCommentModalInstance = 0;
let postCalls = 0;
let sawDisabledDuringSwitch = false;
let resolveSlowHub = null;
let lastSelectGenHeader = null;
let rejectSelectWith409 = false;
function toggleProjectMenu() {{}}
function renderProjectMenu() {{}}
function renderHubView() {{}}
function beginRunLoad() {{ return true; }}
function closeModal() {{}}
function clearToasts() {{}}
function resetExplorer() {{}}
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
  projects: app.projects,
}};
global.fetch = async (url, opts) => {{
  if (url === "/api/hub") {{
    return await new Promise(resolve => {{ resolveSlowHub = resolve; }});
  }}
  if (url === "/api/projects") {{
    return {{ ok: true, status: 200, text: async () => JSON.stringify(projectsResponse) }};
  }}
  if (url === "/api/select-project") {{
    postCalls += 1;
    lastSelectGenHeader = opts.headers["X-Aida-Generation"] || null;
    sawDisabledDuringSwitch = elements.fixEditor.disabled === true && app.switchingProject === true;
    if (rejectSelectWith409) {{
      return {{ ok: false, status: 409, text: async () => JSON.stringify({{ error: "active project or review run changed; reload state before retrying" }}) }};
    }}
    return {{ ok: true, status: 200, text: async () => JSON.stringify({{ state: {{ repo_name: "beta", active_project_index: 1, findings: [{{ id: 1 }}] }} }}) }};
  }}
  throw new Error("unexpected fetch: " + url);
}};

{api_json_src}
{load_hub_src}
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

  // 2. Unsaved text + Confirm: editor disabled during switch, sends X-Aida-Generation, discards draft.
  confirmAnswer = true;
  await selectProject(1);
  if (!sawDisabledDuringSwitch || lastSelectGenHeader !== "1") {{
    throw new Error("Switch must disable editor and send X-Aida-Generation");
  }}
  if (app.activeProjectIndex !== 1 || app.editingId !== null || app.editDraft !== "" || app.switchingProject) {{
    throw new Error("Confirmed switch must discard draft and switch cleanly");
  }}

  // 3. Slow Home Base refresh at gen=2 -> user switches SARIF report (gen=3) and types a fix
  //    -> late 409 conflict arrives for gen=2: MUST ignore it; typed text stays intact & editable!
  const slowHub = loadHubData(false);
  app.stateGeneration = 3;
  app.hubLoadSeq += 1;
  app.editingId = 1;
  app.editDraft = "typed in new report";
  elements.fixEditor.value = "typed in new report";
  elements.fixEditor.disabled = false;
  elements.fixEditor.readOnly = false;
  resolveSlowHub({{ ok: false, status: 409, text: async () => JSON.stringify({{ error: "active project or review run changed; reload state before retrying" }}) }});
  await slowHub;
  if (app.tabStaleProject || elements.fixEditor.readOnly || elements.fixEditor.disabled || app.editDraft !== "typed in new report") {{
    throw new Error("Late 409 from old generation must not discard draft or lock current tab");
  }}

  // 4. Two tabs: another tab switched projects, so Tab A (gen=3) selecting a 3rd project gets 409.
  //    Tab A becomes stale, disables saves, and keeps typed text visible + readOnly for copying!
  rejectSelectWith409 = true;
  confirmAnswer = true;
  await selectProject(2);
  if (!app.tabStaleProject || app.activeProjectIndex !== 1 || lastSelectGenHeader !== "3") {{
    throw new Error("Stale 409 on select-project must lock tab without changing activeProjectIndex");
  }}
  if (!elements.fixEditor.readOnly || elements.fixEditor.disabled || app.editDraft !== "typed in new report" || !elements.actSaveDraft.disabled || !elements.actSaveApply.disabled) {{
    throw new Error("Stale tab must keep typed text visible/readOnly and disable saves");
  }}
  const postsBefore = postCalls;
  await selectProject(0);
  if (postCalls !== postsBefore) {{
    throw new Error("Stale tab must not send further project switch requests");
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
