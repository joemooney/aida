"""Behavioral tests for Review Workbench Home Base work-item filtering, setup snippets, and multi-PR rollup.
trace:STORY-3567 | ai:antigravity
"""
import json
import re
import shutil
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WORKBENCH_HTML = ROOT / "aida-cli-lib/src/review_workbench.html"


def extract_script(html: str) -> str:
    matches = re.findall(r"<script[^>]*>(.*?)</script>", html, re.S)
    assert matches, "no <script> block found in review_workbench.html"
    return max(matches, key=len)


def run_node_harness(js_body: str) -> dict:
    node = shutil.which("node")
    if not node:
        raise unittest.SkipTest("node executable not available on PATH")
    script = extract_script(WORKBENCH_HTML.read_text(encoding="utf-8"))
    # Slice the pure helper block from WORK_ITEM_SETUP_SNIPPETS through summarizeMultiPrRollup.
    start = script.index("const WORK_ITEM_SETUP_SNIPPETS =")
    end = script.index("function renderHubView()")
    helpers = script[start:end]
    # Also extract the exact ciCls helper from renderHubView for styling verification.
    ci_match = re.search(r"const ciCls = [^\n]+;", script)
    assert ci_match, "ciCls helper not found in review_workbench.html"
    harness = f"""
{helpers}
{ci_match.group(0)}
{js_body}
"""
    proc = subprocess.run(
        [node, "-e", harness],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(f"node harness failed (rc={proc.returncode}):\n{proc.stderr}\n{proc.stdout}")
    return json.loads(proc.stdout)


class TestReviewWorkbenchHomeBase(unittest.TestCase):
    def test_ac1_search_and_provider_status_chips(self):
        out = run_node_harness(
            """
const items = [
  {
    key: "STORY-101",
    provider_category: "aida",
    is_unlinked: false,
    high_findings: 2,
    work_item: { id: "STORY-101", provider: "aida", title: "Webhook signing" },
    prs: [{ number: 11, title: "Add HMAC", head_branch: "feat/story-101-hmac", author: "alice", review_status: "current" }],
    local_branches: []
  },
  {
    key: "LIN-77",
    is_unlinked: false,
    high_findings: 0,
    work_item: { id: "LIN-77", provider: "linear", title: "Invoice PDF export" },
    prs: [{ number: 12, title: "Export PDF", head_branch: "feat/lin-77", author: "bob", review_status: "unreviewed" }],
    local_branches: []
  },
  {
    key: "NFR-123",
    is_unlinked: false,
    high_findings: 0,
    work_item: null,
    prs: [],
    local_branches: [{ branch: "feat/nfr-123-latency", review_status: "stale" }]
  },
  {
    key: "ADR-123",
    is_unlinked: false,
    high_findings: 0,
    work_item: null,
    prs: [{ number: 14, title: "Storage ADR", head_branch: "docs/adr-123", author: "carol", review_status: "unreviewed" }],
    local_branches: []
  },
  {
    key: "#42",
    is_unlinked: false,
    high_findings: 0,
    work_item: null,
    prs: [{ number: 15, title: "Fix upload (#42)", head_branch: "fix/upload-42", author: "dave", review_status: "current" }],
    local_branches: []
  },
  {
    key: "Unlinked",
    is_unlinked: true,
    provider_category: "unlinked",
    high_findings: 0,
    work_item: null,
    prs: [{ number: 16, title: "Chore lint", head_branch: "chore/lint", author: "eve", review_status: "unreviewed" }],
    local_branches: []
  }
];

const res = {
  linCategory: workItemProviderKey(items[1], "gitlab"),
  nfrCategory: workItemProviderKey(items[2], "gitlab"),
  adrCategory: workItemProviderKey(items[3], "gitlab"),
  hashOnGitLab: workItemProviderKey(items[4], "gitlab"),
  hashOnGitHub: workItemProviderKey(items[4], "github"),
  customFilter: filterHubWorkItems(items, "", "custom", "all", "gitlab").map(x => x.key),
  aidaFilter: filterHubWorkItems(items, "", "aida", "all", "gitlab").map(x => x.key),
  gitlabFilter: filterHubWorkItems(items, "", "gitlab", "all", "gitlab").map(x => x.key),
  needsReview: filterHubWorkItems(items, "", "all", "needs_review", "gitlab").map(x => x.key),
  staleOnly: filterHubWorkItems(items, "", "all", "stale", "gitlab").map(x => x.key),
  highOnly: filterHubWorkItems(items, "", "all", "high_findings", "gitlab").map(x => x.key),
  byKey: filterHubWorkItems(items, "LIN-77", "all", "all", "gitlab").map(x => x.key),
  byTitle: filterHubWorkItems(items, "Invoice PDF", "all", "all", "gitlab").map(x => x.key),
  byBranch: filterHubWorkItems(items, "nfr-123-latency", "all", "all", "gitlab").map(x => x.key),
  byAuthor: filterHubWorkItems(items, "carol", "all", "all", "gitlab").map(x => x.key)
};
console.log(JSON.stringify(res));
"""
        )
        self.assertEqual(out["linCategory"], "custom")
        self.assertEqual(out["nfrCategory"], "aida")
        self.assertEqual(out["adrCategory"], "aida")
        self.assertEqual(out["hashOnGitLab"], "gitlab")
        self.assertEqual(out["hashOnGitHub"], "github")
        self.assertEqual(out["customFilter"], ["LIN-77"])
        self.assertEqual(out["aidaFilter"], ["STORY-101", "NFR-123", "ADR-123"])
        self.assertEqual(out["gitlabFilter"], ["#42"])
        self.assertEqual(out["needsReview"], ["LIN-77", "ADR-123", "Unlinked"])
        self.assertEqual(out["staleOnly"], ["NFR-123"])
        self.assertEqual(out["highOnly"], ["STORY-101"])
        self.assertEqual(out["byKey"], ["LIN-77"])
        self.assertEqual(out["byTitle"], ["LIN-77"])
        self.assertEqual(out["byBranch"], ["NFR-123"])
        self.assertEqual(out["byAuthor"], ["ADR-123"])

    def test_ac2_setup_snippets_and_ime_preservation_hooks(self):
        html = WORKBENCH_HTML.read_text(encoding="utf-8")
        # IME composition + partial DOM refresh host must preserve #hubWiSearch.
        self.assertIn("compositionstart", html)
        self.assertIn("compositionend", html)
        self.assertIn('id="hubWiResultsHost"', html)
        out = run_node_harness("console.log(JSON.stringify(WORK_ITEM_SETUP_SNIPPETS));")
        self.assertIn("~/.config/aida/review-work-items.toml", out["userSnippet"])
        self.assertIn("JIRA_API_TOKEN", out["userSnippet"])
        self.assertNotIn("JIRA_PAT", out["userSnippet"])
        self.assertIn(".aida/review-rules.toml", out["repoSnippet"])
        self.assertIn("[work_items]", out["repoSnippet"])

    def test_ac3_multi_pr_rollup_and_unlinked_suppression(self):
        out = run_node_harness(
            """
const linkedZeroHigh = {
  key: "STORY-200",
  is_unlinked: false,
  prs: [
    { review_status: "current", ci_status: "Passing", confirmed_count: 2, high_count: 0 },
    { review_status: "stale", ci_status: "Pending", confirmed_count: 1, high_count: 0 }
  ]
};
const linkedWithFail = {
  key: "STORY-201",
  is_unlinked: false,
  prs: [
    { review_status: "current", ci_status: "Passing", confirmed_count: 1, high_count: 1 },
    { review_status: "unreviewed", ci_status: "Failing", confirmed_count: 3, high_count: 2 }
  ]
};
const linkedAllPass = {
  key: "STORY-202",
  is_unlinked: false,
  prs: [
    { review_status: "current", ci_status: "Passing", confirmed_count: 0, high_count: 0 },
    { review_status: "current", ci_status: "Passing", confirmed_count: 0, high_count: 0 }
  ]
};
const unlinkedTwoPrs = {
  key: "Unlinked",
  is_unlinked: true,
  prs: [
    { review_status: "current", ci_status: "Passing", confirmed_count: 1, high_count: 0 },
    { review_status: "stale", ci_status: "Failing", confirmed_count: 1, high_count: 1 }
  ]
};
const rZero = summarizeMultiPrRollup(linkedZeroHigh);
const rFail = summarizeMultiPrRollup(linkedWithFail);
const rPass = summarizeMultiPrRollup(linkedAllPass);
console.log(JSON.stringify({
  rZero,
  rZeroCls: ciCls(rZero.ciStatus),
  rFail,
  rFailCls: ciCls(rFail.ciStatus),
  rPass,
  rPassCls: ciCls(rPass.ciStatus),
  unlinkedRollup: summarizeMultiPrRollup(unlinkedTwoPrs)
}));
"""
        )
        self.assertEqual(out["rZero"]["reviewedCount"], 1)
        self.assertEqual(out["rZero"]["staleCount"], 1)
        self.assertEqual(out["rZero"]["unreviewedCount"], 0)
        self.assertEqual(out["rZero"]["confirmedCount"], 3)
        self.assertEqual(out["rZero"]["highCount"], 0)
        self.assertEqual(out["rZero"]["ciStatus"], "Pending")
        self.assertEqual(out["rZeroCls"], "ci-pend")

        self.assertEqual(out["rFail"]["ciStatus"], "Failing")
        self.assertEqual(out["rFailCls"], "ci-fail")
        self.assertEqual(out["rFail"]["confirmedCount"], 4)
        self.assertEqual(out["rFail"]["highCount"], 3)

        self.assertEqual(out["rPass"]["ciStatus"], "Passing")
        self.assertEqual(out["rPassCls"], "ci-pass")
        self.assertIsNone(out["unlinkedRollup"])


if __name__ == "__main__":
    unittest.main()
