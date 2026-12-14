<!-- trace:DOC-211 | ai:codex -->

# How AIDA code review combines deterministic analysis with focused LLMs

`aida review prepare` builds a review bundle from Git. With `--run-review`,
AIDA sends batches from a committed comparison to a model runner and checks
the structured replies against the input. The engine can also prepare the
bundle without calling a model. [Review preparation][prepare].

## Deterministic analysis

### Trusted rules and file accounting

An automated PR review takes its project rules from the merge base of the PR
target and head. The normal run refuses changes to `.aida/review-rules.toml`
or the project files that configure the reviewer. The advisory handoff can
review a change to the rules file using the committed base version.
[Trusted review policy][trust].

AIDA classifies paths in the selected comparison before batching. It screens
credential paths and records exclusions, such as generated files, along with
their reasons. An ordinary `--run-review` requires `reviewed` coverage for
each reviewable file and every window of a split file. A `skipped` status
leaves coverage incomplete even if it includes a reason. With a separately
supplied `--verify-coverage` ledger, a `skipped` entry counts as accounted
for if its reason contains non-whitespace text. Missing or duplicate entries
for reviewable files and files that could not be included in review batches
make coverage incomplete in either mode. A model can still miss defects in a
file it marks as reviewed.
[Inventory and coverage][inventory], [batch execution][batches], and
[supplied ledger verification][verify-coverage].

### Batching and cross-file evidence

The batcher groups files with matching module stems, such as an implementation
and its companion test, when they fit together. It groups remaining files by
playbook within estimated token and file-count limits.
[Batch planner][batching].

When a trusted CodeGraph index is available, AIDA queries it read-only for
fan-in and a bounded sample of cross-file callers and callees. The prompt can
include signatures and screened source excerpts from untouched neighbors.
The evidence depends on the index and the available snippet budget. A
batch can also receive a compact list of other changed files, matching HTTP
route snippets, and bounded excerpts from selected relative imports outside
the batch.
[CodeGraph context][codegraph], [batch enrichment][enrichment], and
[cross-file imports][imports].

AIDA compares supported manifests with their committed lockfiles, including
Cargo and npm pairs. It records when a comparison could not be performed.
A separate check looks for selected repository-relative references that are
absent from the reviewed Git tree. These checks and the deterministic
evidence collection run without LLM calls.
[Manifest and lockfile checks][lockfiles] and
[repository path checks][paths].

### Runner confinement

The runner uses Bubblewrap (`bwrap`) for vendors configured with confined auth,
including Codex. It starts with an empty working directory and a temporary
home, and mounts selected system paths read-only. There is no dedicated
checkout mount. A checkout under a mounted system directory is visible
through that mount. The wrapper can share the network for model access and
make selected vendor auth files available to the runner.
[System mount list][system-mounts].

Run provenance reports a `confinement_mode` label. The built-in
`--agent claude` runner reports `bwrap-zero-tool` and launches directly with
tool-disabling flags. A custom runner supplied through `AIDA_REVIEW_RUNNER_CMD`
runs outside the Bubblewrap wrapper. Automatic PR comment posting is opt-in
and limited to eligible producers.
[Review runner][runner], [vendor settings][vendors],
[confinement metadata][run-context], and [posting eligibility][posting].

## Focused LLM passes

### Finder

Each Finder receives the batch rubric, its diff or review window, and
selected context. It returns candidate findings and per-file coverage
statuses. AIDA checks that findings stay within the batch. An optional
second Finder reviews the same batch context in parallel and contributes
additional candidates after deduplication.
[Batch execution][batches].

### Challenger

With `--adversarial`, a separate prompt asks the Challenger to reproduce or
refute each candidate against the diff and any additional host-fetched
evidence. AIDA validates the verdicts and sets refuted findings aside from
the primary results. If the Challenger cannot complete, the report retains
those candidates as unchallenged. Refuted candidates still count toward the
`--fail-on` severity threshold.
[Challenger verdicts][challenger] and [report and gate handling][gate].

### Cross-batch follow-up and consolidation

An optional sibling follow-up uses earlier findings as examples and looks
for the same defect patterns in a bounded set of modified files that share
a directory or basename. Its prompt asks for new findings, and its
candidates go through the Challenger when that pass is enabled.
[Sibling follow-up][siblings].

AIDA resolves quoted snippets to line spans using exact matches first and
whitespace-normalized matches second. The report can retain a finding as
unanchored if the snippet cannot be located. Line anchoring establishes
where the quoted code appears. In a multi-batch review, AIDA also folds
likely duplicates using shared identifiers and, for code-to-code matches,
the finding category.
[Snippet anchoring][anchor] and [cross-batch deduplication][dedup].

## Dynamic prompt tailoring

1. **Path playbooks.** `PlaybookRegistry` selects a checklist by file path,
   using built-in rules for languages and file types such as Rust,
   TypeScript, Python, Go, and Cargo manifests. Project rules can override
   those matches. [Playbook registry][playbooks].
2. **Content facets.** AIDA enriches each resolved playbook from the sampled
   Rust files that use it. Constructs such as `unsafe`, async code, and locks
   activate additional checklist items. [Rust content facets][facets].
3. **Repository conventions.** Alongside the custom path rules from
   `.aida/review-rules.toml`, a batch can receive relevant `AGENTS.md` and
   `CLAUDE.md` guidance from the trusted base.
   [Batch enrichment][enrichment].
4. **Linked acceptance criteria.** The prompt includes available criteria
   from linked AIDA requirements or configured external work items.
   [Work-item resolution][work-items].
5. **Evidence selected for the batch.** The host adds relevant nearby
   manifests, test-suite entrypoints, bounded target-file excerpts, and
   static check results when available. A test entrypoint is context for
   the Finder to check registration. [Batch enrichment][enrichment]
   and [static check rendering][run-context].
6. **Stage prompts.** For eligible batches the optional pre-Finder lookup
   asks a model for file paths or literal search terms. The host fetches
   bounded, screened evidence at the target revision and can add it to the
   batch context. The Finder prompt asks for defects and coverage, the
   Challenger prompt asks for verdicts, and the sibling follow-up prompt
   focuses on recurrence of earlier findings.
   [Batch execution][batches], [Challenger prompts][challenger], and
   [sibling follow-up][siblings].

## Planned

- `STORY-4198` tracks adding modified cross-batch caller and callee bodies
  and a PR-wide digest of touched symbols.

[prepare]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L566-L645
[trust]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/launch/review_tuning.rs#L330-L398
[inventory]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-core/src/review_engine.rs#L850-L1519
[verify-coverage]: https://github.com/joemooney/aida/blob/3d4e42ae69b2ef093cec38fc62c225417eccc6ab/aida-cli-lib/src/review_prepare.rs#L854-L863
[batching]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-core/src/review_engine.rs#L1268-L1385
[codegraph]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L9280-L9610
[enrichment]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L3610-L3798
[imports]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L4733-L5035
[lockfiles]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_lockfile.rs#L489-L563
[paths]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_path_check.rs#L122-L295
[system-mounts]: https://github.com/joemooney/aida/blob/3d4e42ae69b2ef093cec38fc62c225417eccc6ab/aida-cli-lib/src/launch/review_runner.rs#L95-L110
[runner]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/launch/review_runner.rs#L514-L891
[vendors]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/vendors/review_runner.rs#L366-L451
[run-context]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L974-L1027
[posting]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L3851-L3883
[batches]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L5498-L6165
[challenger]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/launch/review_challenger.rs#L18-L319
[gate]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L1455-L1497
[siblings]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L6205-L6631
[anchor]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-core/src/review_engine.rs#L1733-L1784
[dedup]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-core/src/review_engine.rs#L4202-L4328
[playbooks]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-core/src/review_engine.rs#L407-L621
[facets]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-core/src/review_engine.rs#L623-L724
[work-items]: https://github.com/joemooney/aida/blob/13a2d69b319ea8753ca3a738d11ef4f192ae1652/aida-cli-lib/src/review_prepare.rs#L7784-L7955
