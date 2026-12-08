import pathlib
import re
import subprocess
import tempfile
import unittest


HTML_PATH = pathlib.Path(__file__).resolve().parents[1] / "aida-cli-lib" / "src" / "review_workbench.html"


# trace:STORY-b6b1278890774ef993d2ebc327862470-936 | ai:antigravity
class TestStoryHome936DismissRebuttal(unittest.TestCase):
    def test_severity_gate_rebuttal_never_vetoes_and_signoff_modes(self):
        html = HTML_PATH.read_text(encoding="utf-8")
        script = re.search(r"<script>([\s\S]*?)</script>", html).group(1)
        fn = lambda n, a=False: re.search(
            rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", script
        ).group(0)
        harness = "\n".join(
            [
                fn("escapeHtml"),
                fn("commentPrefixForPath"),
                fn("dismissRequiresReason"),
                fn("doDismiss", True),
                fn("openDismissSignOffModal"),
                r"""
const calls = [], listeners = {};
const mkEl = id => ({
  id, value: "", textContent: "", innerHTML: "", disabled: false, maxLength: 0, style: {},
  focus() {},
  addEventListener(ev, cb) { (listeners[id + ":" + ev] ||= []).push(cb); },
});
const els = Object.fromEntries([
  "dismissReasonInput","dismissCodePreviewWrap","ackPreview","dismissReasonLabel",
  "dismissCharCount","btnRebutDismiss","dismissRebutMount","dismissGateSelect",
  "mSubmitDismiss","mCancelDismiss"
].map(k => [k, mkEl(k)]));
const modeRadios = [
  { value: "code", addEventListener(ev, cb) { (listeners["mode:code:" + ev] ||= []).push(cb); } },
  { value: "sarif", addEventListener(ev, cb) { (listeners["mode:sarif:" + ev] ||= []).push(cb); } },
];
global.document = {
  getElementById: id => els[id] || null,
  querySelectorAll: s => s.includes("dismissMode") ? modeRadios : [],
};
const finding = { id: 7, path: "src/auth.rs", start_line: 12, severity: "high", category: "security", mode: "confirmed", existing_code: "x == y", fingerprint: "fp7" };
const app = { sarifPath: "r1.sarif", reportGen: 1, busy: false, editingId: null, dismissGate: "medium", findings: [finding] };
let rebutHold = null;
async function apiJson(method, url, body) {
  calls.push({ method, url, body });
  if (url.startsWith("/api/rebut-dismiss")) {
    const out = () => ({ verdict: "pushback", summary: 'Risk <script>alert(1)</script> remains' });
    return rebutHold ? new Promise(res => { rebutHold = () => res(out()); }) : out();
  }
  return { state: { sarif_path: "r1.sarif", findings: [] }, shifted: [] };
}
function detectLang() { return "rust"; }
function highlightCode(s) { return escapeHtml(s); }
function openModal() {}
function closeModal() {}
function hydrateState() {}
function renderAll() {}
function showToast() {}

// 1. Severity gate matrix.
if (!dismissRequiresReason({ severity: "high" }, "medium") || !dismissRequiresReason({ severity: "medium" }, "medium") || dismissRequiresReason({ severity: "low" }, "medium")) {
  throw new Error("medium gate mismatch");
}
if (dismissRequiresReason({ severity: "medium" }, "high") || !dismissRequiresReason({ severity: "critical" }, "high") || dismissRequiresReason({ severity: "critical" }, "off")) {
  throw new Error("high/off gate mismatch");
}

(async () => {
  // 2. Open modal on high finding -> submit disabled until rationale typed.
  openDismissSignOffModal(finding, { mode: "code" });
  if (!els.mSubmitDismiss.disabled || !els.btnRebutDismiss.disabled) {
    throw new Error("empty rationale must disable submit and rebut on gated finding");
  }
  els.dismissReasonInput.value = "Validated upstream";
  listeners["dismissReasonInput:input"].at(-1)();
  if (els.mSubmitDismiss.disabled || els.btnRebutDismiss.disabled) {
    throw new Error("non-empty rationale must enable submit and rebut");
  }

  // 3. Stale rebuttal dropped if user edits rationale mid-flight.
  rebutHold = true;
  const stale = listeners["btnRebutDismiss:click"].at(-1)();
  els.dismissReasonInput.value = "Updated rationale after check";
  listeners["dismissReasonInput:input"].at(-1)();
  rebutHold(); await stale;
  if (els.dismissRebutMount.innerHTML.includes("pushes back")) {
    throw new Error("stale rebuttal survived rationale edit");
  }

  // 4. Fresh AI pushback escapes HTML and NEVER disables human sign-off; submit calls /api/acknowledge with rebuttal metadata.
  rebutHold = null;
  await listeners["btnRebutDismiss:click"].at(-1)();
  if (!calls.at(-1).url.includes("?report=r1.sarif")) throw new Error("rebuttal must bind report query");
  if (els.dismissRebutMount.innerHTML.includes("<script>") || !els.dismissRebutMount.innerHTML.includes("AI pushes back")) {
    throw new Error("rebuttal output not rendered or not escaped");
  }
  if (els.mSubmitDismiss.disabled) throw new Error("AI pushback must NEVER veto human sign-off");
  await listeners["mSubmitDismiss:click"].at(-1)();
  const ack = calls.at(-1);
  if (ack.url !== "/api/acknowledge" || ack.body.rebuttal_verdict !== "pushback" || !ack.body.rebuttal_summary.includes("Risk")) {
    throw new Error("unified sign-off did not submit expected acknowledge payload: " + JSON.stringify(ack));
  }

  // 5. Switch to SARIF-only mode -> submits to /api/dismiss with gate.
  openDismissSignOffModal(finding, { mode: "sarif" });
  els.dismissReasonInput.value = "Accepted risk";
  listeners["dismissReasonInput:input"].at(-1)();
  await listeners["mSubmitDismiss:click"].at(-1)();
  const dis = calls.at(-1);
  if (dis.url !== "/api/dismiss" || dis.body.gate !== "medium" || dis.body.reason !== "Accepted risk") {
    throw new Error("SARIF-only sign-off did not submit expected dismiss payload: " + JSON.stringify(dis));
  }
  console.log("PASS");
})().catch(e => { console.error(e); process.exit(1); });
""",
            ]
        )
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
