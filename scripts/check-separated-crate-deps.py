#!/usr/bin/env python3
"""Check the written aida_core paths in each separated crate against its file ledger."""
# trace:TASK-4425 | ai:codex
# A listed path is not proved harmless. A type may have writing methods.
# Review the reason for each use. An entry covers the whole file, including
# future production code. Start test-only reasons with "test code only:".
# We see neither code produced by macros of other crates nor re-exports
# of aida-core through another workspace crate. No names are resolved.
# A crate outside this repository is not seen.
# A path is judged as it is written, never looked up: relative plain parts
# ending in .rs stay inside the crate's folder, whose .rs files are all read.
import argparse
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
GATES = {'gates', 'gate_ledger_read'}
SPEC = re.compile(r'(?<![\w-])[A-Z]+-[A-Z0-9-]*[0-9]+(?![\w-])')
spec = importlib.util.spec_from_file_location('exec_lexer', ROOT / 'scripts/check-exec-context.py')
lexer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lexer)


def module_path(relative):
    parts = relative.with_suffix('').parts
    return parts[:-1] if parts[-1] == 'mod' or parts == ('lib',) else parts


def inventory():
    modules, writers, gate_names = set(), set(), set()
    src = ROOT / 'aida-core/src'
    for file in src.rglob('*.rs'):
        prefix = module_path(file.relative_to(src))
        if prefix:
            modules.add('::'.join(prefix))
        source = file.read_text()
        if 'mod' not in source and not (prefix and prefix[0] in GATES):
            continue
        ts = lexer.tokens(source)
        scope, blocks = prefix, []
        for i, (token, name) in enumerate(zip(ts, ts[1:])):
            if token == '{':
                blocks.append(scope)
                if i >= 2 and ts[i - 2] == 'mod':
                    scope = (*scope, lexer.identifier_name(ts[i - 1]))
            elif token == '}' and blocks:
                scope = blocks.pop()
            if not lexer.is_ident(name):
                continue
            # Module names are kept without r#, as written paths are.
            # trace:TASK-4425 | ai:claude
            name = lexer.identifier_name(name)
            if token == 'mod':
                modules.add('::'.join((*scope, name)))
            if prefix and prefix[0] in GATES and token in {
                'fn', 'struct', 'enum', 'type', 'const', 'static', 'trait', 'union', 'mod',
            }:
                gate_names.add(name)

    for row in tomllib.loads((ROOT / 'scripts/store-writers.toml').read_text())['writer']:
        if not row['path'].startswith('aida-core/src/') or row.get('disposition') == 'read_only':
            continue
        item = re.sub(r'<[^<>]*>', '', row['item']).strip()
        if 'impl ' in item or 'trait ' in item:
            item = item.rsplit('::', 1)[0].split(' for ')[-1]
            item = re.sub(r'(impl|trait)\s+', '', item)
        prefix = module_path(Path(row['path']).relative_to('aida-core/src'))
        writers.add('::'.join((*prefix, item)))
    return modules, writers, gate_names


def sensitive(path, writers, gate_names):
    # A path of any length counts as a writer by its last segment, as a
    # one-segment item does: nothing is resolved, so too much is fine.
    # trace:TASK-4425 | ai:claude
    if any(w.split('::')[-1] == path.split('::')[-1] for w in writers):
        return True
    if '::' not in path:
        return path in gate_names
    return path.split('::')[0] in GATES


def require_source(value, location):
    # Judged as written, not looked up on disk. trace:TASK-4425 | ai:claude
    parts = value.split('/')
    if (not value.endswith('.rs') or value.startswith('/') or '\\' in value
            or any(part in ('', '.', '..') for part in parts)):
        raise ValueError(f'{location}: {value} refused. Use a relative .rs path of plain parts.')


def workspace():
    config = tomllib.loads((ROOT / 'Cargo.toml').read_text()).get('workspace', {})
    # Every tracked Cargo.toml, member or not: a path dependency need not be
    # in `members`. trace:TASK-4425 | ai:claude
    manifests = git('ls-files', '-z', '--', 'Cargo.toml', '**/Cargo.toml').split('\0')
    for name in sorted(filter(None, manifests)):
        member = (ROOT / name).parent
        crate = member.relative_to(ROOT).as_posix()
        if crate in NOT_SEPARATED:
            continue
        file = member / 'Cargo.toml'
        source = file.read_text()
        manifest = tomllib.loads(source)

        def location(name, value=None):
            key = re.escape(name)
            pattern = rf"""^\s*(?:\[\s*)?['"]?{key}['"]?\s*[.=\]]"""
            line = next((n for n, text in enumerate(source.splitlines(), 1)
                         if re.match(pattern, text) and (value is None or value in text)), 1)
            return f'{crate}/Cargo.toml:{line}'

        if crate in SEPARATED:
            build = manifest.get('package', {}).get('build')
            if isinstance(build, str):
                require_source(build, location('build', build))
            for key in ('lib', 'bin', 'test', 'bench', 'example'):
                targets = [manifest.get('lib', {})] if key == 'lib' else manifest.get(key, [])
                for target in targets:
                    if 'path' in target:
                        value = target['path']
                        require_source(value, location('path', value))

        for section in (manifest, *manifest.get('target', {}).values()):
            for key in ('dependencies', 'build-dependencies', 'dev-dependencies'):
                for name, dep in section.get(key, {}).items():
                    if isinstance(dep, dict) and dep.get('workspace'):
                        dep = config.get('dependencies', {}).get(name, {})
                    package = dep.get('package', name) if isinstance(dep, dict) else name
                    if package != 'aida-core':
                        continue
                    if crate not in SEPARATED:
                        raise ValueError(f'{location(name)}: add {crate} to SEPARATED or NOT_SEPARATED.')
                    if name != package:
                        raise ValueError(f'{location(name)}: renamed aida-core dependency {name}. Use aida-core directly.')


def leaves(ts, i, prefix=()):
    """Consume one written path or group, returning its leaves and next token."""
    if ts[i] == '{':
        i += 1
        paths = []
        while ts[i] not in ('}', ''):
            group, i = leaves(ts, i, prefix)
            paths.extend(group)
            if ts[i] == 'as':
                i += 2
            if ts[i] != ',':
                break
            i += 1
        if ts[i] != '}' or not paths:
            return [()], i
        return paths, i + 1
    if ts[i] == '*':
        return [(*prefix, '*')], i + 1
    if not lexer.is_ident(ts[i]):
        return [()], i
    if ts[i] != 'self':
        prefix = (*prefix, lexer.identifier_name(ts[i]))
    if ts[i + 1] == '::' and ts[i + 2] not in ('<', '('):
        return leaves(ts, i + 2, prefix)
    return [prefix], i + 1


def scan(modules):
    actual = defaultdict(list)
    for crate in sorted(SEPARATED):
        root = ROOT / crate
        # A link could lead a written path outside the folder.
        # trace:TASK-4425 | ai:claude
        for path in sorted(root.rglob('*')):
            if path.is_symlink():
                raise ValueError(f'{path.relative_to(ROOT).as_posix()}: symbolic link refused in a separated crate.')
        for file in sorted(root.rglob('*.rs')):
            name = file.relative_to(ROOT).as_posix()
            source = file.read_text()
            offsets = []
            try:
                ts = lexer.tokens(source, offsets=offsets) + ['', '', '', '', '']
            except lexer.RustLexError as error:
                raise ValueError(f'{name}:{error.lineno}: {error}') from error
            for i, token in enumerate(ts[:len(offsets)]):
                if token not in ('aida_core', 'include', '#'):
                    continue
                line = source.count('\n', 0, offsets[i]) + 1
                location = f'{name}:{line}'
                if token == 'include' and ts[i + 1] == '!':
                    raise ValueError(f'{location}: include! refused. Use a module in the crate instead.')
                if token == '#':
                    start = i + 2 if ts[i + 1] == '!' else i + 1
                    if ts[start:start + 2] == ['[', 'cfg_attr']:
                        # A conditional path is refused whatever it names.
                        # trace:TASK-4425 | ai:claude
                        depth, j = 0, start
                        while j < len(offsets):
                            depth += {'[': 1, ']': -1}.get(ts[j], 0)
                            if depth == 0:
                                break
                            if ts[j] == 'path' and ts[j + 1] == '=':
                                raise ValueError(f'{location}: path inside cfg_attr refused. '
                                                 'Use a plain #[path] to a .rs file inside the crate.')
                            j += 1
                        continue
                    if ts[start:start + 3] != ['[', 'path', '=']:
                        continue
                    literal = ts[start + 3]
                    if literal.startswith(('r"', 'r#')):
                        value = literal.split('"', 1)[1].rsplit('"', 1)[0]
                    else:
                        try:
                            value = json.loads(literal)
                        except ValueError as error:
                            raise ValueError(f'{location}: use a plain .rs path inside the crate.') from error
                    require_source(value, location)
                if token != 'aida_core':
                    continue
                paths = leaves(ts, i + 2)[0] if ts[i + 1] == '::' else [()]
                for parts in paths:
                    if not parts:
                        raise ValueError(f'{location}: bare aida_core refused. Name a specific item with aida_core::item.')
                    if parts[-1] == '*':
                        raise ValueError(f'{location}: glob refused. List each item explicitly.')
                    end = next((j + 1 for j, part in enumerate(parts) if part[0].isupper()), len(parts))
                    path = '::'.join(parts[:end])
                    if path in modules:
                        raise ValueError(f'{location}: module {path} refused. Name the items used in the module.')
                    actual[name, path].append(line)
    return actual


def git(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT, text=True).strip()


def read_ledger(text):
    def unique(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError('duplicate key in separated crate ledger')
        return obj

    data = json.loads(text, object_pairs_hook=unique)
    if not isinstance(data, dict) or set(data) != {'files'} or not isinstance(data['files'], dict):
        raise ValueError('invalid separated crate ledger')
    result = {}
    for file, entries in data['files'].items():
        if not isinstance(entries, dict) or not entries:
            raise ValueError(f'{file}: invalid ledger entries')
        for path, reason in entries.items():
            if not isinstance(reason, str) or not reason.strip():
                raise ValueError(f'{file} {path}: supply a reason')
            result[file, path] = reason
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', help='require branch justification for new writer and gate entries')
    parser.add_argument('--update', action='store_true', help='remove unused entries only')
    args = parser.parse_args()
    workspace()
    modules, writers, gate_names = inventory()
    actual = scan(modules)
    ledger = read_ledger((ROOT / LEDGER).read_text())
    old, subjects = {}, set()
    if args.base:
        base = git('rev-parse', '--verify', '--end-of-options', args.base + '^{commit}')
        if git('ls-tree', '--name-only', base, LEDGER):
            old = read_ledger(git('show', f'{base}:{LEDGER}'))
        subjects = set(SPEC.findall(git('log', '--no-merges', '--format=%s', f'{base}..HEAD')))

    errors, files = [], {}
    for file, path in sorted(ledger.keys() - actual.keys()):
        if not args.update:
            errors.append(f'ledger entry not used: {file} {path}; remove it')
    for (file, path), lines in actual.items():
        key = file, path
        reason = ledger.get(key)
        problem = None
        if reason is None:
            problem = 'missing ledger entry'
        elif sensitive(path, writers, gate_names):
            ids = set(SPEC.findall(reason))
            if not ids:
                problem = 'writer or gate reason requires a spec ID'
            elif args.base and key not in old and not ids.intersection(subjects):
                problem = 'new writer or gate entry requires a spec ID in branch commit subjects'
        if problem:
            errors.extend(f'{file}:{line}: {path}: {problem}' for line in lines)
        else:
            files.setdefault(file, {})[path] = reason
    if errors:
        raise ValueError('\n'.join(errors))
    if args.update and ledger.keys() - actual.keys():
        (ROOT / LEDGER).write_text(json.dumps({'files': files}, indent=2, sort_keys=True) + '\n')
    print(f'Separated crate dependencies: {len(actual)} entries across {len(files)} files')


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, KeyError, IndexError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
