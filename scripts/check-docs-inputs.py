#!/usr/bin/env python3
"""Check literal repository inputs against the docs-only exception list."""
# trace:BUG-3095 | ai:codex
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
# Exact (source, document) exceptions for path examples that aren't file reads.
FIXTURES = {
    ("aida-cli-lib/src/gate/tests/story_2884_unset_mode_tests.rs", "docs/cli/02-specs.md"): "synthetic change paths",
    ("aida-cli-lib/src/gate/train_generated.rs", "docs/showcase/search-data.js"): "generated output name",
    ("aida-cli-lib/src/init_cmd.rs", ".claude/skills/aida-capture/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/init_cmd.rs", ".claude/skills/aida-learn/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/init_cmd.rs", "docs/extending-skills.md"): "generated scaffold destination",
    ("aida-cli-lib/src/pr_train_check.rs", "docs/showcase/search-data.js"): "synthetic train output",
    ("aida-cli-lib/src/review_blocking.rs", "docs/getting-started.md"): "mock review paths",
    ("aida-cli-lib/src/review_blocking.rs", "docs/internal/testing/gate-dependency-ratchet.md"): "mock review paths",
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/commands/aida-status.md"): "scaffold output path",
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/skills/aida-capture/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/skills/aida-commit/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/skills/aida-learn/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/skills/aida-req/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/seat_clone.rs", "docs/showcase/search-data.js"): "generated artifact inventory",
    ("aida-cli-lib/src/tests/bug_046_doctor_renumber_tests.rs", "docs/plans/2026-10-19-backlog-triage.tsv"): "rewrite input label",
    ("aida-cli-lib/src/tests/dev_build_tests.rs", "docs/cli/11-dev.md"): "mock changed paths",
    ("aida-cli-lib/src/tests/doctor_cmd_story_462_doctor_tests.rs", ".claude/skills/aida-capture/SKILL.md"): "temporary project fixture",
    ("aida-cli-lib/src/tests/init_cmd_task_1503_memory_lane_manifest_tests_inline_tests.rs", ".claude/skills/aida-capture/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/tests/init_cmd_task_1503_memory_lane_manifest_tests_inline_tests.rs", ".claude/skills/aida-learn/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs", ".claude/skills/aida-capture/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs", ".claude/skills/aida-learn/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs", "docs/extending-skills.md"): "temporary scaffold",
    ("aida-cli-lib/src/tests/statusline_tests.rs", "docs/plans/_TEMPLATE.md"): "expected extracted link",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "aida-core/README.md"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/cli/02-specs.md"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/cli/12-glossary.md"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/showcase/air-gapped.html"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/showcase/trust.html"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/task_3963_train_generated_tests.rs", "docs/showcase/search-data.js"): "temporary train repository",
    ("aida-cli-lib/src/tests/task_492_brief_tests.rs", "docs/agents/codex-mcp-setup.md"): "expected link text",
    ("aida-cli/tests/task_3956_init_first_id.rs", "docs/getting-started.md"): "expected diagnostic",
    ("aida-core/build.rs", "docs/extending-skills.md"): "template key relative to templates",
    ("aida-core/src/db/redo/tests.rs", "docs/advanced/store-redo-recovery.md"): "expected recovery link",
    ("aida-core/src/git_ops.rs", ".claude/skills/aida-commit/SKILL.md"): "temporary project fixture",
    ("aida-core/src/scaffolding/codex_md.rs", "docs/agents/codex-mcp-setup.md"): "expected link text",
    ("aida-core/src/scaffolding/mod.rs", ".claude/commands/aida-commit.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/commands/aida-req.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/commands/aida-techdebt.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-digest/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-orchestrate/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-plan/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-req/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-techdebt/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/aida-mcp-install-matrix.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/antigravity-brief-pickup.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/antigravity-mcp-setup.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/codex-brief-pickup.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/codex-mcp-setup.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/per-agent-config.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/extending-skills.md"): "scaffold destinations and template keys",
    ("tests/test_analyze_code_growth.py", "aida-cli/README.md"): "synthetic history",
    ("tests/test_analyze_code_growth.py", "docs/internal/analytics/code-growth/README.md"): "synthetic history",
    ("tests/test_analyze_code_growth.py", "docs/internal/analytics/code-growth/code-growth.csv"): "synthetic history",
    ("tests/test_bug_2782_ccf_no_build.py", "docs/cli/verify-manual.py"): "expected command argument",
    ("tests/test_doc_audiences.py", "docs/advanced/mailbox.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/advanced/session-communication.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/agents/antigravity-brief-pickup.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/agents/codex-brief-pickup.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/getting-started.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/internal/monitor-contract.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/spikes/2026-11-10-command-inventory.md"): "audience classifier examples",
    ("tests/test_external_prose_classifiers.py", "docs/internal/architecture/external-tool-output-classifiers.md"): "temporary inventory",
    ("tests/test_repair_generated.py", ".claude/skills/aida-test/SKILL.md"): "temporary project fixture",
    ("tests/test_repair_generated.py", "docs/showcase/search-data.js"): "temporary repair tree",
    ("tests/test_showcase_publish.py", "docs/showcase/getting-started.html"): "mock site contents",
    ("tests/test_showcase_publish.py", "docs/showcase/index.html"): "mock site contents",
    ("tests/test_showcase_publish.py", "docs/showcase/page-template.html"): "mock site contents",
    ("tests/test_showcase_publish.py", "docs/showcase/publication.json"): "mock site contents",
    ("tests/test_showcase_publish.py", "docs/showcase/styles.css"): "mock site contents",
    ("tests/test_showcase_publish.py", "docs/what-is-aida.html"): "mock site contents",
}


def patterns(workflow):
    """Read the literal list in paths-filter's embedded YAML block."""
    step = workflow.split("- name: Detect full-CI changes", 1)[-1].split("\n      - name:", 1)[0]
    blocks = re.findall(r"(?m)^ *input_docs: *(?:#.*)?\n((?: +-[ ]+.*(?:\n|$))+)", step)
    if len(blocks) != 1:
        sys.exit("ci.yml: missing input_docs list or duplicate key")
    result = set()
    for line in blocks[0].splitlines():
        item = re.fullmatch(r""" +-[ ]+(['"]?)([\w./-]+(?:/\*\*)?)\1 *(?:#.*)?""", line)
        if not item:
            sys.exit(f"ci.yml: unsupported input_docs entry {line}")
        result.add(item[2])
    return result


MACRO = re.compile(r'\binclude_(?P<kind>str|bytes|dir)\s*!\s*[(\[{]')
RUST = re.compile(r"""'"'|""" + r'//[^\n]*|/\*.*?\*/|r(?P<hash>#+)".*?"(?P=hash)|"(?:[^"\\]|\\.)*"|'
                  + MACRO.pattern, re.S)
STRING = r'(?:r#*)?"([^"\\]*)"#*'
DIRECT = re.compile(r'\s*' + STRING + r'\s*,?\s*[]})]')
CONCAT = re.compile(
    r'\s*concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)'
    r'((?:\s*,\s*' + STRING + r')+)\s*,?\s*\)\s*,?\s*[]})]'
)
LITERAL = re.compile(
    r"""(["'])((?:\.\.?/)*docs/[^"'\n]+|[^"'\n]+\.md)\1"""
)
ROOT_HINT = re.compile(r'CARGO_MANIFEST_DIR|\b(?:repo|workspace)_root\b|Path\(\s*__file__\s*\)')


def include_path(source, text, start, files):
    match = DIRECT.match(text, start)
    if match:
        if not match[1].startswith("$CARGO_MANIFEST_DIR/"):
            return os.path.normpath(source.parent / match[1])
        suffix = match[1].removeprefix("$CARGO_MANIFEST_DIR")
    elif match := CONCAT.match(text, start):
        suffix = "".join(re.findall(STRING, match[1]))
    else:
        return None
    crate = next((p for p in source.parents if str(p / "Cargo.toml") in files), None)
    if crate and suffix.startswith("/"):
        return os.path.normpath(crate / suffix[1:])


def check(root, fixtures):
    files = set(subprocess.check_output(["git", "ls-files", "-z"], cwd=root).decode().split("\0"))
    files.discard("")
    rules = patterns((root / ".github/workflows/ci.yml").read_text())
    unused = set(fixtures)
    errors = []
    notes = []

    def require(path, location):
        if not (path.endswith(".md") or path.startswith("docs/")):
            return
        if path in rules or any(r.endswith("/**") and path.startswith(r[:-2]) for r in rules):
            return
        errors.append(f"{location}: uncovered {path}, add to input_docs: - '{path}'")

    for name in sorted(files):
        rust = name.endswith(".rs")
        if not rust and not re.fullmatch(r"tests/[^/]+\.(py|sh)", name):
            continue
        source = Path(name)
        text = (root / source).read_text()

        # Skip macro examples in Rust comments and generated source strings.
        arguments = set()
        tokens = RUST.finditer(text) if rust and MACRO.search(text) else ()
        for macro in tokens:
            if not macro["kind"]:
                continue
            location = f"{name}:{text.count(chr(10), 0, macro.start()) + 1}"
            path = include_path(source, text, macro.end(), files)
            argument = DIRECT.match(text, macro.end()) or CONCAT.match(text, macro.end())
            if argument:
                arguments.update(m.start() for m in LITERAL.finditer(text, macro.end(), argument.end()))
            if path and macro["kind"] == "dir":
                targets = [p for p in files if p.startswith(path + "/")]
            else:
                targets = [path] if path in files else []
            if not targets:
                errors.append(f"{location}: unresolved include: {text[macro.start():].splitlines()[0]}")
            for target in targets:
                require(target, location)

        for match in LITERAL.finditer(text):
            value = match[2]
            start = match.start()
            if start in arguments:
                continue
            if "/" not in value:
                boundary = text.rfind(";", 0, start)
                if not rust:
                    line = text.rfind("\n", 0, start)
                    while line > boundary and text[line + 1:start].lstrip().startswith(("/", ".")):
                        line = text.rfind("\n", 0, line)
                    boundary = max(boundary, line)
                if not ROOT_HINT.search(text, boundary + 1, start):
                    continue
            path = re.sub(r"^(?:\.\.?/)+", "", os.path.normpath(value))
            if value.startswith("../"):
                relative = os.path.normpath(source.parent / value)
                if relative in files:
                    path = relative
            location = f"{name}:{text.count(chr(10), 0, start) + 1}"
            if path not in files:
                notes.append(f"{location}: unresolved read {value!r}")
            elif (name, path) in fixtures and path not in rules:
                unused.discard((name, path))
            else:
                require(path, location)

    for entry in sorted(unused):
        errors.append(f"unused fixture exception: {entry}")
    for note in notes:
        print("note:", note)
    print(f"check-docs-inputs: {len(notes)} unresolved reads, {len(errors)} errors")
    for error in errors:
        print(error, file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(check(ROOT, FIXTURES))
