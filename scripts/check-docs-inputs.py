#!/usr/bin/env python3
"""Check that documents the program or a test reads are in ci.yml's input_docs.

FAILS for: a document in the repository's root (read or not); one named by its
path from the root as one literal; an include; a path put together with `/` in
Python from Path(__file__) or with .join() in Rust from CARGO_MANIFEST_DIR,
directly or through a name. Paths built in any other way are not checked. The
notes are a help for the reader and not complete.

This is a help before the landing, not a proof. A push to main always runs the
full CI, so a document missed here is red on main at its own landing. NOT seen:
- a real read in the place of a mock one: exceptions are counted for each
  source and document;
- a shell word put together from quoted and unquoted parts;
- a file name kept in a variable, or one name used in two functions;
- in Rust env! kept in a let, raw strings in .join(), and include!;
- a document outside docs/ that is not .md.

Read are every tracked Rust file and every test: a .py or .sh file in a folder
named test or tests at any depth, or named test_*, but not below
aida-core/templates.
"""
# trace:BUG-3095 | ai:codex
import ast
import contextlib
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys

import yaml

ROOT = Path(__file__).resolve().parents[1]
adapter = runpy.run_path(ROOT / "ci/gdma/run-upstream.py")
# (source, document) -> reason for one occurrence, or (count, reason) for several.
FIXTURES = {
    ("aida-cli-lib/src/gate/tests/story_2884_unset_mode_tests.rs", "docs/cli/02-specs.md"): (3, "synthetic change paths"),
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
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/skills/aida-learn/SKILL.md"): (3, "scaffold output path"),
    ("aida-cli-lib/src/scaffold_refresh.rs", ".claude/skills/aida-req/SKILL.md"): (3, "scaffold output path"),
    ("aida-cli-lib/src/seat_clone.rs", "docs/showcase/search-data.js"): "generated artifact inventory",
    ("aida-cli-lib/src/tests/bug_046_doctor_renumber_tests.rs", "docs/plans/2026-10-19-backlog-triage.tsv"): "rewrite input label",
    ("aida-cli-lib/src/tests/dev_build_tests.rs", "docs/cli/11-dev.md"): "mock changed paths",
    ("aida-cli-lib/src/tests/doctor_cmd_story_462_doctor_tests.rs", ".claude/skills/aida-capture/SKILL.md"): "temporary project fixture",
    ("aida-cli-lib/src/tests/init_cmd_task_1503_memory_lane_manifest_tests_inline_tests.rs", ".claude/skills/aida-capture/SKILL.md"): (2, "scaffold output path"),
    ("aida-cli-lib/src/tests/init_cmd_task_1503_memory_lane_manifest_tests_inline_tests.rs", ".claude/skills/aida-learn/SKILL.md"): "scaffold output path",
    ("aida-cli-lib/src/tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs", ".claude/skills/aida-capture/SKILL.md"): (4, "scaffold output path"),
    ("aida-cli-lib/src/tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs", ".claude/skills/aida-learn/SKILL.md"): (3, "scaffold output path"),
    ("aida-cli-lib/src/tests/init_cmd_task_631_init_self_commit_tests_inline_tests.rs", "docs/extending-skills.md"): "temporary scaffold",
    ("aida-cli-lib/src/tests/statusline_tests.rs", "docs/plans/_TEMPLATE.md"): "expected extracted link",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "aida-core/README.md"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/cli/02-specs.md"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/cli/12-glossary.md"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/showcase/air-gapped.html"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/story_2220_docs_sweep_tests.rs", "docs/showcase/trust.html"): "synthetic sweep inputs",
    ("aida-cli-lib/src/tests/task_3963_train_generated_tests.rs", "docs/showcase/search-data.js"): (3, "temporary train repository"),
    ("aida-cli-lib/src/tests/task_492_brief_tests.rs", "docs/agents/codex-mcp-setup.md"): "expected link text",
    ("aida-cli/tests/task_3956_init_first_id.rs", "docs/getting-started.md"): "expected diagnostic",
    ("aida-core/build.rs", "docs/extending-skills.md"): "template key relative to templates",
    ("aida-core/src/db/redo/tests.rs", "docs/advanced/store-redo-recovery.md"): "expected recovery link",
    ("aida-core/src/git_ops.rs", ".claude/skills/aida-commit/SKILL.md"): (2, "temporary project fixture"),
    ("aida-core/src/scaffolding/codex_md.rs", "docs/agents/codex-mcp-setup.md"): "expected link text",
    ("aida-core/src/scaffolding/mod.rs", ".claude/commands/aida-commit.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/commands/aida-req.md"): (2, "scaffold output path"),
    ("aida-core/src/scaffolding/mod.rs", ".claude/commands/aida-techdebt.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-digest/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-orchestrate/SKILL.md"): (2, "scaffold output path"),
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-plan/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-req/SKILL.md"): (4, "scaffold output path"),
    ("aida-core/src/scaffolding/mod.rs", ".claude/skills/aida-techdebt/SKILL.md"): "scaffold output path",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/aida-mcp-install-matrix.md"): (2, "scaffold destinations and template keys"),
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/antigravity-brief-pickup.md"): (2, "scaffold destinations and template keys"),
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/antigravity-mcp-setup.md"): "scaffold destinations and template keys",
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/codex-brief-pickup.md"): (2, "scaffold destinations and template keys"),
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/codex-mcp-setup.md"): (2, "scaffold destinations and template keys"),
    ("aida-core/src/scaffolding/mod.rs", "docs/agents/per-agent-config.md"): (2, "scaffold destinations and template keys"),
    ("aida-core/src/scaffolding/mod.rs", "docs/extending-skills.md"): (4, "scaffold destinations and template keys"),
    ("tests/test_analyze_code_growth.py", "aida-cli/README.md"): "synthetic history",
    ("tests/test_analyze_code_growth.py", "docs/internal/analytics/code-growth/README.md"): "synthetic history",
    ("tests/test_analyze_code_growth.py", "docs/internal/analytics/code-growth/code-growth.csv"): "synthetic history",
    ("tests/test_bug_2782_ccf_no_build.py", "docs/cli/verify-manual.py"): "expected command argument",
    ("tests/test_doc_audiences.py", "docs/advanced/mailbox.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/advanced/session-communication.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/agents/antigravity-brief-pickup.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/agents/codex-brief-pickup.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/getting-started.md"): (6, "audience classifier examples"),
    ("tests/test_doc_audiences.py", "docs/internal/monitor-contract.md"): "audience classifier examples",
    ("tests/test_doc_audiences.py", "docs/spikes/2026-11-10-command-inventory.md"): "audience classifier examples",
    ("tests/test_external_prose_classifiers.py", "docs/internal/architecture/external-tool-output-classifiers.md"): (2, "temporary inventory"),
    ("tests/test_generate_glossary_check.sh", "docs/advanced/air-gapped-development.md"): "link in a sample page",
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
    steps = yaml.safe_load(workflow)["jobs"]["build"]["steps"]
    step, = (step for step in steps if step.get("id") == "paths")
    filters = yaml.safe_load(step["with"]["filters"])
    docs = filters.get("input_docs")
    if not docs or not isinstance(docs, list):
        sys.exit("ci.yml: missing input_docs list")
    return set(docs), adapter["excludes"](filters)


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
# A word in a shell test, quoted or not: a path, with ./ or behind $ROOT/ or ${ROOT}/.
SHELL = re.compile(r'(?<![\w./$}-])(?:\$(?:\w+|\{\w+\})/)?(?:\.\.?/)*([\w./-]+)')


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


def python_reads(source, text, bare):
    names = {}

    def resolve(node):
        if isinstance(node, ast.Name):
            return names.get(node.id)
        if isinstance(node, ast.Call) and ast.unparse(node) in ("Path(__file__)", "pathlib.Path(__file__)"):
            return source
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "resolve":
            return resolve(node.func.value)
        if isinstance(node, ast.Attribute) and node.attr == "parent":
            return resolve(node.value).parent
        if isinstance(node, ast.Subscript) and isinstance(node.value, ast.Attribute) and node.value.attr == "parents":
            return resolve(node.value.value).parents[node.slice.value]
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div) and isinstance(node.right, ast.Constant):
            return resolve(node.left) / node.right.value

    consumed = set()
    for node in sorted(ast.walk(ast.parse(text)), key=lambda n: getattr(n, "lineno", 0)):
        if node in consumed:
            continue
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            if (node.value.startswith(("docs/", "../docs/", "./docs/")) or node.value in bare or
                    "/" in node.value and node.value.endswith(".md")):
                yield node.lineno, node.value
        elif isinstance(node, (ast.Assign, ast.BinOp)) or isinstance(node, ast.AnnAssign) and node.value:
            try:
                path = resolve(node if isinstance(node, ast.BinOp) else node.value)
            except (AttributeError, IndexError, TypeError):
                path = None
            target = node.targets[0] if isinstance(node, ast.Assign) else getattr(node, "target", None)
            if isinstance(target, ast.Name):
                names[target.id] = path
            elif isinstance(node, ast.BinOp) and path:
                consumed.update(ast.walk(node))
                yield node.lineno, str(path)
            elif isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
                with contextlib.suppress(AttributeError, IndexError, TypeError):
                    if resolve(node.left):
                        yield node.lineno, ast.unparse(node)


TEST = re.compile(r"(?:(?:.*/)?tests?/.*|(?:.*/)?test_[^/]*)\.(?:py|sh)")
CHAIN = re.compile(
    r'(?:let (?:mut )?(\w+)(?:\s*:[^=;]+)?\s*=\s*)?(?:[\w:]+\(\s*env!\("CARGO_MANIFEST_DIR"\)\s*\)|(\w+)(?=\s*\.))'
    r'((?:\s*\.(?:join\(\s*"[^"]+"\s*\)|parent\(\)|unwrap\(\)))*)'
)


def rust_reads(source, text, files, arguments):
    crate = next((p for p in source.parents if str(p / "Cargo.toml") in files), None)
    names = {}
    for match in CHAIN.finditer(text):
        alias, base, chain = match.groups()
        path = names.get(base) if base else crate
        if path:
            for part in re.findall(r'join\(\s*"([^"]+)"\s*\)|(parent)\(\)', chain):
                path = path / part[0] if part[0] else path.parent
            if ".join(" in chain:
                arguments.update(m.start() for m in LITERAL.finditer(text, match.start(), match.end()))
                yield text.count("\n", 0, match.start()) + 1, os.path.normpath(path)
        if alias:
            names[alias] = path


def check(root, fixtures):
    files = set(subprocess.check_output(["git", "ls-files", "-z"], cwd=root).decode().split("\0"))
    files.discard("")
    rules, skipped = patterns((root / ".github/workflows/ci.yml").read_text())
    places = {key: [] for key in fixtures}
    errors = []
    notes = []

    def require(path, location):
        if not adapter["matches"](path, skipped) or adapter["matches"](path, rules):
            return
        errors.append(f"{location}: uncovered {path}, add to input_docs: - '{path}'")

    # Every document in the root counts, whether somebody reads it or not.
    for path in sorted(p for p in files if "/" not in p):
        require(path, "repository root")
    bare = {os.path.basename(p) for p in files if "/" in p and p.endswith(".md")} - files

    for name in sorted(files):
        rust = name.endswith(".rs")
        if not rust and (name.startswith("aida-core/templates/") or not TEST.fullmatch(name)):
            continue
        source = Path(name)
        text = (root / source).read_text()
        if name.endswith(".sh"):
            text = re.sub(r"(?m)^[ \t]*#.*", "", text)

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

        reads = list(rust_reads(source, text, files, arguments)) if rust and "CARGO_MANIFEST_DIR" in text else []
        for match in LITERAL.finditer(text) if not name.endswith(".py") else ():
            value = match[2]
            start = match.start()
            shell = SHELL.fullmatch(value) if name.endswith(".sh") else None
            if start in arguments or shell and shell[1] in files | bare:
                continue
            if "/" in value or value in bare:
                reads.append((text.count(chr(10), 0, start) + 1, value))
        if name.endswith(".py"):
            reads = python_reads(source, text, bare)
        elif name.endswith(".sh"):
            reads += [(text.count("\n", 0, m.start()) + 1, m[1]) for m in SHELL.finditer(text) if m[1] in files | bare]
        for line, value in reads:
            path = re.sub(r"^(?:\.\.?/)+", "", os.path.normpath(value))
            if value.startswith("../"):
                relative = os.path.normpath(source.parent / value)
                if relative in files:
                    path = relative
            location = f"{name}:{line}"
            if path not in files:
                notes.append(f"{location}: unresolved read {value!r}")
            elif (name, path) in fixtures:
                places[name, path].append(line)
            else:
                require(path, location)

    for entry, lines in places.items():
        expected, reason = fixtures[entry] if isinstance(fixtures[entry], tuple) else (1, fixtures[entry])
        if len(lines) != expected:
            errors.append(f"{entry[0]}: {entry[1]} lines {lines}, found {len(lines)}, expected {expected} ({reason})")
    for note in notes:
        print("note:", note)
    print(f"check-docs-inputs: {len(notes)} unresolved reads, {len(errors)} errors")
    for error in errors:
        print(error, file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(check(ROOT, FIXTURES))
