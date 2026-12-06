#!/usr/bin/env python3
"""Check the resolved dependency graph and forbid review references and source loads in gate code."""
# trace:TASK-HOME-2112 | ai:codex
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
GATE = Path("aida-cli-lib/src/gate")
ALLOWLIST = Path("scripts/review-crate-loads.txt")
LOADS = {"include", "include_str", "include_bytes"}
spec = importlib.util.spec_from_file_location("exec_lexer", ROOT / "scripts/check-exec-context.py")
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


def dependency_checks(root, locked):
    command = ["cargo", "metadata", "--format-version", "1", "--offline", "--all-features"]
    command += ["--locked"] if locked else []
    data = json.loads(subprocess.check_output(command, cwd=root, timeout=60))
    packages = {package["id"]: package for package in data["packages"]}
    members = {packages[package]["name"]: package for package in data["workspace_members"]}
    review = packages[members["aida-review"]]
    lib, = (t["name"] for t in review["targets"] if "lib" in t["kind"] or "proc-macro" in t["kind"])
    graph = {node["id"]: node["deps"] for node in data["resolve"]["nodes"]}
    cli_deps = graph[members["aida-cli-lib"]]
    names = {lib, *(edge["name"] for edge in cli_deps if packages[edge["pkg"]]["name"] == "aida-review")}
    if any(not lexer.IDENT.fullmatch(name) for name in names):
        raise ValueError(f"unsupported review library identifier: {sorted(names)}")
    found = []
    for start, target in (("aida-review", "aida-cli-lib"), ("aida-core", "aida-review")):
        seen, pending = set(), [members[start]]
        while pending:
            package = pending.pop()
            if packages[package]["name"] == target:
                found.append(f"{start} must not depend on {target}")
                break
            if package not in seen:
                seen.add(package)
                pending.extend(edge["pkg"] for edge in graph[package])
    return found, names


def closing_token(tokens, start):
    depth = 0
    for index in range(start, len(tokens)):
        depth += (tokens[index] in ("[", "(", "{")) - (tokens[index] in ("]", ")", "}"))
        if not depth:
            return index
    raise ValueError("unterminated Rust token group")


def source_sites(source, names):
    positioned = lexer.tokens(source, positioned=True)
    tokens = [token for token, _, _ in positioned]
    loads, references = [], []
    for i, (token, offset, _) in enumerate(positioned):
        end = None
        if token == "#" and (tokens[i + 1:i + 2] == ["["] or tokens[i + 1:i + 3] == ["!", "["]):
            start = i + 2 if tokens[i + 1] == "!" else i + 1
            close = closing_token(tokens, start)
            if tokens[start + 1:start + 2] == ["path"] or any(
                tokens[j - 1:j + 2] == [",", "path", "="] for j in range(start + 2, close)
            ):
                end = close
        elif token in LOADS and tokens[i + 1:i + 2] in (["!"], ["as"]):
            end = closing_token(tokens, i + 2) if tokens[i + 1] == "!" else i + 2
        if end is not None:
            loads.append((source.count("\n", 0, offset) + 1, source[offset:positioned[end][2]]))
        if token in names:
            references.append((source.count("\n", 0, offset) + 1, token))
    return loads, references


def source_files(path):
    if path.is_symlink() or not (path.is_dir() or path.is_file()):
        raise ValueError(f"unexpected file type: {path}")
    if path.is_dir():
        for child in sorted(path.iterdir()):
            yield from source_files(child)
    else:
        yield path


def violations(root=ROOT, *, locked=True):
    found, names = dependency_checks(root, locked)
    approvals = {}
    for row in (root / ALLOWLIST).read_text(encoding="utf-8").splitlines():
        if row and not row.startswith("#"):
            site, digest, _reason = row.split(maxsplit=2)
            if site in approvals:
                raise ValueError(f"invalid allowlist entry: {row}")
            approvals[site] = digest
    for path in source_files(root / GATE):
        relative = path.relative_to(root / GATE).as_posix()
        try:
            source = path.read_bytes().decode("utf-8")
        except UnicodeDecodeError:
            continue
        loads, references = source_sites(source, names)
        found.extend(f"{GATE / relative}:{line}: forbidden reference to {token}" for line, token in references)
        if loads:
            site = f"{relative}:" + ",".join(str(line) for line, _ in loads)
            digest = hashlib.sha256(json.dumps(loads).encode("ascii")).hexdigest()
            if approvals.pop(site, None) != digest:
                found.extend(f"{GATE / relative}:{line}: unapproved source load" for line, _ in loads)
    found.extend(f"{GATE / site}: stale source-load approval" for site in sorted(approvals))
    return found


if __name__ == "__main__":
    try:
        problems = violations()
    except (OSError, ValueError, LookupError, StopIteration, subprocess.SubprocessError) as error:
        sys.exit(f"error: review crate direction check failed: {error}")
    print("\n".join(f"error: {line}" for line in problems) or "ok: aida-review dependency direction holds")
    sys.exit(bool(problems))
