#!/usr/bin/env python3
"""Keep separated crates outside core's store writers and gate modules (ADR-602)."""
# trace:TASK-4425 | ai:codex
# Ledger growth requires a changed reason naming a spec ID in this branch's
# commit subjects. Known limits of the lexical check:
# - Every aida_core glob is refused, regardless of its exports.
# - Writer rows count even when the only sink is string truncation.
# - A file module declared under cfg(test) elsewhere is still scanned.
# - Reusing a local alias in two functions of one module may over-count.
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
# A transitive same-file call walk also flags readers such as seat_clone_root.
# Keep explicit forwarding writers whose bodies lack their own inventory row.
FORWARDERS = {
    'db::cache_lock::reclaim_dead_lock_info',  # delegates removal to reclaim_dead_lock_info_probed
    'db::redo::commit',  # commits via commit_with_fault
    'fs_atomic::write_atomic_mode_owner',  # writes via write_mode_owner_seq
    'fs_atomic::write_atomic_mode',  # delegates to write_atomic_mode_owner
    'mailbox::write_local_message',  # writes via write_local_message_with_deliveries
    'mailbox::write_local_message_quiet',  # calls write_local_message in both cfg branches
}
SPEC = re.compile(r'(?<![\w-])[A-Z]+-[A-Z0-9-]*[0-9]+(?![\w-])')
spec = importlib.util.spec_from_file_location('exec_lexer', ROOT / 'scripts/check-exec-context.py')
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


def require_inside(src, path, location):
    if not path.resolve().is_relative_to(src.resolve()):
        raise ValueError(f'{location}: {path.relative_to(ROOT) if path.is_relative_to(ROOT) else path} outside src/')


def check_layout(file, manifest):
    src = file.parent / 'src'
    package = manifest.get('package', {})
    build = package.get('build', True)
    if build is not False:
        script = build if isinstance(build, str) else 'build.rs'
        if 'build' in package or (file.parent / script).is_file():
            raise ValueError(f'{file}: build script {script} refused')
    for target in (manifest.get('lib', {}), *manifest.get('bin', [])):
        if 'path' in target:
            require_inside(src, file.parent / target['path'], file)


def workspace():
    config = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']
    excluded = {p for pattern in config.get('exclude', []) for p in ROOT.glob(pattern)}
    for pattern in config['members']:
        for member in sorted(ROOT.glob(pattern)):
            if member in excluded:
                continue
            crate = member.relative_to(ROOT).as_posix()
            if crate in NOT_SEPARATED:
                continue
            file = member / 'Cargo.toml'
            manifest = tomllib.loads(file.read_text())
            if crate in SEPARATED:
                check_layout(file, manifest)
            for section in (manifest, *manifest.get('target', {}).values()):
                for key in ('dependencies', 'build-dependencies', 'dev-dependencies'):
                    for name, dep in section.get(key, {}).items():
                        if isinstance(dep, dict) and dep.get('workspace'):
                            dep = config['dependencies'][name]
                        package = dep.get('package', name) if isinstance(dep, dict) else name
                        if package != 'aida-core':
                            continue
                        if crate not in SEPARATED:
                            raise ValueError(f'{crate} depends on aida-core without a classification')
                        if name != package:
                            raise ValueError(f'{file}: renamed aida-core dependency {name} refused')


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


def test_condition(ts, start):
    """A test predicate must be required, not merely an option in any()."""
    if ts[start] == 'test':
        return ts[start + 1] in {',', ')'}
    if ts[start:start + 2] != ['all', '(']:
        return False
    i = start + 2
    while ts[i] != ')':
        if test_condition(ts, i):
            return True
        while ts[i] not in {',', ')'}:
            i = closing(ts, i) + 1 if ts[i] == '(' else i + 1
        if ts[i] == ',':
            i += 1
    return False


def production(source):
    offsets = []
    ts = lexer.tokens(source, offsets=offsets)
    keep = []
    i = 0
    while i < len(ts):
        if ts[i:i + 4] == ['#', '[', 'cfg', '('] and test_condition(ts, i + 4):
            i = closing(ts, i + 1) + 1
            while ts[i:i + 2] == ['#', '[']:
                i = closing(ts, i + 1) + 1
            # A grouped import's braces belong to the use item, which ends
            # at its semicolon.
            if ts[i] == 'pub':
                i += 1
                if ts[i] == '(':
                    i = closing(ts, i) + 1
            if ts[i] == 'use':
                i = ts.index(';', i) + 1
                continue
            while ts[i] not in {';', '{'}:
                i = closing(ts, i) + 1 if ts[i] in {'(', '['} else i + 1
            i = (closing(ts, i) if ts[i] == '{' else i) + 1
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


def targets():
    forbidden = {('aida_core', *name.split('::')): 'function' for name in FORWARDERS}
    inventory = tomllib.loads((ROOT / 'scripts/store-writers.toml').read_text())
    for row in inventory['writer']:
        path, item = row['path'], row['item']
        if not path.startswith('aida-core/src/') or row.get('disposition') == 'read_only':
            continue
        relative = Path(path).relative_to('aida-core/src')
        parts = (*relative.with_suffix('').parts, *item.split('::'))
        if any(part == 'tests' or part.endswith('_tests') for part in parts):
            continue
        module = ('aida_core', *module_path(relative))
        if item.startswith('impl '):
            header = item[5:].rsplit('::', 1)[0].split(' for ')[-1]
            name = re.sub(r'<[^<>]*>', '', header).strip()
            forbidden[*module, *name.split('::')] = 'type'
        elif item.startswith('trait '):
            trait, method = item[6:].rsplit('::', 1)
            owner = (*module, *trait.split('::'))
            forbidden[owner] = 'trait'
            forbidden[*owner, method] = 'trait_method'
        elif '::' not in item and item.isidentifier():
            forbidden[*module, item] = 'function'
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
            elif path[:-1] in identities and identities[path[:-1]][0] == 'trait':
                method = (*identities[path[:-1]][1], path[-1])
                if method in identities:
                    identities[alias] = identities[method]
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


def module_file(literal, location):
    raw = re.fullmatch(r'r(#*)"(.*)"\1', literal, re.DOTALL)
    if raw:
        return raw[2]
    # Rust escapes can spell separators or dots. Refuse unfamiliar spellings
    # rather than checking a different path from the one rustc will open.
    if not literal.startswith('"') or '\\' in literal:
        raise ValueError(f'{location}: unsupported module path {literal}')
    return literal[1:-1]


def references(file, src):
    """Collect import bindings and reference sites before resolving forward exports."""
    source = file.read_text()
    ts, offsets = production(source)
    newlines = [i for i, char in enumerate(source) if char == '\n']
    module = ('crate', *module_path(file.relative_to(src)))
    directory = file.parent
    module_dir = directory if file.stem in {'lib', 'main', 'mod'} else file.with_suffix('')
    explicit_dir = None
    stack = []
    bindings, sites = [], []
    i = 0
    while i < len(ts):
        token = ts[i]
        if ts[i:i + 2] == ['path', '='] and ts[i - 1] in {'[', ','}:
            line = bisect_right(newlines, offsets[i]) + 1
            location = f'{file.relative_to(ROOT)}:{line}'
            explicit_dir = directory / module_file(ts[i + 2], location)
            require_inside(src, explicit_dir, location)
        elif token == '{':
            stack.append((module, directory, module_dir))
            if i >= 2 and ts[i - 2] == 'mod':
                module = (*module, lexer.identifier_name(ts[i - 1]))
                directory = module_dir = explicit_dir or module_dir / module[-1]
                explicit_dir = None
        elif token == '}':
            module, directory, module_dir = stack.pop()
        elif token == ';':
            explicit_dir = None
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
            # In <T as Trait>::method the closing angle separates the trait
            # from its method without changing the resolved path.
            if ts[i + 1:i + 3] == ['>', '::'] and i + 3 < len(ts) and lexer.is_ident(ts[i + 3]):
                path.append(lexer.identifier_name(ts[i + 3]))
                i += 3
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
        if kind == 'trait':
            method = (*target, *path[i:i + 1])
            if identities.get(method, (None,))[0] != 'trait_method':
                return None
            target = method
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
            require_inside(src, file, file.relative_to(ROOT))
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
