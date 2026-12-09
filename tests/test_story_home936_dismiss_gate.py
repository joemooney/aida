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
            'let failGate = false, holdGate = null, holdScope = null, pvQueue = [], ackQueue = [], ack409 = false; const calls = [], toasts = [];',
            'const sel = { value: "medium", disabled: false, style: {}, innerHTML: "", textContent: "" }, dummy = () => ({ value: "", disabled: false, style: {}, innerHTML: "", textContent: "" });',
            'global.document = { getElementById: id => id === "dismissGateSelect" ? sel : (modal[id] || dummy()), querySelector: () => null };',
            'let modal = {}; const mkEl = (p={}) => ({ value: "", disabled: false, checked: false, style: {}, innerHTML: "", textContent: "", _ev: {}, addEventListener(e, f) { this._ev[e] = f; }, focus() {}, ...p });',
            'const fJson = { id: 1, fingerprint: "fp1", path: "cfg.json", severity: " high ", category: "bug", start_line: 1, message: "A-1" };',
            'const fRs = { id: 2, fingerprint: "fp2", path: "a.rs", severity: "high", category: "bug", start_line: 2, message: "A-2" };',
            'const app = { page: "workbench", sarifPath: "a.sarif", dismissGate: "medium", dismissGateSaving: false, dismissGateEpoch: 0, runLoadGateEpoch: 0, loadingRun: false, reportGen: 0, busy: false, editingId: null, findings: [fJson, fRs], discoveredSarifs: [], fileDiffCache: new Map(), fileDiffErrors: new Map() };',
            'function resetExplorer() {} function renderAll() {} function resetRunPicker() {} function loadPrDiff() {} function detectLang() { return "rust"; } function highlightCode(s) { return s; } function closeModal() { modal = {}; } function openModal() { modal = { ackReasonInput: mkEl(), ackPreviewWrap: mkEl(), ackPreview: mkEl(), mSubmitAck: mkEl({ disabled: true }), mCancelAck: mkEl(), ackModeWaiver: mkEl({ disabled: true, checked: false }), ackModeSarif: mkEl({ checked: false }), ackModeWaiverLbl: mkEl(), ackWaiverNote: mkEl(), ackReasonLbl: mkEl() }; } function showToast(m, _, err) { toasts.push({ m, err: !!err }); }',
            'async function apiJson(m, u, b) { calls.push({ m, u, b }); if (u === "/api/waiver-preview") { if (pvQueue.length) return pvQueue.shift()(b); return b.id === 1 ? { eligible: false, ineligible_reason: "no JSON comments" } : { eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- " + (b.reason || "<explain>") }; } if (u === "/api/acknowledge") { if (ackQueue.length) return ackQueue.shift()(b); if (ack409) { ack409 = false; const e = new Error("preview changed"); e.status = 409; e.data = { error: "preview changed", eligible: true, target_line: 3, comment_line: "    // aida-review:allow(bug) -- " + b.reason }; throw e; } } if (u === "/api/hub/open-scope") return new Promise(res => { holdScope = () => res({ state: { sarif_path: "c.sarif", dismiss_gate: "high", repo_name: "r", git_ref: "HEAD", findings: [fJson, fRs], discovered_sarifs: [] } }); }); if (u === "/api/dismiss-gate") { if (failGate) throw new Error("invalid"); if (holdGate === "arm") return new Promise(res => { holdGate = () => res({ dismiss_gate: b.gate }); }); return { dismiss_gate: b.gate }; } return { state: { sarif_path: app.sarifPath, dismiss_gate: app.dismissGate, repo_name: "r", git_ref: "HEAD", findings: app.findings, discovered_sarifs: [] } }; }',
            fn("escapeHtml"), fn("hydrateState"), fn("beginRunLoad"), fn("endRunLoad"), fn("doHubOpenScope", True), fn("setDismissGate", True), fn("doDismiss", True), fn("dismissRequiresReason"), fn("openAcknowledgeModal"),
            '(async () => {',
            '  // 1. Delayed gate response across report switch (shared finding id=1) never overwrites report B.',
            '  holdGate = "arm"; const p1 = setDismissGate("high"); if (!sel.disabled) throw new Error("not disabled while saving");',
            '  await setDismissGate("off"); if (calls.length !== 1) throw new Error("overlap sent second POST");',
            '  hydrateState({ sarif_path: "b.sarif", dismiss_gate: "medium", repo_name: "r", git_ref: "HEAD", findings: [{ id: 1, message: "B-1" }], discovered_sarifs: [] });',
            '  holdGate(); await p1;',
            '  if (sel.disabled || app.sarifPath !== "b.sarif" || app.findings[0].message !== "B-1" || app.dismissGate !== "high" || sel.value !== "high") throw new Error("delayed gate clobbered report B");',
            '  // 2. Error restores last server-confirmed gate; doDismiss sends {id, reason} only.',
            '  failGate = true; sel.value = "off"; await setDismissGate("off"); if (sel.disabled || app.dismissGate !== "high" || sel.value !== "high" || !toasts.some(t => t.err)) throw new Error("revert on error");',
            '  failGate = false; await doDismiss(1, "Accepted risk"); const d = calls[calls.length - 1]; if (d.u !== "/api/dismiss" || d.b.id !== 1 || d.b.reason !== "Accepted risk" || "gate" in d.b) throw new Error("dismiss payload");',
            '  // 3. Real doHubOpenScope + setDismissGate promise race: late report keeps confirmed gate.',
            '  holdGate = "arm"; const pGate = setDismissGate("off"); const pLoad = doHubOpenScope("pr-1");',
            '  if (!sel.disabled) throw new Error("selector not disabled during load");',
            '  holdGate(); await pGate; holdScope(); await pLoad;',
            '  if (sel.disabled || app.sarifPath !== "c.sarif" || app.dismissGate !== "off" || sel.value !== "off") throw new Error("late real load overwrote gate");',
            '  // 4. Padded severity " high " requires rationale under medium gate; choice stays a choice.',
            '  app.dismissGate = "medium"; if (!dismissRequiresReason(" high ")) throw new Error("padded high must require reason");',
            '  let resInit; pvQueue.push(() => new Promise(r => { resInit = r; }));',
            '  openAcknowledgeModal(fRs);',
            '  if (modal.ackModeWaiver.checked || modal.ackModeSarif.checked) throw new Error("neither option preselected during check");',
            '  modal.ackModeSarif.checked = true; modal.ackModeSarif._ev.change();',
            '  resInit({ eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- <explain>" }); await new Promise(r => setTimeout(r, 5));',
            '  if (!modal.ackModeSarif.checked || modal.ackModeWaiver.checked) throw new Error("user SARIF choice overridden");',
            '  // 5. Failed/ineligible JSON check makes waiver unavailable and never silently selects SARIF.',
            '  openAcknowledgeModal(fJson); await new Promise(r => setTimeout(r, 5));',
            '  if (!modal.ackModeWaiver.disabled || modal.ackModeSarif.checked || !modal.mSubmitAck.disabled) throw new Error("JSON must not silently switch to SARIF");',
            '  modal.ackModeSarif.checked = true; modal.ackModeSarif._ev.change();',
            '  if (!modal.mSubmitAck.disabled) throw new Error("padded high blank reason must stay disabled");',
            '  modal.ackReasonInput.value = "ok"; modal.ackReasonInput._ev.input(); await modal.mSubmitAck._ev.click();',
            '  if (calls[calls.length - 1].u !== "/api/dismiss") throw new Error("JSON SARIF submit failed");',
            '  // 6. Edit invalidates preview immediately; late out-of-order preview ignored; 409 updates dialog.',
            '  openAcknowledgeModal(fRs); await new Promise(r => setTimeout(r, 5));',
            '  if (!modal.ackModeWaiver.checked || !modal.mSubmitAck.disabled) throw new Error("waiver preselected, blank disabled");',
            '  let resOld, resNew; pvQueue.push(() => new Promise(r => { resOld = r; }), () => new Promise(r => { resNew = r; }));',
            '  modal.ackReasonInput.value = "old"; modal.ackReasonInput._ev.input();',
            '  if (!modal.mSubmitAck.disabled) throw new Error("submit must disable immediately on edit");',
            '  modal.ackReasonInput.value = "new"; modal.ackReasonInput._ev.input();',
            '  resNew({ eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- new" }); await new Promise(r => setTimeout(r, 5));',
            '  resOld({ eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- old" }); await new Promise(r => setTimeout(r, 5));',
            '  if (modal.mSubmitAck.disabled || !modal.ackPreview.innerHTML.includes("-- new")) throw new Error("late preview clobbered new preview");',
            '  ack409 = true; await modal.mSubmitAck._ev.click();',
            '  const a409 = calls[calls.length - 1];',
            '  if (a409.u !== "/api/acknowledge" || a409.b.expected_target_line !== 2 || !modal.ackReasonInput || !modal.ackWaiverNote.textContent.includes("Target line 3")) throw new Error("409 did not keep modal open with fresh preview");',
            '  // 7. Edit before initial eligibility triggers preview and still preselects waiver; delayed first answer ignored.',
            '  let r1, r2; pvQueue.push(() => new Promise(r => { r1 = r; }), () => new Promise(r => { r2 = r; }));',
            '  openAcknowledgeModal(fRs); modal.ackReasonInput.value = "early"; modal.ackReasonInput._ev.input();',
            '  r2({ eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- early" }); await new Promise(r => setTimeout(r, 5));',
            '  r1({ eligible: true, target_line: 2, comment_line: "    // aida-review:allow(bug) -- <explain>" }); await new Promise(r => setTimeout(r, 5));',
            '  if (!modal.ackModeWaiver.checked || modal.mSubmitAck.disabled || !modal.ackPreview.innerHTML.includes("-- early")) throw new Error("early edit did not preselect/enable waiver");',
            '  // 8. 409 ignored when text changed in flight; stays disabled until current text preview resolves.',
            '  let rej409, resCur; ackQueue.push(() => new Promise((_, j) => { rej409 = j; })); pvQueue.push(() => new Promise(r => { resCur = r; }));',
            '  const p409 = modal.mSubmitAck._ev.click(); modal.ackReasonInput.value = "edited"; modal.ackReasonInput._ev.input();',
            '  const e409 = new Error("stale"); e409.status = 409; e409.data = { error: "stale", eligible: true, target_line: 3, comment_line: "    // aida-review:allow(bug) -- early" }; rej409(e409); await p409;',
            '  if (!modal.mSubmitAck.disabled) throw new Error("stale 409 re-enabled submit after edit");',
            '  resCur({ eligible: true, target_line: 3, comment_line: "    // aida-review:allow(bug) -- edited" }); await new Promise(r => setTimeout(r, 5));',
            '  if (modal.mSubmitAck.disabled || !modal.ackPreview.innerHTML.includes("-- edited")) throw new Error("current preview did not enable submit");',
            '  // 9. Late success & error after a second dialog opens leave second dialog open and its text intact.',
            '  let resOk, rejErr; ackQueue.push(() => new Promise(r => { resOk = r; }), () => new Promise((_, j) => { rejErr = j; }));',
            '  const pOk = modal.mSubmitAck._ev.click(); openAcknowledgeModal(fJson); modal.ackReasonInput.value = "keep-ok";',
            '  resOk({ state: { sarif_path: "c.sarif", dismiss_gate: "medium", repo_name: "r", git_ref: "HEAD", findings: [fJson, fRs], discovered_sarifs: [] } }); await pOk;',
            '  if (!modal.ackReasonInput || modal.ackReasonInput.value !== "keep-ok") throw new Error("late success clobbered second dialog");',
            '  openAcknowledgeModal(fRs); await new Promise(r => setTimeout(r, 5)); modal.ackReasonInput.value = "x"; modal.ackReasonInput._ev.input(); await new Promise(r => setTimeout(r, 5));',
            '  const pErr = modal.mSubmitAck._ev.click(); openAcknowledgeModal(fJson); modal.ackReasonInput.value = "keep-err";',
            '  rejErr(new Error("boom")); await pErr;',
            '  if (!modal.ackReasonInput || modal.ackReasonInput.value !== "keep-err") throw new Error("late error clobbered second dialog");',
            '  console.log("PASS"); })().catch(e => { console.error(e); process.exit(1); });',
        ])
        proc = subprocess.run(["node", "-e", js], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, f"{proc.stdout}\n{proc.stderr}")
        self.assertIn("PASS", proc.stdout)


if __name__ == "__main__":
    unittest.main()
