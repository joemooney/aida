# Running the Full ReviewBench Regression Suite with a Specific AIDA Binary

<!-- trace:DOC-208 | ai:claude -->

This guide explains how to compile `aida` from `main` or any branch on a second machine (or fetch a pinned binary via GitLab `gitlab.joemooney.com`), verify your environment with a **2-minute 1-PR smoke test**, run the full 32-PR showcase and 4-PR diagnostic ReviewBench regression suites (including **no-Claude / Codex-only** mode), and compare against locked apples-to-apples baselines.

---

## 0. Quick Start on a Second Machine: Build from Source + 2-Minute 1-PR Smoke Test

Compiling `main` (or any branch) on a second machine + having Codex/OpenAI tokens is **sufficient** to run AIDA reviews and ReviewBench A/B regression tests — **no Claude access is needed**.

Besides compiling `aida`, you only need:
1. **Codex CLI (`codex`)** signed in with your OpenAI/Codex tokens (used for both Finder and Challenger),
2. **`bwrap` (`bubblewrap`)** working with unprivileged user namespaces (required by AIDA's zero-tool confinement),
3. **Node.js (>= 20) + `npm`** and a clone of the public `review-bench/ReviewBench` repo at pinned commit `86b8fd6` (provides the official strict judge, `golden/` annotations, and `corpus/manifest.json`), and
4. **Optional `codegraph` CLI** (omit with `--no-codegraph` for the first smoke test; install later to enable `--codegraph on`).

> **Note on branches vs. `candidate-v3`:** Compiling `main` is great for verifying your environment and locking a second-machine baseline. `candidate-v3` (the `87.2%` showcase binary) is not merged to `main` yet; once your 1-PR smoke test works, you can test any pushed feature/candidate branch by compiling it, or fetch the pre-built `aida-bench/candidate-v3` tarball from GitLab (Section 1B).

### Step 0a — Build `aida` from Source & Run Preflight Checks

```bash
# 1. Build aida from main (or any branch you want to test)
cd /path/to/aida
git checkout main && git pull
cargo build --release -p aida-cli
export AIDA_BIN="$(pwd)/target/release/aida"

# 2. Verify host prerequisites before spending any tokens
"$AIDA_BIN" --version
codex --version
bwrap --ro-bind / / /bin/true && echo "bwrap: OK"
node --version && npm --version
command -v codegraph && codegraph --version || echo "codegraph: not installed (fine for smoke test with --no-codegraph)"
```

> **Locked-down Linux `bwrap` check:** If `bwrap --ro-bind / / /bin/true` fails (e.g. `Operation not permitted` or `setting up uid map`), unprivileged user namespaces are restricted on that host (common with Ubuntu AppArmor `kernel.apparmor_restrict_unprivileged_userns=1` or locked-down kernels). Fix `bwrap` first before running full regressions so confinement matches production.

### Step 0b — Install the Public ReviewBench Strict Judge (One Time)

```bash
export JUDGE_DIR="$HOME/aida-bench/ReviewBench"
git clone https://github.com/review-bench/ReviewBench.git "$JUDGE_DIR"
(cd "$JUDGE_DIR" && git checkout 86b8fd6 && npm ci)
```

For judge authentication:
- **Codex OAuth (matches the reference-machine runs verbatim):** `--provider openai-codex --model gpt-6.2-sol` (uses `PI_CODING_AGENT_DIR` or default `~/.pi/agent` OAuth credentials).
- **Standard OpenAI API key:** `export OPENAI_API_KEY="<key>"` and pass `--provider openai --model <model>`.
- Keep `--provider` and `--model` identical across baseline and candidate runs so comparisons stay apples-to-apples.

### Step 0c — Run the 2-Minute 1-PR Smoke Test (`AA-Factory/aafactory-prototype#17`)

This public showcase PR (`case-10`) touches **1 Python file** with **3 High ground-truth bugs** and finishes review + strict scoring in ~2 minutes:

```bash
export SMOKE="$HOME/aida-bench/smoke-case-10"
export BASE="e7f558c7360abac335af2df22f4ed376992b30ab"
export HEAD="a1978cb75950a879df8805e4a5f373eb6678f6f9"
rm -rf "$SMOKE" && mkdir -p "$SMOKE/score-input"

# 1. Clone target PR repo and check out pinned head
git clone https://github.com/AA-Factory/aafactory-prototype.git "$SMOKE/wt"
git -C "$SMOKE/wt" fetch origin "$BASE" "$HEAD"
git -C "$SMOKE/wt" checkout --detach "$HEAD"

# 2. Run AIDA in Codex-only mode (--no-codegraph for the first smoke test)
(cd "$SMOKE/wt" && timeout 1800 "$AIDA_BIN" review prepare \
  --from "$BASE" --to "$HEAD" \
  --run-review \
  --agent codex --effort high \
  --adversarial --challenger-agent codex --challenger-effort high \
  --follow-up --no-codegraph --no-save-sarif --json \
  > "$SMOKE/review.raw.out" 2> "$SMOKE/review.stderr.log")

# 3. Extract review.json + normalize findings for ReviewBench
python3 - "$SMOKE" "$BASE" "$HEAD" <<'PY'
import json, pathlib, sys
smoke, base, head = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
raw = smoke.joinpath("review.raw.out").read_text()
bundle = json.JSONDecoder().raw_decode(raw[raw.index("{"):])[0]
smoke.joinpath("review.json").write_text(json.dumps(bundle, indent=2) + "\n")
findings = []
for f in bundle.get("anchored_findings") or ():
    span = f.get("resolved_span") or {}
    s = span.get("start_line") or f.get("start_line") or 0
    e = span.get("end_line") or f.get("end_line") or s
    findings.append({
        "producer": "aida", "file": f["path"], "message": f["message"],
        "start_line": s, "end_line": e,
        "source": {"type": "aida", "alignment": "on_chosen_head" if s else "unanchored"},
    })
cand = {"pr": {"repo": "https://github.com/AA-Factory/aafactory-prototype", "pr_number": 17, "base": base, "head": head}, "findings": findings}
smoke.joinpath("score-input/case-10.json").write_text(json.dumps(cand, indent=2) + "\n")
adv = bundle.get("adversarial") or {}
print(f"Review OK: findings={len(findings)}, unchallenged={len(adv.get('unchallenged') or [])}")
PY

# 4. Score with official strict judge (switch --provider/--model if using OPENAI_API_KEY)
"$JUDGE_DIR/node_modules/.bin/tsx" "$JUDGE_DIR/scripts/eval/eval.ts" \
  --strict --provider openai-codex --model gpt-6.2-sol \
  --candidate "$SMOKE/score-input" \
  --golden "$JUDGE_DIR/golden" \
  --manifest "$JUDGE_DIR/corpus/manifest.json" \
  --snapshot-dir "$SMOKE/wt" \
  --output "$SMOKE/score.json"

# 5. Print summary
python3 - "$SMOKE/score.json" <<'PY'
import json, pathlib, sys
m = json.loads(pathlib.Path(sys.argv[1]).read_text())["micro"]
ov = m["overall"]
hi = m.get("by_severity", {}).get("high", {})
md = m.get("by_severity", {}).get("medium", {})
hm_c = hi.get("golden_covered_count", 0) + md.get("golden_covered_count", 0)
hm_t = hi.get("golden_tp_count", 0) + md.get("golden_tp_count", 0)
traps = ov.get("golden_fp_triggered_count") or ov.get("golden_fp_hit_count") or 0
print(f"Smoke score: Hi={hi.get('golden_covered_count',0)}/{hi.get('golden_tp_count',0)} "
      f"(P={hi.get('matched_tp_count',0)}/{hi.get('matched_count',0)}) | "
      f"H+M={hm_c}/{hm_t} | AugP={ov.get('augmented_precision',0)*100:.1f}% | Traps={traps}")
PY
```

**What success looks like:** `unchallenged=0`, `Traps=0`, `score.json` written cleanly, and `Hi=2/3` or `3/3`. Once that works, you can install `codegraph` (removing `--no-codegraph`), copy `historical-showcase-roster.reconstructed.json` (24 KB, public GitHub PR list) + `run_exp_v2.py` to the second machine, and scale up from a 5-PR subset to the full 32-PR showcase suite.

---

## 1. Publishing & Fetching a Specific `aida` Binary on GitLab

AIDA's self-hosted GitLab project is `ai/aida` (numeric project ID **`2`**) on `https://gitlab.joemooney.com`.

### A. Fetching an Official Release Binary from GitLab

Official tagged releases (`v0.17.0`, `latest`, etc.) are mirrored into the GitLab Generic Package Registry at:
`https://gitlab.joemooney.com/api/v4/projects/2/packages/generic/aida/<VERSION>/aida-linux-x86_64.tar.gz`

Fetch and install a pinned release on a second machine:

```bash
# Option 1: Direct curl download + extract into a versioned directory
VERSION="v0.17.0"   # or "latest"
mkdir -p "$HOME/aida-bench/bin/$VERSION"
curl --fail --location \
  "https://gitlab.joemooney.com/api/v4/projects/2/packages/generic/aida/${VERSION}/aida-linux-x86_64.tar.gz" \
  -o /tmp/aida-${VERSION}.tar.gz
tar -xzf /tmp/aida-${VERSION}.tar.gz -C "$HOME/aida-bench/bin/$VERSION" aida
export AIDA_BIN="$HOME/aida-bench/bin/$VERSION/aida"
"$AIDA_BIN" --version
sha256sum "$AIDA_BIN"

# Option 2: Using scripts/install.sh (note: set AIDA_GITLAB_PROJECT_ID=2 for ai/aida)
AIDA_GITLAB_PROJECT_ID=2 ./scripts/install.sh --host gitlab --version v0.17.0 --prefix "$HOME/aida-bench/bin/v0.17.0"
```

> **Note:** `scripts/install.sh` defaults `AIDA_GITLAB_PROJECT_ID` to `joemooney%2Faida`. For `gitlab.joemooney.com`, always pass `AIDA_GITLAB_PROJECT_ID=2` (or `ai%2Faida`).

### B. Publishing & Fetching a Candidate / Pre-Release Binary (`aida-bench` Package)

To test an unreleased candidate (such as `candidate-v3`) or the baseline binary (`baseline-ffb8613897e`) without touching the official `aida/latest` release package, publish under a separate generic package name `aida-bench` with a `SHA256SUMS` file.

**On the build machine (requires a valid GitLab `api`-scoped PAT in `GITLAB_TOKEN`):**

```bash
TAG="candidate-v3"
SRC_BIN="$AIDA_BENCH_DIR/reviewbench-true-scores-2026-12-08/bin/aida-candidate-v3"   # $AIDA_BENCH_DIR: the build machine's benchmark output directory

# Optional: strip debug symbols first to shrink ~120 MB -> ~25 MB (~9 MB .tar.gz)
TMPDIR=$(mktemp -d)
cp "$SRC_BIN" "$TMPDIR/aida"
# strip "$TMPDIR/aida"   # omit if you want the exact unstripped binary hash to match the reference-machine runs
tar -C "$TMPDIR" -czf "$TMPDIR/aida-linux-x86_64.tar.gz" aida
(cd "$TMPDIR" && sha256sum aida aida-linux-x86_64.tar.gz > SHA256SUMS)

REGISTRY="https://gitlab.joemooney.com/api/v4/projects/2/packages/generic/aida-bench/${TAG}"
curl --fail-with-body --header "PRIVATE-TOKEN: $GITLAB_TOKEN" \
  --upload-file "$TMPDIR/aida-linux-x86_64.tar.gz" "${REGISTRY}/aida-linux-x86_64.tar.gz"
curl --fail-with-body --header "PRIVATE-TOKEN: $GITLAB_TOKEN" \
  --upload-file "$TMPDIR/SHA256SUMS" "${REGISTRY}/SHA256SUMS"
rm -rf "$TMPDIR"
```

**On the second machine (fetch + verify exact binary hash):**

```bash
TAG="candidate-v3"
DEST="$HOME/aida-bench/bin/${TAG}"
mkdir -p "$DEST"
REGISTRY="https://gitlab.joemooney.com/api/v4/projects/2/packages/generic/aida-bench/${TAG}"

# Add --header "PRIVATE-TOKEN: $GITLAB_TOKEN" if the project requires auth from your network
curl --fail --location "${REGISTRY}/aida-linux-x86_64.tar.gz" -o "$DEST/aida-linux-x86_64.tar.gz"
curl --fail --location "${REGISTRY}/SHA256SUMS" -o "$DEST/SHA256SUMS"
tar -C "$DEST" -xzf "$DEST/aida-linux-x86_64.tar.gz" aida
(cd "$DEST" && sha256sum -c SHA256SUMS)

export AIDA_BIN="$DEST/aida"
"$AIDA_BIN" --version
```

> **glibc compatibility note:** Binaries built on Ubuntu 24.04 link against `glibc 2.39`. If the second machine runs an older glibc (check `ldd --version`), either use an official CI release tarball built on the older CI base image or build the exact commit on that machine with `cargo build --release -p aida-cli`.

---

## 2. Second-Machine Prerequisites & Runner Modes (No-Claude vs. Dual-Finder)

Verify these tools are installed and signed in on the machine:

1. **Core tools:** `git`, `python3` (>= 3.10), `node` (>= 20) + `npm`, `bwrap` (`bubblewrap`, required for zero-tool confinement).
2. **CodeGraph:** `codegraph` on `PATH` (`codegraph --version`) so `codegraph init -y` builds `.codegraph/codegraph.db`.
3. **Model runners:**
   - **Codex-only environment (NO Claude required):** Only `codex` CLI is required (`codex --version`). Both the Finder and Challenger run on `codex`, and the strict ReviewBench judge (`--provider openai-codex --model gpt-6.2-sol`) also uses OpenAI/Codex only — **zero Claude access needed**.
   - **Dual-Finder environment (reference machine / Claude-enabled host):** Requires both `codex` and `claude` CLIs.
   - **Alternative non-Claude second Finder (optional):** If you have another supported non-Claude CLI on that machine (e.g., `agy`, `opencode`, or `pi`), you can pass `--second-finder <vendor>` — just keep the exact same Finder/Challenger flags for both baseline and candidate runs.
4. **ReviewBench strict judge:**
   - Have the ReviewBench evaluation harness checked out at `$JUDGE_DIR` (containing `scripts/eval/eval.ts`, `golden/`, `corpus/manifest.json`) with dependencies installed (`npm ci` / `npm install` so `$JUDGE_DIR/node_modules/.bin/tsx` exists).
   - Configure judge credentials in `$PI_CODING_AGENT_DIR` (`--provider openai-codex --model gpt-6.2-sol`). Keep the judge provider and model identical across before/after comparisons.

> **Important apples-to-apples rule for no-Claude runs:** Do **not** compare a Codex-only (`--finders single`) run directly against the reference-machine Dual-Finder (Codex + Claude) baseline (`82.2%`). On a no-Claude machine, run the baseline binary (`aida-baseline-ffb8613897e`) once in Codex-only mode to lock your **Codex-only baseline**, then measure every candidate binary's delta against that Codex-only baseline. Use Claude tokens on the reference machine only for final Dual-Finder verification of winning candidates.

---

## 3. Dataset Boundaries & Repo Mirror Setup

There are three distinct PR sets — **keep their boundaries strictly separate**:

| Dataset | Size | Purpose | Visibility / Rule |
|---|---:|---|---|
| **Showcase regression suite (`showcase`)** | 32 PRs | Non-regression verification across public GitHub PRs | Public GitHub PRs (`historical-showcase-roster.reconstructed.json`). Safe to clone on demand from GitHub. |
| **Diagnostic set (`blind-four`)** | 4 PRs | Recall/error-analysis iteration | **Identities sealed** — never print repo names, PR numbers, URLs, or file snippets in docs, commits, or public logs. Transfer roster/mirrors privately if running on a second machine. |
| **Sealed holdout (`baseline-14`)** | 7 PRs | Final blinded evaluation only | **NEVER inspect or iterate on these PRs.** |

### Populating Local Repo Mirrors for the 32 Public Showcase PRs

Each entry in `historical-showcase-roster.reconstructed.json` provides `{ "nwo": "owner/repo", "pr_number": N, "base": "<sha>", "head": "<sha>" }`. Populate a reusable mirror cache once:

```bash
export REPO_CACHE="$HOME/aida-bench/repos"
mkdir -p "$REPO_CACHE"

python3 - "$ROSTER_JSON" "$REPO_CACHE" <<'PY'
import json, pathlib, subprocess, sys
picks = json.loads(pathlib.Path(sys.argv[1]).read_text())["picks"]
cache = pathlib.Path(sys.argv[2])
for p in picks:
    nwo, pr, base, head = p["nwo"], p["pr_number"], p["base"], p["head"]
    dst = cache / f"{nwo.replace('/', '__')}__{pr}"
    if not dst.exists():
        subprocess.run(["git", "clone", "--no-checkout", f"https://github.com/{nwo}.git", str(dst)], check=True)
    for sha in (base, head):
        if subprocess.run(["git", "-C", str(dst), "cat-file", "-e", f"{sha}^{{commit}}"], capture_output=True).returncode != 0:
            subprocess.run(["git", "-C", str(dst), "fetch", "--depth=1", "origin", sha], check=True)
print(f"Prepared {len(picks)} repos in {cache}")
PY
```

---

## 4. Exact Per-PR Review & Strict Scoring Procedure

Every regression run must use identical flags and isolated per-case directories so before/after results are strictly comparable.

### Step 1 — Clean Checkout + CodeGraph Index

```bash
# Given: $SRC_REPO, $BASE_SHA, $HEAD_SHA, $CASE_DIR, $AIDA_BIN
rm -rf "$CASE_DIR/mirror" "$CASE_DIR/wt"
git clone --shared --no-checkout "$SRC_REPO" "$CASE_DIR/mirror"
git -C "$CASE_DIR/mirror" checkout --detach "$HEAD_SHA"

# Build CodeGraph AST index (omit only when running --codegraph off ablation)
(cd "$CASE_DIR/mirror" && codegraph init -y > "$CASE_DIR/codegraph.log" 2>&1)
test -s "$CASE_DIR/mirror/.codegraph/codegraph.db"

git -C "$CASE_DIR/mirror" worktree add --detach "$CASE_DIR/wt" "$HEAD_SHA"
```

### Step 2 — Uniform `aida review prepare` Invocation

**Mode A — Codex-Only (machine without Claude access):**

```bash
(cd "$CASE_DIR/wt" && timeout 3600 "$AIDA_BIN" review prepare \
  --from "$BASE_SHA" --to "$HEAD_SHA" \
  --run-review \
  --agent codex --effort high \
  --adversarial --challenger-agent codex --challenger-effort high \
  --follow-up --no-save-sarif --json \
  > "$CASE_DIR/review.raw.out" 2> "$CASE_DIR/review.stderr.log")
```

*(Note: omitting `--challenger-effort` in same-vendor Codex mode lets AIDA automatically step up Challenger effort one tier from `high` to `xhigh`, which is useful if you want stronger self-challenge without Claude — just keep the flag choice identical across baseline and candidate runs.)*

**Mode B — Dual-Finder (Codex + Claude, reference machine / Claude-enabled host):**

```bash
(cd "$CASE_DIR/wt" && timeout 3600 "$AIDA_BIN" review prepare \
  --from "$BASE_SHA" --to "$HEAD_SHA" \
  --run-review \
  --agent codex --effort high \
  --second-finder claude --second-finder-effort high \
  --adversarial --challenger-agent codex --challenger-effort high \
  --follow-up --no-save-sarif --json \
  > "$CASE_DIR/review.raw.out" 2> "$CASE_DIR/review.stderr.log")
```

Verify the run is clean before scoring:
- Parse the JSON object from `review.raw.out` into `review.json`.
- Confirm `base_ref == $BASE_SHA`, `head_ref == $HEAD_SHA`.
- Confirm `adversarial.unchallenged` is empty (`unchallenged_count == 0`) and `codegraph_context.total_touched_symbols` is populated when CodeGraph is ON.
- Record `aida --version`, `sha256sum "$AIDA_BIN"`, and `sha256sum "$CASE_DIR/mirror/.codegraph/codegraph.db"` in `provenance.json`.

### Step 3 — Normalize Findings & Run Strict Official Judge (Codex/OpenAI-Only, No Claude)

Normalize `review.json`'s `anchored_findings` into `$CASE_DIR/score-input/case-NN.json`:

```json
{
  "pr": { "repo": "https://github.com/<nwo>", "pr_number": 123, "base": "<base>", "head": "<head>" },
  "findings": [
    {
      "producer": "aida",
      "file": "<path>",
      "message": "<message>",
      "start_line": 42,
      "end_line": 45,
      "source": { "type": "aida", "alignment": "on_chosen_head" }
    }
  ]
}
```

Reset the detached worktree to a clean `$HEAD_SHA` (`git reset --hard "$HEAD_SHA" && git clean -fdx`), then score:

```bash
PI_CODING_AGENT_DIR="$BENCH_ROOT/pi-dir" \
"$JUDGE_DIR/node_modules/.bin/tsx" "$JUDGE_DIR/scripts/eval/eval.ts" \
  --strict --provider openai-codex --model gpt-6.2-sol \
  --candidate "$CASE_DIR/score-input" \
  --golden "$JUDGE_DIR/golden" \
  --manifest "$JUDGE_DIR/corpus/manifest.json" \
  --snapshot-dir "$CASE_DIR/wt" \
  --output "$CASE_DIR/score.json"
```

---

## 5. Running the Full Suite in Batch (`run_exp_v2.py`) & Splitting Across Machines

### Codex-Only (Machine Without Claude Access)

```bash
# 1. Lock the Codex-only baseline once with the baseline binary:
python3 run_exp_v2.py exp-showcase-codex-only-baseline \
  --dataset showcase \
  --codegraph on --finders single --challenger codex \
  --aida-bin "$BASELINE_AIDA_BIN" \
  --timeout 3600 \
  $(seq 1 32)

# 2. Run any candidate binary under the exact same Codex-only flags:
python3 run_exp_v2.py exp-showcase-codex-only-<tag> \
  --dataset showcase \
  --codegraph on --finders single --challenger codex \
  --aida-bin "$AIDA_BIN" \
  --timeout 3600 \
  $(seq 1 32)

# 3. 4-PR diagnostic set (Codex-only, private roster/mirrors required; never logs identities):
python3 run_exp_v2.py exp-blind4-codex-only-<tag> \
  --dataset blind-four \
  --codegraph on --finders single --challenger codex \
  --aida-bin "$AIDA_BIN" \
  --timeout 3600 \
  1 2 3 4
```

### Dual-Finder (Codex + Claude Host)

```bash
python3 run_exp_v2.py exp-showcase-<tag> \
  --dataset showcase \
  --codegraph on --finders dual --challenger codex \
  --aida-bin "$AIDA_BIN" \
  --timeout 3600 \
  $(seq 1 32)
```

### Resuming & Splitting Token Budget Across Machines

- **Automatic resume:** `run_exp_v2.py` skips any `case-NN` that already has `score.json`, and reuses an existing `review.json` if a run was interrupted during scoring.
- **Splitting across machines:** Only combine `case-NN` directories across machines when **both** machines used the **exact same binary SHA-256 AND the exact same `--finders`/`--challenger`/`--codegraph` mode** (e.g., both Codex-only). Do not mix `--finders single` cases and `--finders dual` cases inside one experiment directory.
- **Scoring offload trick:** Even for a Dual-Finder review run on the reference machine, `score.json` uses only OpenAI/Codex (`gpt-6.2-sol`), so you can copy `case-NN/review.json` from the reference machine to a second machine and run all strict judge scoring on that machine's tokens.
- **Porting `run_exp_v2.py` to another workstation:** Update the 5 path constants at the top of `run_exp_v2.py` (`HIST_ROOT`, `OUT_ROOT`, `JUDGE`, `TRY_REPOS`, `BASE_REPOS`) to match that machine's directories.

---

## 6. Aggregating Scores & Comparing to Locked Baselines

Aggregate micro metrics across all `case-*/score.json` and `case-*/provenance.json` files in an experiment directory:

```bash
python3 - "$EXP_DIR" <<'PY'
import glob, json, pathlib, sys
exp = pathlib.Path(sys.argv[1])
scores = sorted(exp.glob("case-*/score.json"))
def g(d, k): return d.get(k, 0)
hi_cov = hi_tot = hi_tp = hi_m = hi_utp = hi_ufp = 0
hm_cov = hm_tot = hm_tp = hm_m = 0
ov_tp = ov_fp = ov_utp = ov_ufp = traps = total_findings = unch = 0
hashes, modes = set(), set()
for sp in scores:
    sc = json.loads(sp.read_text())["micro"]
    ov = sc["overall"]
    hi = sc.get("by_severity", {}).get("high", {})
    md = sc.get("by_severity", {}).get("medium", {})
    hi_cov += g(hi, "golden_covered_count"); hi_tot += g(hi, "golden_tp_count")
    hi_tp += g(hi, "matched_tp_count"); hi_m += g(hi, "matched_count")
    hi_utp += g(hi, "unmatched_tp_count"); hi_ufp += g(hi, "unmatched_fp_count")
    hm_cov += g(hi, "golden_covered_count") + g(md, "golden_covered_count")
    hm_tot += g(hi, "golden_tp_count") + g(md, "golden_tp_count")
    hm_tp += g(hi, "matched_tp_count") + g(md, "matched_tp_count")
    hm_m += g(hi, "matched_count") + g(md, "matched_count")
    ov_tp += g(ov, "matched_tp_count"); ov_fp += g(ov, "matched_count") - g(ov, "matched_tp_count")
    ov_utp += g(ov, "unmatched_tp_count"); ov_ufp += g(ov, "unmatched_fp_count")
    traps += g(ov, "golden_fp_triggered_count") or g(ov, "golden_fp_hit_count")
    pp = sp.parent / "provenance.json"
    if pp.exists():
        pr = json.loads(pp.read_text())
        total_findings += pr.get("anchored_findings", 0)
        unch += pr.get("unchallenged_count", 0)
        hashes.add(pr.get("aida_sha256", "")[:12])
        modes.add(f"{pr.get('finders')}/{pr.get('challenger')}/cg={pr.get('codegraph_mode')}")
def f1(r, p): return (2 * r * p / (r + p)) if (r + p) else 0.0
hi_r = hi_cov / hi_tot if hi_tot else 0.0
hi_p = hi_tp / hi_m if hi_m else 0.0
hm_r = hm_cov / hm_tot if hm_tot else 0.0
hm_p = hm_tp / hm_m if hm_m else 0.0
ov_augp = (ov_tp + ov_utp) / (ov_tp + ov_fp + ov_utp + ov_ufp) if (ov_tp + ov_fp + ov_utp + ov_ufp) else 0.0
hi_augp = (hi_tp + hi_utp) / (hi_m + hi_utp + hi_ufp) if (hi_m + hi_utp + hi_ufp) else 0.0
print(f"Cases: {len(scores)} | Mode(s): {sorted(modes)} | Binary SHA(s): {sorted(hashes)} | Findings: {total_findings} | Unchallenged: {unch} | Traps: {traps}")
print(f"High Grounded F1: {f1(hi_r, hi_p)*100:.1f}% (R={hi_cov}/{hi_tot}={hi_r*100:.1f}%, P={hi_tp}/{hi_m}={hi_p*100:.1f}%, High AugP={hi_augp*100:.1f}%)")
print(f"H+M  Grounded F1: {f1(hm_r, hm_p)*100:.1f}% (R={hm_cov}/{hm_tot}={hm_r*100:.1f}%, P={hm_tp}/{hm_m}={hm_p*100:.1f}%)")
print(f"Overall AugP:     {ov_augp*100:.1f}%")
PY
```

### Locked Reference Baselines

| Run | Mode | Dataset | High Grounded F1 | High R / P | H+M Grounded F1 | Overall AugP | Traps | Unchallenged |
|---|---|---|---:|---|---:|---:|---:|---:|
| `exp-codex-challenger-cg` | Dual (Codex+Claude) + Codex Chall + CG ON | 32-PR showcase | **82.2%** | `28/39` R, `25/26` P | **74.8%** | **92.6%** | 0 | 0 |
| `exp-showcase-candidate-v3` | Dual (Codex+Claude) + Codex Chall + CG ON | 32-PR showcase | **87.2%** (`+5.0pp`) | `31/39` R, `28/29` P | **76.3%** | **90.3%** | 0 | 0 |
| `exp-blind4-codex-cg` | Dual (Codex+Claude) + Codex Chall + CG ON | 4-PR diagnostic | **45.5%** | `5/17` R, `4/4` P | **65.8%** | **94.1%** | 0 | 0 |
| `exp-blind4-candidate-v3` | Dual (Codex+Claude) + Codex Chall + CG ON | 4-PR diagnostic | **64.0%** (`+18.5pp`) | `8/17` R, `7/7` P | **68.3%** | **94.3%** | 0 | 0 |
| Combined 36-PR (`candidate-v3`) | Dual (Codex+Claude) + Codex Chall + CG ON | 32 showcase + 4 diag | **81.2%** (`+8.0pp`) | `39/56` R, `35/36` P | **74.6%** | **91.7%** | 0 | 0 |
| *(Lock on the second machine)* | Single (Codex) + Codex Chall + CG ON | 32-PR showcase | *Run `main` / `aida-baseline-ffb8613897e` first* | — | — | — | 0 | 0 |

---

## 7. Quick Checklist & Troubleshooting

- **Before accepting any regression score:** Verify `len(hashes) == 1` (single binary across all cases), `len(modes) == 1` (never mix `single` and `dual` runs), `unchallenged == 0`, `traps == 0`, and `codegraph_db_sha256` present on every case (when `--codegraph on`).
- **GitLab upload returns 401/403:** Refresh your personal access token (`api` scope) with `glab auth login --hostname gitlab.joemooney.com` and export `GITLAB_TOKEN`.
- **Rate limits / quota mid-suite:** Stop cleanly (Ctrl-C) and resume later or on another machine — already-scored `case-NN/score.json` directories are preserved and skipped automatically.

---

## 8. Second-Machine Blind Oracle Protocol (Out-of-Sample A/B Verification)

`ReviewBench/corpus/manifest.json` contains **219 PRs** total. After excluding the 32 public showcase PRs, the 4 diagnostic PRs, and the 7 sealed `baseline-14` holdout PRs, **~176 completely unseen PRs** remain. Running a fixed, pinned **10–15 PR blind panel** on a second machine provides true out-of-sample A/B validation with zero overfitting risk and zero token spend on the reference machine.

### Strict Blindness Rules (Give Directly to the Agent on the Second Machine)
- **Keep the blind panel roster strictly private on the second machine** (`$HOME/aida-bench/blind-panel/roster.json`; never commit it or paste it into reference-machine conversations).
- **Never report back** any repo names, PR numbers, commit SHAs, file paths, diff snippets, or bug-specific details from the blind panel.
- **Report back ONLY** the aggregate scoreboard (baseline vs. candidate) plus optional **coarse, anonymized failure-category counts** (e.g., *"3 missed cross-file contract mismatches, 2 missed dependency/lockfile mismatches, 1 Challenger refutation of a real High"*).

### Step 8a — Build Both Paired Binaries on the Second Machine

```bash
cd /path/to/aida
mkdir -p "$HOME/aida-bench/bin"

# 1. Baseline (current main — or exact pre-candidate base commit 9704a6bc857)
git fetch --all
git checkout main && git pull
cargo build --release -p aida-cli
cp target/release/aida "$HOME/aida-bench/bin/aida-baseline"

# 2. Candidate-v3 (pushed to both gitlab and origin as bench/candidate-v3 at 6e5b068deb4)
git checkout bench/candidate-v3
cargo build --release -p aida-cli
cp target/release/aida "$HOME/aida-bench/bin/aida-candidate-v3"

sha256sum "$HOME/aida-bench/bin/aida-baseline" "$HOME/aida-bench/bin/aida-candidate-v3"
```

### Step 8b — Enable CodeGraph ON

Install `codegraph` (`v1.6.0` or current release) on the second machine and verify `codegraph --version`. Run `codegraph init -y` in each PR checkout before `aida review prepare`, and confirm `.codegraph/codegraph.db` exists and `codegraph_context.total_touched_symbols` is populated in `review.json`. (Never omit `--codegraph` in one arm and enable it in the other.)

### Step 8c — Complete Blind Exclusion Fingerprints (All 46 Previously Used PRs, Zero Identities Disclosed)

To guarantee **strict zero overlap** with all 32 showcase PRs, all 4 `blind-four` diagnostic PRs, all 14 `baseline-14` PRs (7 sealed holdout + 7 diagnostic), and 3 earlier historical PRs (**46 unique PRs total**, leaving **173 completely unseen PRs** in `corpus/manifest.json`) without disclosing any sealed identity, exclude any `corpus/manifest.json` entry whose SHA-256 fingerprint matches the 46-entry list below:

- **Canonical fingerprint formula:** `hashlib.sha256(f"{entry['nwo'].strip().lower()}#{int(entry['pr_number'])}".encode()).hexdigest()`
- **Verification check:** On `ReviewBench/corpus/manifest.json` (`86b8fd6`, 219 entries), exactly **46** entries match and **173** remain eligible.

```json
[
  "037fc61c0f373446f5c529fd1243246f1ce81af82deefb7795b60ebb98baf362",
  "03e5758567163a6dc49939905a39a08ea795e82bb91dea890c4e2876a3e50b99",
  "03efab2958667246461921db55c2b02132a30c651b4094376310bc3365c15c87",
  "107e8d0edce03f8e6df2d7e67c7f9e411926f0bf9714442226a3dfafab5bcc31",
  "14febb04477b29f8b684bf3674b5aa9552de09e66436649d2fabecbfad30c824",
  "1631853e1f9bb977965b22f03422c514e73ed680c47edec51b2d4d4f0c969a7b",
  "1845818f6cd501103f2372fe8487c2b6ea729573fca0c6f6761da20ed173e031",
  "18fbb8ddcacfc8464129fe8671de89c691555deca068453b6c938127d6aa4d09",
  "216bb655cf6a8a06363afa45a1c8c27a7b236b9fca84a65a0a00461a09bbf94e",
  "2204197777f1455b9dba3c6ae99a4deda10b61036b25a780b7bdbb7b3ea5ceed",
  "2aa5fbc942c370b8bac41777cb3abc67ee3874ec1e2a3b7a66b61af206b8acf3",
  "31ff14086c944032b711e2c2175013c37e45e2f8d9fbcca495ab5fad61ba0124",
  "47596df76b89c20ce8f24da0f47b900b3a06b754b502e03ceb4b78cc35c6b6f5",
  "4d9a95758737e0d717785f17b12069b40b234b338dd28400c94edd1ca2d729fb",
  "55b7aac6beb12b7c4a2a767081dded73b0ed070052f163fbaa2c00b992e2625c",
  "589f01539b09cafa55240990dcdf56c84c607efeaaf3e46ffdddfaa99fab537b",
  "5c33afe3bb8ce7de0d97d55b76744fe419fe70709ef12b35800e505c04a9e249",
  "5d0ed62dee5e68829b7b64389882203f2e52185d608cfffd95aeec2867ee2e26",
  "6a26ca8f5e476b9d12a77a2f398f9b2289b725ca694be42ce4c53ca2697cb4c1",
  "757404966526b58df30b5d51eb9447ce7ff2fc3b511e27fc762e43014e4ff7b9",
  "7c6d885af217252af90ab54c7028af55727ced51587cbc37351c9f0e58589131",
  "7d85f80fca35f928a01ce3e920954f310bbdc11d60418fc16f6744fb9125a058",
  "8afff95dd283020be5c3e795012a4382fb484ac102db9820baca7ba36d0eacf1",
  "8bf8391f8ed87edc14a7acf91c1cc27c09b72dc0bbbe7d970efb5b8f9659eddf",
  "8e4878b21131b6fc0d137fad4c99c3241374853076b8ae99bad5935c10feb586",
  "9358f19028a81d2b5f6fc625a4215f6fbf5c858d6ec787b96884e063da2513dd",
  "9eccc54115323859e5c39b3bbd169ddaf8a0182c1243cffc90e151888378f360",
  "a0e109a75e76ae406035054651d8bc852207af2350d5ba47b416b0f92b0ed9b8",
  "a0e303234fb4f120fae4d83d29ef256a5e8019888d11e3823d445814bab29d2a",
  "a1938a08eb1ccc79854b0bd0e74aecc864b56a1e0f8ff0a0be4842dfc1b4f3fd",
  "a7ce7b929692049ea374b5b9d7e30b3cf8d76959546b671bb28748f020e2e38e",
  "ae0835727b2f7743932fbdaf33fb8fe1b3deba561822354dbd53c06a831c2129",
  "bcb219d9759078629c5d56d459a65f11b52a74312fc4c5e4d0640b12f7195b21",
  "c4e152eb56fabe4e61d28a2abadd9aa7e147e7320b547189e3faa4cc8bdbbd3c",
  "c55d57641ad18332d2cb7a3208fd1fabdca67bde5b44121799d7c9e83487086e",
  "c6736537eb510b00ce9459ee7a9241831006965011d2178bda792910b9b0170c",
  "ca50deaec33dbe8d0307af651f486a6c1fc986f4ad9dd28ec80bab9824ed582e",
  "d16bf1bddedd2d91c77f570d3890035bd4e9083343d1ad98b37518264bc725c4",
  "d19868886f7d7a531b602df30010fd502d3ea910e21d9d7a22b08afc6dcc2b17",
  "dc5bd4653158a34781bbf63fe7f71a3c424cbbf1808ba798f9f0cf7275c015bf",
  "dffbd5e6e6e5381f670753652eb5ef5f2571376b013ee53ed7e7a5c120448ec9",
  "e56939396bcde634bab7f0b39b81e4b20fc7733e90b808b14bbfbbd1f1bcf88a",
  "e782823ca8a7f6ff42406570be626158d59e21d467691fb3d5a9e1566a85c799",
  "ea35e9b42f89e4a0842f12124b1c5c8b8559b54f984c3cbb74b6e114254bb284",
  "fda094b81ad98dcad5a10d63f32578ac3010190b719c970929a94c3251a3170e",
  "fe2700bb2aa0142a3802ed9faf739140ddfe2b43f32d8ed8767f781626d16c29"
]
```

### Step 8d — Paired A/B Flags & Blind Report Template

Run **both** `aida-baseline` and `aida-candidate-v3` on the exact same blind panel with identical flags (`--agent codex --effort high --adversarial --challenger-agent codex --challenger-effort high --follow-up --no-save-sarif --json`), CodeGraph ON, and the exact same judge model (e.g., `gpt-6.1-terra-aws`).

Return **only** this blind report format back to the reference-machine development session:

```markdown
### Second-Machine Blind Panel A/B Report (N PRs, Identities Sealed)
- **Panel:** N unseen ReviewBench PRs (fixed local roster; 0 overlap with 32 showcase PRs)
- **Config:** Codex-only (`--agent codex --effort high --adversarial --challenger-agent codex --challenger-effort high --follow-up`), CodeGraph ON (`codegraph <ver>`), Judge `<provider>/<model>`
- **Baseline:** `main` (`<short-sha>`) | **Candidate:** `bench/candidate-v3` (`6e5b068deb4`)

| Metric | Baseline | Candidate | Delta |
|---|---:|---:|---:|
| High Grounded F1 | X.X% (R a/b, P c/d) | X.X% (R a/b, P c/d) | +/-X.Xpp |
| High Augmented Precision | X.X% | X.X% | +/-X.Xpp |
| H+M Grounded F1 | X.X% (R a/b, P c/d) | X.X% (R a/b, P c/d) | +/-X.Xpp |
| Overall Augmented Precision | X.X% | X.X% | +/-X.Xpp |
| Traps / Unchallenged | 0 / 0 | 0 / 0 | 0 / 0 |
| Per-PR High Wins / Losses / Ties | — | +W / -L / T | — |

**Coarse anonymized miss categories (optional, zero PR/file/bug details):**
- Cross-file contract / schema mismatch: <count>
- Dependency / lockfile / config mismatch: <count>
- Logic / type / boundary error: <count>
- Challenger over-refutation of real High: <count>
- Runner / JSON / timeout issue: <count>
```
