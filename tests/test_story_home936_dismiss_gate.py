import pathlib
import re
import shutil
import subprocess
import unittest

HTML_PATH = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"


@unittest.skipUnless(shutil.which("node"), "node executable not available on PATH")
class TestStoryHome936DismissGateJs(unittest.TestCase):
    def test_dismiss_gate_selector_and_unchanged_dismiss_payload(self):
        script = re.search(r"<script>([\s\S]*?)</script>", HTML_PATH.read_text(encoding="utf-8")).group(1)
        fn = lambda n, a=False: re.search(rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script).group(0)
        js = "\n".join([
            'let failGate = false; const calls = [], toasts = [];',
            'const sel = { value: "medium", style: {}, innerHTML: "", textContent: "" }, dummy = () => ({ value: "", style: {}, innerHTML: "", textContent: "" });',
            'global.document = { getElementById: id => id === "dismissGateSelect" ? sel : dummy() };',
            'const app = { page: "workbench", sarifPath: "r.sarif", dismissGate: "medium", reportGen: 0, busy: false, editingId: null, findings: [], discoveredSarifs: [], fileDiffCache: new Map(), fileDiffErrors: new Map() };',
            'function resetExplorer() {} function renderAll() {} function loadPrDiff() {} function showToast(m, _, err) { toasts.push({ m, err: !!err }); }',
            'async function apiJson(m, u, b) { calls.push({ m, u, b }); if (u === "/api/dismiss-gate" && failGate) throw new Error("invalid"); return { state: { sarif_path: "r.sarif", dismiss_gate: u === "/api/dismiss-gate" ? b.gate : app.dismissGate, repo_name: "r", git_ref: "HEAD", findings: [], discovered_sarifs: [] } }; }',
            fn("escapeHtml"), fn("hydrateState"), fn("setDismissGate", True), fn("doDismiss", True),
            '(async () => {',
            '  await setDismissGate("high"); if (app.dismissGate !== "high" || sel.value !== "high" || calls[0].u !== "/api/dismiss-gate" || calls[0].b.gate !== "high") throw new Error("set high");',
            '  failGate = true; sel.value = "off"; await setDismissGate("off"); if (app.dismissGate !== "high" || sel.value !== "high" || !toasts.some(t => t.err)) throw new Error("revert on error");',
            '  await doDismiss(7, "Accepted risk"); const d = calls[calls.length - 1]; if (d.u !== "/api/dismiss" || d.b.id !== 7 || d.b.reason !== "Accepted risk" || "gate" in d.b) throw new Error("dismiss payload");',
            '  console.log("PASS"); })().catch(e => { console.error(e); process.exit(1); });',
        ])
        proc = subprocess.run(["node", "-e", js], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, f"{proc.stdout}\n{proc.stderr}")
        self.assertIn("PASS", proc.stdout)


if __name__ == "__main__":
    unittest.main()
