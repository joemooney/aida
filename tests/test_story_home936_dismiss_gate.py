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
            'global.document = { getElementById: id => id === "dismissGateSelect" ? sel : (modal[id] || dummy()), querySelector: () => null };',
            'let modal = {}; const mkEl = (p={}) => ({ value: "", disabled: false, checked: false, style: {}, innerHTML: "", textContent: "", _ev: {}, addEventListener(e, f) { this._ev[e] = f; }, focus() {}, ...p });',
            'const app = { page: "workbench", sarifPath: "a.sarif", dismissGate: "medium", dismissGateSaving: false, dismissGateEpoch: 0, runLoadGateEpoch: 0, loadingRun: false, reportGen: 0, busy: false, editingId: null, findings: [{ id: 1, fingerprint: "fp1", path: "cfg.json", severity: "medium", category: "bug", start_line: 1, message: "A-1" }], discoveredSarifs: [], fileDiffCache: new Map(), fileDiffErrors: new Map() };',
            'function resetExplorer() {} function renderAll() {} function resetRunPicker() {} function loadPrDiff() {} function detectLang() { return "rust"; } function highlightCode(s) { return s; } function closeModal() { modal = {}; } function openModal() { modal = { ackReasonInput: mkEl(), ackPreviewWrap: mkEl(), ackPreview: mkEl(), mSubmitAck: mkEl({ disabled: true }), mCancelAck: mkEl(), ackModeWaiver: mkEl({ disabled: true }), ackModeSarif: mkEl({ checked: true }), ackModeWaiverLbl: mkEl(), ackWaiverNote: mkEl(), ackReasonLbl: mkEl() }; } function showToast(m, _, err) { toasts.push({ m, err: !!err }); }',
            'async function apiJson(m, u, b) { calls.push({ m, u, b }); if (u === "/api/waiver-preview") return b.id === 1 ? { eligible: false, ineligible_reason: "no JSON comments" } : { eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- " + (b.reason || "<explain>") }; if (u === "/api/dismiss-gate") { if (failGate) throw new Error("invalid"); if (holdGate === "arm") return new Promise(res => { holdGate = () => res({ dismiss_gate: b.gate }); }); return { dismiss_gate: b.gate }; } return { state: { sarif_path: app.sarifPath, dismiss_gate: app.dismissGate, repo_name: "r", git_ref: "HEAD", findings: app.findings, discovered_sarifs: [] } }; }',
            fn("escapeHtml"), fn("hydrateState"), fn("beginRunLoad"), fn("endRunLoad"), fn("setDismissGate", True), fn("doDismiss", True), fn("dismissRequiresReason"), fn("openAcknowledgeModal"),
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
            '  // 5. Late report snapshot after setDismissGate confirms keeps confirmed gate; selector disabled during load.',
            '  if (!beginRunLoad() || !sel.disabled) throw new Error("selector not disabled during load");',
            '  await setDismissGate("off"); if (calls[calls.length - 1].u === "/api/dismiss-gate") throw new Error("wrote during load");',
            '  app.loadingRun = false; await setDismissGate("off");',
            '  endRunLoad({ sarif_path: "c.sarif", dismiss_gate: "high", repo_name: "r", git_ref: "HEAD", findings: app.findings, discovered_sarifs: [] });',
            '  if (sel.disabled || app.dismissGate !== "off" || sel.value !== "off") throw new Error("late snapshot overwrote gate");',
            '  // 6. Combined dialog: JSON disables waiver & calls /api/dismiss; .rs shows exact server preview.',
            '  openAcknowledgeModal(app.findings[0]); await new Promise(r => setTimeout(r, 5));',
            '  if (!modal.ackModeWaiver.disabled || !modal.ackModeSarif.checked) throw new Error("JSON must disable waiver");',
            '  modal.ackReasonInput.value = "ok"; modal.ackReasonInput._ev.input(); await modal.mSubmitAck._ev.click();',
            '  if (calls[calls.length - 1].u !== "/api/dismiss") throw new Error("JSON must call /api/dismiss");',
            '  openAcknowledgeModal({ id: 2, fingerprint: "fp2", path: "a.rs", severity: "high", category: "bug", start_line: 2 }); await new Promise(r => setTimeout(r, 5));',
            '  if (modal.ackModeWaiver.disabled || !modal.ackModeWaiver.checked || !modal.ackPreview.innerHTML.includes("    // aida-review:allow(bug) -- ")) throw new Error("rs preview mismatch");',
            '  console.log("PASS"); })().catch(e => { console.error(e); process.exit(1); });',
        ])
        proc = subprocess.run(["node", "-e", js], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, f"{proc.stdout}\n{proc.stderr}")
        self.assertIn("PASS", proc.stdout)


if __name__ == "__main__":
    unittest.main()
