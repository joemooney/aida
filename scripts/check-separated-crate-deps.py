#!/usr/bin/env python3
"""Keep separated crates outside core's store writers and gate modules (ADR-602)."""
# trace:TASK-4425 | ai:codex
import argparse
from bisect import bisect_right
from collections import defaultdict
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
LEDGER = 'scripts/separated-crate-deps.json'
SEPARATED = {'aida-tui', 'aida-porcelain'}
NOT_SEPARATED = {
    'aida-cli-lib': 'engine command implementations',
    'aida-cli': 'engine executable',
    'aida-mcp': 'engine MCP transport and store handler',
    'aida-crate': 'published engine facade',
    'aida-testkit': 'engine test fixtures',
    'aida-term': 'shared terminal primitives',
    'aida-cmdkit': 'shared command primitives',
}
# Both the gate decisions and their ledger reader belong to the engine.
GATES = {'aida_core::gates', 'aida_core::gate_ledger_read'}
SPEC = re.compile(r'(?<![\w-])[A-Z]+-[A-Z0-9-]*[0-9]+(?![\w-])')
spec = importlib.util.spec_from_file_location('exec_lexer', ROOT / 'scripts/check-exec-context.py')
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


def workspace():
    config = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']
    excluded = {p for pattern in config.get('exclude', []) for p in ROOT.glob(pattern)}
    for pattern in config['members']:
        for member in sorted(ROOT.glob(pattern)):
            if member in excluded:
                continue
            crate = member.relative_to(ROOT).as_posix()
            if crate in SEPARATED or crate in NOT_SEPARATED:
                continue
            manifest = tomllib.loads((member / 'Cargo.toml').read_text())
            for section in (manifest, *manifest.get('target', {}).values()):
                for key in ('dependencies', 'build-dependencies', 'dev-dependencies'):
                    for name, dep in section.get(key, {}).items():
                        if isinstance(dep, dict) and dep.get('workspace'):
                            dep = config['dependencies'][name]
                        package = dep.get('package', name) if isinstance(dep, dict) else name
                        if package == 'aida-core':
                            raise ValueError(f'{crate} depends on aida-core without a classification')


def module_path(relative):
    parts = relative.with_suffix('').parts
    return parts[:-1] if parts[-1] in {'mod', 'lib', 'main'} else parts


def closing(ts, start):
    end = {'{': '}', '[': ']', '(': ')'}[ts[start]]
    depth = 1
    for i in range(start + 1, len(ts)):
        depth += (ts[i] == ts[start]) - (ts[i] == end)
        if not depth:
            return i
    raise ValueError('unclosed Rust delimiter')


def production(source):
    offsets = []
    ts = lexer.tokens(source, offsets=offsets)
    keep = []
    i = 0
    while i < len(ts):
        if ts[i:i + 7] == ['#', '[', 'cfg', '(', 'test', ')', ']']:
            i += 7
            while ts[i:i + 2] == ['#', '[']:
                i = closing(ts, i + 1) + 1
            # A grouped import's braces belong to the use item, which ends
            # at its semicolon.
            if ts[i] == 'use':
                i = ts.index(';', i) + 1
                continue
            while ts[i] not in {';', '{'}:
                i = closing(ts, i) + 1 if ts[i] in {'(', '['} else i + 1
            i = (closing(ts, i) if ts[i] == '{' else i) + 1
        elif ts[i:i + 3] == ['mod', 'tests', '{']:
            i = closing(ts, i + 2) + 1
        else:
            keep.append(i)
            i += 1
    return [ts[k] for k in keep], [offsets[k] for k in keep]


def imports(ts, start):
    """Pair each expanded use leaf with its source token, including grouped self."""
    end = ts.index(';', start)
    leaves = lexer.use_paths(ts[start:end])
    positions = [i for i in range(start, end)
                 if ts[i] not in {'{', '}', ',', '::', 'as'} and ts[i - 1] != 'as'
                 and ts[i + 1] in {',', '}', 'as', ';'}]
    return end, [(lexer.identifier_name(alias), tuple(map(lexer.identifier_name, path)), pos)
                 for (alias, path), pos in zip(leaves, positions, strict=True)]


def writer_functions(file, names):
    # The inventory follows qualified calls. Recognize a bare forwarding
    # expression such as mailbox::write_local_message's single tail call.
    # A general call graph would also pull in unrelated readers of the same files.
    if not file.is_file():
        return
    ts, _ = production(file.read_text())
    calls = {}
    depth = 0
    for i, token in enumerate(ts):
        if not depth and token == 'fn':
            start = ts.index('{', i)
            end = closing(ts, start)
            if ts[start + 2] == '(' and closing(ts, start + 2) == end - 1:
                calls[ts[i + 1]] = ts[start + 1]
        depth += (token == '{') - (token == '}')
    while True:
        wrappers = {name for name, called in calls.items() if called in names} - names
        if not wrappers:
            return
        names.update(wrappers)


def targets():
    functions = defaultdict(set)
    types = set()
    inventory = tomllib.loads((ROOT / 'scripts/store-writers.toml').read_text())
    for row in inventory['writer']:
        path, item = row['path'], row['item']
        if not path.startswith('aida-core/src/'):
            continue
        relative = Path(path).relative_to('aida-core/src')
        parts = (*relative.with_suffix('').parts, *item.split('::'))
        if any(part == 'tests' or part.endswith('_tests') for part in parts):
            continue
        module = ('aida_core', *module_path(relative))
        if item.startswith('impl '):
            header = item[5:].rsplit('::', 1)[0].split(' for ')[-1]
            name = re.sub(r'<[^<>]*>', '', header).strip()
            types.add((*module, *name.split('::')))
        elif '::' not in item and item.isidentifier():
            functions[relative].add(item)

    forbidden = {path: 'type' for path in types}
    for relative, names in functions.items():
        writer_functions(ROOT / 'aida-core/src' / relative, names)
        for name in names:
            forbidden['aida_core', *module_path(relative), name] = 'function'
    for gate in GATES:
        forbidden[tuple(gate.split('::'))] = 'gate'

    # Follow public exports, including db::Cache -> Cache. Retain the
    # inventoried path for functions and use the root export for types.
    exports = []
    for file in sorted((ROOT / 'aida-core/src').rglob('*.rs')):
        source = file.read_text()
        if 'use' not in source or 'pub' not in source:
            continue
        module = ('aida_core', *module_path(file.relative_to(ROOT / 'aida-core/src')))
        ts, _ = production(source)
        for i in range(len(ts) - 1):
            if ts[i:i + 2] == ['pub', 'use']:
                _, leaves = imports(ts, i + 2)
                for alias, path, _ in leaves:
                    exports.append(((*module, alias), relative_path(module, path)))
    identities = {path: (kind, path) for path, kind in forbidden.items()}
    changed = True
    while changed:
        changed = False
        for alias, path in exports:
            if alias in identities:
                continue
            if path in identities:
                identities[alias] = identities[path]
                changed = True
            elif path[:2] in identities and identities[path[:2]][0] == 'gate':
                identities[alias] = ('gate_item', path[:3])
                changed = True
    roots = {target: alias for alias, (kind, target) in identities.items()
             if kind == 'type' and len(alias) == 2}
    for alias, (kind, target) in identities.items():
        if kind == 'type' and target in roots:
            identities[alias] = (kind, roots[target])
    return identities


def relative_path(module, path):
    if path[0] == 'crate':
        return module[:1] + path[1:]
    if path[0] == 'self':
        return module + path[1:]
    while path and path[0] == 'super':
        module, path = module[:-1], path[1:]
    return module + path


def references(file, src):
    """Collect import bindings and reference sites before resolving forward exports."""
    source = file.read_text()
    ts, offsets = production(source)
    newlines = [i for i, char in enumerate(source) if char == '\n']
    module = ('crate', *module_path(file.relative_to(src)))
    stack = []
    bindings, sites = [], []
    i = 0
    while i < len(ts):
        token = ts[i]
        if token == '{':
            stack.append(module)
            if i >= 2 and ts[i - 2] == 'mod':
                module = (*module, lexer.identifier_name(ts[i - 1]))
        elif token == '}':
            module = stack.pop()
        elif token == 'use':
            i, leaves = imports(ts, i + 1)
            for alias, path, pos in leaves:
                bindings.append(((*module, alias), path))
                sites.append((module, path, bisect_right(newlines, offsets[pos]) + 1))
        elif ts[i:i + 3] == ['extern', 'crate', 'aida_core']:
            alias = ts[i + 4] if ts[i + 3] == 'as' else 'aida_core'
            bindings.append(((*module, alias), ('aida_core',)))
            i = ts.index(';', i)
        elif lexer.is_ident(token):
            start = i
            path = [lexer.identifier_name(token)]
            while i + 2 < len(ts) and ts[i + 1] == '::' and lexer.is_ident(ts[i + 2]):
                path.append(lexer.identifier_name(ts[i + 2]))
                i += 2
            sites.append((module, tuple(path), bisect_right(newlines, offsets[start]) + 1))
        i += 1
    return bindings, sites


def resolve(module, path, aliases, seen=frozenset()):
    if path[0] == 'aida_core':
        return {path}
    local = relative_path(module, path)
    for i in range(len(local), 1, -1):
        name = local[:i]
        if name in aliases and name not in seen:
            resolved = set()
            for binding in aliases[name]:
                resolved.update(resolve(name[:-1], binding + local[i:], aliases, seen | {name}))
            return resolved
    # Local globs can re-export a core name without spelling its alias.
    for i in range(len(local) - 1, 0, -1):
        glob = (*local[:i], '*')
        if glob in aliases and glob not in seen:
            resolved = set()
            for binding in aliases[glob]:
                resolved.update(resolve(glob[:-1], binding[:-1] + local[i:], aliases, seen | {glob}))
            return resolved
    return set()


def target_for(path, identities):
    for i in range(2, len(path) + 1):
        if path[:i] not in identities:
            continue
        kind, target = identities[path[:i]]
        if kind == 'gate':
            return '::'.join((*target, *path[i:i + 1]))
        return '::'.join(target)
    return None


def scan():
    workspace()
    identities = targets()
    edges = defaultdict(list)
    for crate in sorted(SEPARATED):
        src = ROOT / crate / 'src'
        aliases, sites = defaultdict(set), {}
        for file in sorted(src.rglob('*.rs')):
            imports_here, sites[str(file.relative_to(ROOT))] = references(file, src)
            for name, path in imports_here:
                aliases[name].add(path)
        for file, references_here in sites.items():
            for module, path, line in references_here:
                found = set()
                for resolved in resolve(module, path, aliases):
                    if resolved[-1] == '*':
                        raise ValueError(f'{file}:{line}: forbidden glob import {"::".join(resolved)}')
                    target = target_for(resolved, identities)
                    if target:
                        found.add(target)
                for target in sorted(found):
                    edges[file, target].append(line)
    return edges


def read_ledger(text):
    def unique(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError('duplicate key in separated crate ledger')
        return obj

    data = json.loads(text, object_pairs_hook=unique)
    if not isinstance(data, dict) or set(data) != {'edges'} or not isinstance(data['edges'], dict):
        raise ValueError('invalid separated crate ledger')
    result = {}
    for file, entries in data['edges'].items():
        if not isinstance(entries, dict) or not entries:
            raise ValueError(f'{file}: invalid ledger entries')
        for target, entry in entries.items():
            if (not isinstance(entry, dict) or set(entry) != {'count', 'reason'}
                    or type(entry['count']) is not int or entry['count'] <= 0):
                raise ValueError(f'{file} {target}: invalid ledger entry')
            if not isinstance(entry['reason'], str) or not SPEC.search(entry['reason']):
                raise ValueError(f'{file} {target}: reason requires a spec ID')
            result[file, target] = entry
    return result


def git(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT, text=True).strip()


def check_growth(ledger, ref):
    base = git('rev-parse', '--verify', '--end-of-options', ref + '^{commit}')
    old = {}
    if git('ls-tree', '--name-only', base, LEDGER):
        old = read_ledger(git('show', f'{base}:{LEDGER}'))
    subjects = set(SPEC.findall(git('log', '--no-merges', '--format=%s', f'{base}..HEAD')))
    for key, entry in ledger.items():
        previous = old.get(key, {})
        if entry['count'] > previous.get('count', 0):
            reason = entry['reason']
            if reason == previous.get('reason') or not subjects.intersection(SPEC.findall(reason)):
                raise ValueError(f'{" ".join(key)}: growth requires a changed reason naming a spec ID in branch commit subjects')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', help='require branch justification for new or raised entries')
    parser.add_argument('--update', action='store_true', help='prune reductions only')
    args = parser.parse_args()
    actual = scan()
    ledger = read_ledger((ROOT / LEDGER).read_text())
    errors = []
    reduced = {}
    for file, target in sorted(actual.keys() | ledger.keys()):
        key = file, target
        lines = actual.get(key, [])
        old, new = ledger.get(key, {}).get('count', 0), len(lines)
        if new > old:
            errors.extend(f'{file}:{line}: forbidden {target} ({old} -> {new})' for line in lines)
        elif new < old and not args.update:
            errors.append(f'ledger is too large: {file} {target} {old} -> {new}; run scripts/check-separated-crate-deps.py --update')
        if 0 < new <= old:
            reduced[key] = {**ledger[key], 'count': new}
    if errors:
        raise ValueError('\n'.join(errors))
    if args.base:
        check_growth(reduced, args.base)
    if args.update and reduced != ledger:
        edges = {}
        for (file, target), entry in reduced.items():
            edges.setdefault(file, {})[target] = entry
        (ROOT / LEDGER).write_text(json.dumps({'edges': edges}, indent=2, sort_keys=True) + '\n')
    print(f'Separated crate dependencies: {sum(map(len, actual.values()))} edges across {len(actual)} entries')


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, KeyError, IndexError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
