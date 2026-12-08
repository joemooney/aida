import pathlib
import re
import shutil
import subprocess
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


@unittest.skipUnless(shutil.which("node"), "node executable not available on PATH")
class TestStoryHome936DismissGateJs(unittest.TestCase):
    def test_dismiss_gate_selector_serialization_report_isolation_and_toolbar_wrap(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        topbar_css = re.search(r"\.topbar-right\s*\{([^}]*)\}", html).group(1)
        self.assertIn("flex-wrap: wrap", topbar_css)
        self.assertNotIn("flex-shrink: 0", topbar_css)
        script = re.search(r"<script>([\s\S]*?)</script>", html).group(1)
        fn = lambda n, a=False: re.search(rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script).group(0)
        js = "\n".join([
            'let failGate = false, holdGate = null; const calls = [], toasts = [];',
            'const sel = { value: "medium", disabled: false, style: {}, innerHTML: "", textContent: "" }, dummy = () => ({ value: "", disabled: false, style: {}, innerHTML: "", textContent: "" });',
            'global.document = { getElementById: id => id === "dismissGateSelect" ? sel : dummy() };',
            'const app = { page: "workbench", sarifPath: "a.sarif", dismissGate: "medium", dismissGateSaving: false, reportGen: 0, busy: false, editingId: null, findings: [{ id: 1, message: "A-1" }], discoveredSarifs: [], fileDiffCache: new Map(), fileDiffErrors: new Map() };',
            'function resetExplorer() {} function renderAll() {} function loadPrDiff() {} function showToast(m, _, err) { toasts.push({ m, err: !!err }); }',
            'async function apiJson(m, u, b) { calls.push({ m, u, b }); if (u === "/api/dismiss-gate") { if (failGate) throw new Error("invalid"); if (holdGate === "arm") return new Promise(res => { holdGate = () => res({ dismiss_gate: b.gate }); }); return { dismiss_gate: b.gate }; } return { state: { sarif_path: app.sarifPath, dismiss_gate: app.dismissGate, repo_name: "r", git_ref: "HEAD", findings: app.findings, discovered_sarifs: [] } }; }',
            fn("escapeHtml"), fn("hydrateState"), fn("setDismissGate", True), fn("doDismiss", True),
            '(async () => {',
            '  // 1. Delayed gate response across report switch (shared finding id=1) never overwrites report B.',
            '  holdGate = "arm"; const p1 = setDismissGate("high"); if (!sel.disabled) throw new Error("not disabled while saving");',
            '  // 2. Overlapping second write while disabled is ignored (serialized).',
            '  await setDismissGate("off"); if (calls.length !== 1) throw new Error("overlap sent second POST");',
            '  hydrateState({ sarif_path: "b.sarif", dismiss_gate: "medium", repo_name: "r", git_ref: "HEAD", findings: [{ id: 1, message: "B-1" }], discovered_sarifs: [] });',
            '  holdGate(); await p1;',
            '  if (sel.disabled || app.sarifPath !== "b.sarif" || app.findings[0].message !== "B-1" || app.dismissGate !== "high" || sel.value !== "high") throw new Error("delayed gate clobbered report B");',
            '  // 3. Error restores last server-confirmed gate and re-enables selector.',
            '  failGate = true; sel.value = "off"; await setDismissGate("off"); if (sel.disabled || app.dismissGate !== "high" || sel.value !== "high" || !toasts.some(t => t.err)) throw new Error("revert on error");',
            '  // 4. doDismiss still sends {id, reason} only (no gate).',
            '  failGate = false; await doDismiss(1, "Accepted risk"); const d = calls[calls.length - 1]; if (d.u !== "/api/dismiss" || d.b.id !== 1 || d.b.reason !== "Accepted risk" || "gate" in d.b) throw new Error("dismiss payload");',
            '  console.log("PASS"); })().catch(e => { console.error(e); process.exit(1); });',
        ])
        proc = subprocess.run(["node", "-e", js], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, f"{proc.stdout}\n{proc.stderr}")
        self.assertIn("PASS", proc.stdout)


if __name__ == "__main__":
    unittest.main()
