#!/usr/bin/env python3
"""Ratchet gate -> command-layer item edges; see gate-dependency-ratchet.md."""
# trace:TASK-3785 | ai:codex
import argparse
from bisect import bisect_right
import importlib.util
import json
import re
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
LEDGER = 'scripts/gate-dependencies-legacy.json'
TARGETS = frozenset('pr_cmd session seat_clone queue_cmd auto_complete awaiting_you orchestrator pr_ship pr_train drain_lock drain_state store_sync merge_hold'.split())
spec = importlib.util.spec_from_file_location('exec_lexer', ROOT / 'scripts/check-exec-context.py')
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


# trace:STORY-4656 | ai:codex
# The guard catches honest mistakes in new code. Someone can deliberately hide
# a call in a macro, an include or a custom re-export. Review covers that.
ENGINE = 'scripts/engine-files.json'
MACROS = {'println', 'eprintln', 'print', 'eprint', 'dbg'}
STREAMS = {'std::io::stdout', 'std::io::stderr', 'std::io::stdin'}
GLYPHS = {'glyph', 'glyphs', 'glyph_render'}
PLAIN = 'write crate::module::item'


def test_only(condition):
    if condition in (['test'], ['test', ',']):
        return True
    if condition[:2] != ['all', '(']:
        return False
    depth = 0
    for i, token in enumerate(condition):
        depth += (token == '(') - (token == ')')
        if depth == 1 and token == 'test' and condition[i + 1] in {',', ')'}:
            return True
    return False


def program(ts, offsets):
    start = 0
    for i, token in enumerate(ts):
        if i < start or token != '#' or ts[i:i + 4] != ['#', '[', 'cfg', '(']:
            continue
        end = ts.index(']', i)
        if not test_only(ts[i + 4:end - 1]):
            continue
        items = {'mod', 'fn', 'impl', 'use', 'const', 'static'}
        while ts[end] not in items | {'{', ';', '}', '=', ':', ',', '!'}:
            end += 1
        if ts[end] not in items:
            continue
        until_semicolon = ts[end] in {'use', 'static'} or ts[end] == 'const' and ts[end + 1] != 'fn'
        depth = 0
        while depth or ts[end] != ';':
            depth += (ts[end] == '{') - (ts[end] == '}')
            if ts[end] == '}' and not depth and not until_semicolon:
                break
            end += 1
        offsets[i:end + 1] = [None] * (end + 1 - i)
        ts[i:end + 1] = [''] * (end + 1 - i)
        start = end + 1
    offsets[:] = [offset for offset in offsets if offset is not None]
    ts = [token for token in ts if token]
    braces = []
    for i, token in enumerate(ts):
        if token == '{':
            braces.append(ts[i - 2:i - 1] == ['mod'])
        elif token == '}':
            braces.pop()
        elif token == 'super' and any(braces):
            raise ValueError(f'inline module uses super; {PLAIN}')
        elif ts[i:i + 2] == ['extern', 'crate']:
            raise ValueError(f'extern crate is forbidden; {PLAIN}')
    return ts


def edges(source, engine=None):
    """Unique (target module, first item) paths, including import bindings.

    Whole-file alias unions deliberately overcount shadowed names rather than
    letting a nested import conceal a dependency. Module imports alone are not
    item edges; uses through those imports are. Tests are included.
    """
    # trace:TASK-4400 | ai:codex
    offsets = []
    ts = lexer.tokens(source, offsets=offsets if engine else None)
    if engine:
        ts = program(ts, offsets)
        breaks = [m.start() for m in re.finditer('\n', source)]
    imports, excluded = [], set()
    for i, token in enumerate(ts):
        # trace:BUG-2567 | ai:codex
        # Current-crate aliases must participate in the same fixed-point
        # expansion as use bindings, including imports preceding the alias.
        if (ts[i:i + 4] == ['extern', 'crate', 'self', 'as']
                and i + 5 < len(ts) and lexer.is_ident(ts[i + 4])
                and ts[i + 5] == ';'):
            imports.append((lexer.identifier_name(ts[i + 4]), ('crate',), i))
            excluded.update(range(i, i + 6))
        if token == 'use':
            end = ts.index(';', i)
            imports.extend((lexer.identifier_name(alias),
                            normalize(path, import_binding=True, engine=engine), i)
                           for alias, path in lexer.use_paths(ts[i + 1:end]))
            excluded.update(range(i, end + 1))
    roots = {'crate', 'std', 'clap', 'colored'} | MACROS if engine else TARGETS | {'crate'}
    aliases = {name: {(name,)} for name in roots}
    for _ in range(len(imports) + 1):
        changed = False
        for alias, path, _ in imports:
            for resolved in resolve(path, aliases):
                if resolved[:1] == ('crate',) or (engine and resolved[0] in roots):
                    if engine and resolved[-1] == '*':
                        raise ValueError(f'engine glob {"::".join(resolved)}; {PLAIN}')
                    if engine and resolved in {('std',), ('crate',)} and alias != resolved[0]:
                        raise ValueError(f'engine root rename {alias}; {PLAIN}')
                    if not engine and (resolved == ('crate', '*') or
                                       (len(resolved) > 1 and resolved[1] in TARGETS and '*' in resolved)):
                        raise ValueError('gate command-layer glob import is forbidden')
                    values = aliases.setdefault(alias, set())
                    if resolved not in values:
                        values.add(resolved)
                        changed = True
        if not changed:
            break
    found = set()

    def record(path, i, macro=False):
        for canonical in resolve(path, aliases):
            if engine:
                engine(canonical, bisect_right(breaks, offsets[i]) + 1, macro)
                continue
            if canonical[:1] == ('crate',):
                canonical = canonical[1:]
            if len(canonical) >= 2 and canonical[0] in TARGETS:
                found.add('crate::' + '::'.join(canonical[:2]))

    for _, path, i in imports:
        record(path, i)
    for i, token in enumerate(ts):
        if i in excluded or not lexer.is_ident(token):
            continue
        if i >= 2 and ts[i - 1] == '::' and lexer.is_ident(ts[i - 2]) and ts[i - 2] not in lexer.RUST_KEYWORDS:
            continue
        path, end = [token], i + 1
        while end + 1 < len(ts) and ts[end] == '::' and lexer.is_ident(ts[end + 1]):
            path.append(ts[end + 1])
            end += 2
        record(normalize(tuple(path), engine=engine), i, ts[end:end + 1] == ['!'])
    return found


def normalize(path, *, import_binding=False, engine=None):
    # trace:TASK-4400 | ai:codex
    path = tuple(map(lexer.identifier_name, path))
    # Relative ancestor paths into a watched root module are also upward edges.
    original = path
    if engine and path[:1] == ('super',):
        return ('crate',) + path[1:]
    while path and path[0] in {'self', 'super'}:
        path = path[1:]
    # trace:TASK-3785 | ai:codex
    # Without source-module context an ancestor-only path has no canonical
    # identity. Dropping it would lose aliases (also grouped `self as name`)
    # and hide every subsequent item reference through that binding.
    if import_binding and not path and 'super' in original:
        raise ValueError('unresolved ancestor-module path ' + '::'.join(original)
                         + '; use an explicit crate:: path')
    if not engine and path and path[0] in TARGETS:
        path = ('crate',) + path
    return path


def resolve(path, aliases):
    return {prefix + path[1:] for prefix in aliases.get(path[0], {path[:1]})} if path else set()


def scan(root=ROOT):
    # Include new files before staging, as native lanes cannot stage Git metadata.
    directory = root / 'aida-cli-lib/src/gate'
    paths = sorted(directory.rglob('*.rs'))
    if not paths:
        raise ValueError('gate source inventory is empty')
    return {str(path.relative_to(root)): sorted(found) for path in paths
            if (found := edges(path.read_text(encoding='utf-8')))}


def validate(ledger):
    if ledger['version'] != 1 or ledger['owner'] != 'TASK-3785':
        raise ValueError('invalid gate ledger header')
    sites = ledger['edges']
    if any(not isinstance(items, list) or items != sorted(set(items)) for items in sites.values()):
        raise ValueError('gate ledger edges must be sorted and unique')
    if type(ledger['ceiling']) is not int or ledger['ceiling'] != sum(map(len, sites.values())):
        raise ValueError('invalid gate ledger ceiling')


def check_growth(ledger, previous):
    validate(ledger)
    validate(previous)
    if ledger['ceiling'] > previous['ceiling']:
        raise ValueError('gate dependency ceiling may only decrease relative to base')
    # A retirement cannot pay for a different upward dependency. File relocation
    # within gate is allowed, but new target items are not.
    current = {edge for items in ledger['edges'].values() for edge in items}
    old = {edge for items in previous['edges'].values() for edge in items}
    if current - old:
        raise ValueError(f'new gate dependency items relative to base: {sorted(current - old)}')


def argument_types():
    names = set()
    src = ROOT / 'aida-cli-lib/src'
    for file in [*src.rglob('cli.rs'), *src.rglob('*_args.rs')]:
        ts = lexer.tokens(file.read_text(encoding='utf-8'))
        for i, token in enumerate(ts):
            if token == 'pub' and ts[i + 1] in {'struct', 'enum'}:
                names.add(lexer.identifier_name(ts[i + 2]))
    return names


def forbidden(parts, types):
    return any(p in GLYPHS or p in types or p == 'cli' or p.endswith(('_args', '_cmd'))
               for p in parts)


def engine_sites(source, modules, types=frozenset()):
    sites = {}

    def record(path, line, macro):
        name = '::'.join(path[:3])
        if macro and path[-1] in MACROS:
            name = path[-1] + '!'
        elif (path[0] in {'clap', 'colored'} or name in STREAMS
              or name.startswith(('std::env::', 'std::process::'))):
            pass
        elif path[0] == 'crate' and forbidden(path, types):
            raise ValueError(f'line {line}: forbidden engine path {"::".join(path)}')
        elif path[0] != 'crate' or len(path) == 1:
            return
        elif path[1] in modules:
            return
        sites.setdefault(name, line)

    edges(source, record)
    # A module binding used for item access is counted through those items.
    parents = {name.rsplit('::', 1)[0] for name in sites if name.startswith('crate::')}
    return {name: line for name, line in sites.items() if name not in parents}


def validate_engine(data, types=frozenset()):
    files, exceptions = data['files'], data['exceptions']
    if (set(data) != {'version', 'owner', 'files', 'exceptions', 'ceiling'}
            or type(data['version']) is not int or data['version'] != 1
            or data['owner'] != 'STORY-4656' or not isinstance(files, list)
            or files != sorted(set(files)) or not isinstance(exceptions, dict)
            or not set(exceptions) <= set(files)):
        raise ValueError('invalid engine ledger')
    for file in files:
        path = Path(file)
        if (str(path) != file or path.parent != Path('aida-cli-lib/src')
                or path.suffix != '.rs' or path.stem.endswith(('_test', '_tests', 'tests'))
                or not path.stem.isidentifier()):
            raise ValueError(f'invalid engine file: {file}')
    for items in exceptions.values():
        if not isinstance(items, list) or items != sorted(set(items)):
            raise ValueError('engine exceptions must be sorted and unique')
        for item in items:
            parts = item.split('::')
            env = parts[:2] == ['std', 'env'] and len(parts) == 3
            crate = parts[0] == 'crate' and len(parts) in (2, 3) and not forbidden(parts, types)
            if not (env or crate) or not all(p.isidentifier() for p in parts):
                raise ValueError(f'invalid engine exception: {item}')
    if type(data['ceiling']) is not int or data['ceiling'] != sum(map(len, exceptions.values())):
        raise ValueError('invalid engine ceiling')


def check_engine(data, previous, write):
    types = argument_types()
    validate_engine(data, types)
    files = data['files']
    allowed = data['exceptions']
    modules = {Path(file).stem for file in files}
    actual = {}
    for file in files:
        sites = engine_sites((ROOT / file).read_text(encoding='utf-8'), modules, types)
        for name, line in sites.items():
            if name not in allowed.get(file, []):
                raise ValueError(f'{file}:{line}: engine uses {name}; return it in the answer '
                                 'and let the command print it')
        actual[file] = sorted(sites)
    if write:
        data = dict(data, exceptions=actual, ceiling=sum(map(len, actual.values())))
    else:
        for file in files:
            unused = set(allowed.get(file, [])) - set(actual[file])
            if unused:
                raise ValueError(f'{file}: unused engine exception {sorted(unused)}; '
                                 'prune with --write-ledger --base REF')
    if previous is not None:
        validate_engine(previous, types)
        old = set(previous['files'])
        for file in old - set(files):
            if (ROOT / file).exists():
                raise ValueError(f'{file}: existing engine file removed from list')
        added = sum(len(actual[file]) for file in set(files) - old)
        if data['ceiling'] > previous['ceiling'] + added:
            raise ValueError('engine ceiling may rise only by exceptions of newly listed files')
        for file in old.intersection(files):
            if set(actual[file]) - set(previous['exceptions'].get(file, [])):
                raise ValueError(f'{file}: new engine exception on existing file')
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', help='refuse ceiling growth relative to this Git revision')
    parser.add_argument('--write-ledger', action='store_true', help='capture/prune current edges')
    args = parser.parse_args()
    actual = scan()
    ledger = ({'version': 1, 'owner': 'TASK-3785', 'ceiling': sum(map(len, actual.values())), 'edges': actual}
              if args.write_ledger else json.loads((ROOT / LEDGER).read_text()))
    validate(ledger)
    if ledger['edges'] != actual:
        raise ValueError('gate dependency ledger mismatch; inspect changes and prune with --write-ledger --base REF')
    previous_engine = None
    if args.base:
        base = subprocess.check_output(['git', 'rev-parse', '--verify', args.base + '^{commit}'], cwd=ROOT, text=True).strip()
        files = subprocess.check_output(['git', 'ls-tree', '--name-only', base, LEDGER, ENGINE], cwd=ROOT, text=True).splitlines()
        if ENGINE in files:
            previous_engine = json.loads(subprocess.check_output(
                ['git', 'show', f'{base}:{ENGINE}'], cwd=ROOT, text=True))
        if LEDGER in files:
            previous = json.loads(subprocess.check_output(['git', 'show', f'{base}:{LEDGER}'], cwd=ROOT, text=True))
            check_growth(ledger, previous)
    engine = json.loads((ROOT / ENGINE).read_text())
    engine = check_engine(engine, previous_engine, args.write_ledger)
    if args.write_ledger:
        (ROOT / ENGINE).write_text(json.dumps(engine, indent=2, sort_keys=True) + '\n')
        (ROOT / LEDGER).write_text(json.dumps(ledger, indent=2, sort_keys=True) + '\n')
    print(f"Gate dependency ratchet: {ledger['ceiling']} upward item edges; zero additions")


if __name__ == '__main__':
    try:
        main()
    except (ValueError, KeyError, TypeError, IndexError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
