"""Ratchet hard-coded default-branch references in aida-cli-lib."""
# trace:TASK-HOME-2181 | ai:codex
import json
from pathlib import Path
import re

SOURCE = Path("aida-cli-lib/src")
BASELINE = Path("scripts/origin-main-baseline.json")
LITERAL = "origin/main"
TOKEN = re.compile(
    r'//[^\n]*|/\*|(?<!\w)(?:b|c)?r(?P<hashes>\#*)".*?"(?P=hashes)'
    r'|"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\\n])\'',
    re.DOTALL,
)
BLOCK = re.compile(r"/\*|\*/")


def count_code(source):
    count, pos = 0, 0
    while match := TOKEN.search(source, pos):
        count += source.count(LITERAL, pos, match.start())
        pos = match.end()
        if match[0] == "/*":
            depth = 1
            while depth and (marker := BLOCK.search(source, pos)):
                depth += 1 if marker[0] == "/*" else -1
                pos = marker.end()
            if depth:
                raise ValueError("unterminated Rust block comment")
        elif not match[0].startswith("//"):
            count += match[0].count(LITERAL)
    return count + source.count(LITERAL, pos)


def counts():
    for path in SOURCE.rglob("*.rs"):
        if ({"test", "tests", "fixtures"}.intersection(path.relative_to(SOURCE).parts)
                or path.name == "tests.rs" or path.name.startswith("test_")
                or path.name.endswith("_tests.rs")):
            continue
        source = path.read_text(encoding="utf-8")
        if LITERAL in source and (count := count_code(source)):
            yield path.as_posix(), count


if __name__ == "__main__":
    baseline = json.loads(BASELINE.read_text(encoding="utf-8"))
    current, failed = dict(counts()), False
    for path in sorted(baseline.keys() | current.keys()):
        before, after = baseline.get(path, 0), current.get(path, 0)
        if after > before:
            print(f"{path}: origin/main count rose from {before} to {after}; use crate::default_branch")
            failed = True
        elif after < before:
            print(f"{path}: origin/main count fell from {before} to {after}; lower the baseline")
    raise SystemExit(int(failed))
