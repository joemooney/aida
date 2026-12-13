"""Ratchet store, launch and vendor paths in the review modules."""
# trace:TASK-HOME-2190.AC1 | ai:codex
import importlib.util
import json
from pathlib import Path

BASELINE = Path("scripts/review-imports-baseline.json")
MODULES = ("aida-core/src/review_engine", "aida-cli-lib/src/review_prepare")
RESTRICTED = {
    ("crate", "store"), ("aida_core", "store"), ("crate", "launch"),
    ("crate", "vendors"), ("aida_core", "vendors"),
}
spec = importlib.util.spec_from_file_location(
    "exec_lexer", Path(__file__).with_name("check-exec-context.py"),
)
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


def restricted_paths(source):
    """Expand use trees and retain fully qualified paths in code."""
    tokens = lexer.tokens(source)
    index = 0
    while index < len(tokens):
        token = tokens[index]
        index += 1
        following = tokens[index] if index < len(tokens) else ""
        # A use tree starts with a path, group, or glob, unlike use<'a>.
        if token == "use" and (lexer.IDENT.fullmatch(following) or following in {"::", "{", "*"}):
            end = tokens.index(";", index)
            for _, path in lexer.use_paths(tokens[index:end]):
                if path and (path[:2] in RESTRICTED or path[-1] == "Store"):
                    yield "::".join(path)
            index = end + 1
        elif lexer.IDENT.fullmatch(token) and (
            token not in lexer.RUST_KEYWORDS or token in {"crate", "self", "super", "Self"}
        ):
            path = [token]
            while (index + 1 < len(tokens) and tokens[index] == "::"
                   and lexer.IDENT.fullmatch(tokens[index + 1])):
                path.append(tokens[index + 1])
                index += 2
            if tuple(path[:2]) in RESTRICTED:
                yield "::".join(path)


def scan():
    for module in MODULES:
        paths = list(Path(module).rglob("*.rs"))
        source = Path(module + ".rs")
        if source.is_file():
            paths.append(source)
        for path in paths:
            for reference in restricted_paths(path.read_text(encoding="utf-8")):
                yield path.as_posix(), reference


def main():
    entries = json.loads(BASELINE.read_text(encoding="utf-8"))
    baseline = {(file, path) for file, paths in entries.items() for path in paths}
    current = set(scan())
    added = current - baseline
    for file, path in sorted(added):
        print(f"{file}: new restricted import or path {path}")
    for file, path in sorted(baseline - current):
        print(f"{file}: {path} disappeared; shrink {BASELINE}")
    return int(bool(added))


if __name__ == "__main__":
    raise SystemExit(main())
