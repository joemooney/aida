#!/usr/bin/env python3
"""Keep aida-review a satellite: aida-core and gate/ never import it; it never reaches aida-cli-lib."""
# trace:TASK-HOME-2112 | ai:claude
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
BELOW = ('aida-core', 'aida-cli-lib/src/gate')  # source trees that must never name the review crate
IMPORT = re.compile(r'\baida_review\b')  # whole-text scan: comment and string mentions are refused too
KINDS = ('dependencies', 'dev-dependencies', 'build-dependencies')


def violations(root=ROOT):
    found, graph = [], {}
    workspace = tomllib.loads((root / 'Cargo.toml').read_text(encoding='utf-8'))['workspace']
    for member in workspace['members']:
        manifest = tomllib.loads((root / member / 'Cargo.toml').read_text(encoding='utf-8'))
        deps = graph[manifest['package']['name']] = set()
        for table in (manifest, *manifest.get('target', {}).values()):
            for key, spec in ((k, s) for kind in KINDS for k, s in table.get(kind, {}).items()):
                if isinstance(spec, dict) and spec.get('workspace'):
                    spec = workspace.get('dependencies', {}).get(key, spec)
                deps.add(package := spec.get('package', key) if isinstance(spec, dict) else key)
                if package == 'aida-review' != key:  # a rename would hide imports from the scan
                    found.append(f'{member}/Cargo.toml: aida-review must not be renamed to `{key}`')
    if not {'aida-core', 'aida-review'} <= graph.keys():
        raise ValueError('workspace members must include aida-core and aida-review')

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
    for below in BELOW:
        paths = sorted((root / below).rglob('*.rs'))
        if not paths:
            raise ValueError(f'source inventory is empty: {below}')
        found += [f'{path.relative_to(root)}:{number}: {below} must not reference aida_review' for path in paths
                  for number, line in enumerate(path.read_text(encoding='utf-8').splitlines(), 1) if IMPORT.search(line)]
    return found


if __name__ == '__main__':
    problems = violations()
    print('\n'.join(f'error: {line}' for line in problems) or 'ok: aida-review dependency direction holds',
          file=sys.stderr if problems else sys.stdout)
    sys.exit(1 if problems else 0)
