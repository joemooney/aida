"""Ratchet store, launch and vendor paths in the review modules."""
# trace:TASK-HOME-2190.AC1 | ai:codex
import importlib.util
import json
from pathlib import Path
import re
import sys

BASELINE = Path("scripts/review-imports-baseline.json")
MODULES = (Path("aida-core/src/review_engine"), Path("aida-cli-lib/src/review_prepare"))
# trace:TASK-4400 | ai:codex
RESTRICTED = {
    ("crate", "store"), ("aida_core", "store"), ("crate", "launch"),
    ("crate", "vendors"), ("aida_core", "vendors"), ("crate", "storage"),
    ("aida_core", "storage"), ("crate", "Storage"), ("aida_core", "Storage"),
}
DELIMITERS = {"(": ")", "[": "]", "{": "}"}
spec = importlib.util.spec_from_file_location(
    "exec_lexer", Path(__file__).with_name("check-exec-context.py"),
)
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


# trace:TASK-4400 | ai:codex
def resolve_path(path, module):
    if path[0] == "self":
        return module + path[1:]
    if path[0] == "super":
        parents = 0
        while parents < len(path) and path[parents] == "super":
            parents += 1
        if parents < len(module):
            return module[:-parents] + path[parents:]
    return path


def import_site(binding, path, resolved):
    site = "::".join(resolved)
    if path != resolved:
        site += " (via " + "::".join(path) + ")"
    if binding != path[-1]:
        site += " as " + binding
    return site


# trace:TASK-4400 | ai:codex
def delimiter_ends(tokens, error_at):
    stack = []
    ends = {}
    for index, token in enumerate(tokens):
        if token in DELIMITERS:
            stack.append((index, DELIMITERS[token]))
        elif token in DELIMITERS.values():
            if not stack:
                raise error_at(index, f"unexpected delimiter {token}")
            start, expected = stack.pop()
            if token != expected:
                raise error_at(index, f"expected {expected}, got {token}")
            ends[start] = index
    if stack:
        raise error_at(stack[-1][0], "unclosed delimiter")
    return ends


def module_path(literal):
    if match := lexer.RAW.fullmatch(literal[:literal.index('"') + 1]):
        return literal[match.end():-len(match[1]) - 1]

    def unescape(match):
        escape = match[0][1:]
        if escape.startswith("x"):
            return chr(int(escape[1:], 16))
        if escape.startswith("u{"):
            return chr(int(escape[2:-1].replace("_", ""), 16))
        if escape.startswith("\n"):
            return ""
        return {"n": "\n", "r": "\r", "t": "\t", "0": "\0"}.get(escape, escape)

    return re.sub(r'\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|\n\s*|.)',
                  unescape, literal[1:-1])


# trace:TASK-4400 | ai:codex
def scan():
    root = Path.cwd()
    visited = set()
    discovered = set()
    active = set()

    def relative_source(file):
        try:
            return file.resolve().relative_to(root)
        except Exception as error:
            raise ScanError(f"{file}:1: scanner error: {error}") from error

    def visit(file, module, directory):
        file = relative_source(file)
        if file in active:
            raise ValueError(f"cyclic module declaration referring to {file}")
        if (file, module) in visited:
            return
        visited.add((file, module))
        discovered.add(file)
        active.add(file)
        try:
            yield from scan_file(file, module, directory, visit)
        finally:
            active.remove(file)

    for module in MODULES:
        source = module.with_suffix(".rs")
        if source.is_file():
            yield from visit(source, ("crate", module.name), module)

    # Retain the source-family scan even for files without a module declaration.
    for module in MODULES:
        family = set(module.parent.glob(module.name + "*.rs")) | set(module.rglob("*.rs"))
        directories = [(file.parent if file.name == "mod.rs" else file.with_suffix(""), file)
                       for file in family]
        for directory, file in sorted(directories):
            if relative_source(file) in discovered:
                continue
            relative = directory.relative_to(module.parent)
            yield from visit(file, ("crate", *relative.parts), directory)


# trace:TASK-4400 | ai:codex
class ScanError(ValueError):
    pass


def scan_file(file, module, directory, visit):
    offsets = []
    position = 0

    def error_at(index, message):
        line = source.count("\n", 0, offsets[index]) + 1 if offsets else 1
        return ScanError(f"{file}:{line}: scanner error: {message}")

    def items(index, end, module, directory, path_dir):
        nonlocal position
        explicit_path = None
        while index < end:
            position = index
            token = tokens[index]
            index += 1
            following = tokens[index] if index < end else ""
            if token == "#" and following == "[":
                close = ends[index]
                attr = tokens[index + 1:close]
                if len(attr) == 3 and attr[:2] == ["path", "="]:
                    explicit_path = module_path(attr[2])
                index = close + 1
                continue
            if token == "pub":
                if following == "(":
                    index = ends[index] + 1
                continue

            path_attribute, explicit_path = explicit_path, None
            if (token == "mod" and lexer.is_ident(following) and index + 1 < end
                    and tokens[index + 1] in {"{", ";"}):
                child = module + (following,)
                child_dir = directory / following.removeprefix("r#")
                if path_attribute is not None:
                    child_dir = path_dir / path_attribute
                if tokens[index + 1] == "{":
                    close = ends[index + 1]
                    yield from items(index + 2, close, child, child_dir, child_dir)
                    index = close + 1
                else:
                    if path_attribute is not None:
                        yield from visit(child_dir, child, child_dir.parent)
                    else:
                        for candidate in (child_dir.with_suffix(".rs"), child_dir / "mod.rs"):
                            if candidate.is_file():
                                yield from visit(candidate, child, child_dir)
                    index += 2
            elif (token == "macro_rules" and following == "!"
                  and index + 2 < end and tokens[index + 2] in DELIMITERS):
                index = ends[index + 2] + 1
            # A use tree starts with a path, group, or glob, unlike use<'a>.
            elif token == "use" and (lexer.is_ident(following) or following in {"::", "{", "*"}):
                try:
                    stop = tokens.index(";", index, end)
                except ValueError:
                    raise error_at(position, "missing ';' after use declaration") from None
                for binding, path in lexer.use_paths(tokens[index:stop]):
                    resolved = resolve_path(path, module)
                    if resolved[:2] in RESTRICTED:
                        yield file.as_posix(), "use", import_site(binding, path, resolved)
                index = stop + 1
            elif lexer.is_ident(token) and (
                token not in lexer.RUST_KEYWORDS or token in {"crate", "self", "super", "Self"}
            ):
                path = [token]
                while (index + 1 < end and tokens[index] == "::"
                       and lexer.is_ident(tokens[index + 1])):
                    path.append(tokens[index + 1])
                    index += 2
                resolved = resolve_path(tuple(path), module)
                if resolved[:2] in RESTRICTED:
                    yield file.as_posix(), "qualified", "::".join(resolved)
                # Macro input is a token tree, which need not contain Rust items.
                if index + 1 < end and tokens[index] == "!" and tokens[index + 1] in DELIMITERS:
                    index = ends[index + 1] + 1

    try:
        source = file.read_text(encoding="utf-8")
        tokens = lexer.tokens(source, offsets=offsets)
        ends = delimiter_ends(tokens, error_at)
        yield from items(0, len(tokens), module, directory, file.parent)
    except ScanError:
        raise
    except lexer.RustLexError as error:
        raise ScanError(f"{file}:{error.lineno}: scanner error: {error}") from error
    except Exception as error:
        raise error_at(position, str(error)) from error


def main():
    entries = json.loads(BASELINE.read_text(encoding="utf-8"))
    # trace:TASK-4400 | ai:codex
    baseline = {(file, kind, path) for file, kinds in entries.items()
                for kind, paths in kinds.items() for path in paths}
    try:
        current = set(scan())
    except ScanError as error:
        print(error, file=sys.stderr)
        return 1
    added = current - baseline
    for file, kind, path in sorted(added):
        print(f"{file}: new restricted import or path {path} [{kind}]")
    for file, kind, path in sorted(baseline - current):
        print(f"{file}: {path} disappeared; shrink {BASELINE} [{kind}]")
    return int(bool(added))


if __name__ == "__main__":
    raise SystemExit(main())
