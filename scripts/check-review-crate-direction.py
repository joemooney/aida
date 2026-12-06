#!/usr/bin/env python3
"""Keep aida-review a satellite: aida-core and gate/ never import it; it never reaches aida-cli-lib."""
# trace:TASK-HOME-2112 | ai:claude
import os
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
GATE = 'aida-cli-lib/src/gate'
IMPORT = re.compile(r'\baida_review\b')  # whole-text scan: comment and string mentions are refused too
# Cargo still accepts the underscore spellings in the 2021 edition.
KINDS = ('dependencies', 'dev-dependencies', 'build-dependencies', 'dev_dependencies', 'build_dependencies')
# Explicit source loads, outside comments and string literals (the later alternatives consume those).
# `path` is the literal target; a load without one cannot be followed. Build-script output is exempt:
# its generator is scanned itself.
LOAD = re.compile(r"""
    (?P<load> \#\s*!?\s*\[\s*path\s*= | \bcfg_attr\s*\([^\]]*?\bpath\s*= | \binclude\s*!\s*[(\[{] )
        (?!\s*concat!\(env!\("OUT_DIR"\),\ "/\w+\.rs"\)) \s* (?: r?\#*"(?P<path>[^"\\]+)" )?
    | //[^\n]* | /\*.*?\*/ | \bb?r(?P<hashes>\#*)".*?"(?P=hashes) | "(?:\\.|[^"\\])*" | '(?:\\.|[^'\\])'
    """, re.X | re.S)


def load_toml(path):
    return tomllib.loads(path.read_text(encoding='utf-8'))


def dependency_graph(root, found):
    """Edges and directory per in-repo crate: listed members plus every path dependency they reach."""
    graph, dirs, seen = {}, {}, set()
    workspace = (top := load_toml(root / 'Cargo.toml'))['workspace']
    todo = [root / member for member in workspace['members']]
    todo += [root / spec['path'] for source in top.get('patch', {}).values() for spec in source.values() if 'path' in spec]
    while todo:
        if (crate := todo.pop().resolve()) in seen:
            continue
        seen.add(crate)
        manifest = load_toml(crate / 'Cargo.toml')
        name = manifest['package']['name']
        dirs[name], deps = crate, graph.setdefault(name, set())
        for table in (manifest, *manifest.get('target', {}).values()):
            for key, spec in ((k, s) for kind in KINDS for k, s in table.get(kind, {}).items()):
                base = crate
                if isinstance(spec, dict) and spec.get('workspace'):
                    base, spec = root, workspace.get('dependencies', {}).get(key, spec)
                if isinstance(spec, dict) and 'path' in spec:  # Cargo makes these members implicitly
                    todo.append(base / spec['path'])
                deps.add(package := spec.get('package', key) if isinstance(spec, dict) else key)
                if package == 'aida-review' != key:  # a rename would hide imports from the scan
                    found.append(f'{os.path.relpath(crate, root)}/Cargo.toml: aida-review must not be renamed to `{key}`')
    if not {'aida-core', 'aida-review'} <= graph.keys():
        raise ValueError('workspace members must include aida-core and aida-review')
    return graph, dirs


def sources(root, tree, pattern, confined, found):
    """Text of every file in `tree` plus the files it loads by explicit path, whatever their suffix."""
    texts, todo = {}, sorted(path.resolve() for path in tree.rglob(pattern) if path.is_file())
    while todo:
        if (path := todo.pop(0)) in texts:
            continue
        texts[path] = path.read_text(encoding='utf-8')
        for match in LOAD.finditer(texts[path]):
            if not match['load']:
                continue
            target = (path.parent / match['path']).resolve() if match['path'] else None
            where = f'{os.path.relpath(path, root)}: source load `{match["path"] or match["load"]}`'
            if target is None or not target.is_file():
                found.append(f'{where} cannot be followed; use a literal path to an existing file')
            elif confined and not target.is_relative_to(tree):
                found.append(f'{where} must stay inside {os.path.relpath(tree, root)}')
            else:
                todo.append(target)
    return texts


def violations(root=ROOT):
    root, found = root.resolve(), []
    graph, dirs = dependency_graph(root, found)

    def closure(name):
        seen, todo = set(), [name]
        while todo:
            new = graph.get(todo.pop(), set()) - seen
            seen |= new
            todo += new
        return seen

    for start, target in (('aida-review', 'aida-cli-lib'), ('aida-core', 'aida-review')):
        if target in closure(start):
            found.append(f'{start} must not depend on {target}, directly or through a workspace crate')
    # aida-review and the crates under it may not pull in another crate's files; gate/ may, and they are scanned.
    below_review = (closure('aida-review') | {'aida-review', 'aida-core'}) & dirs.keys() - {'aida-cli-lib'}
    texts = {name: sources(root, dirs[name], '*.rs', True, found) for name in sorted(below_review)}
    texts[GATE] = sources(root, root / GATE, '*', False, found)
    for below in ('aida-core', GATE):  # source trees that must never name the review crate
        if not texts[below]:
            raise ValueError(f'source inventory is empty: {below}')
        found += [f'{os.path.relpath(path, root)}:{number}: {below} must not reference aida_review'
                  for path, text in texts[below].items()
                  for number, line in enumerate(text.splitlines(), 1) if IMPORT.search(line)]
    return found


if __name__ == '__main__':
    problems = violations()
    print('\n'.join(f'error: {line}' for line in problems) or 'ok: aida-review dependency direction holds',
          file=sys.stderr if problems else sys.stdout)
    sys.exit(1 if problems else 0)
