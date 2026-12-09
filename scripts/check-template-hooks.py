#!/usr/bin/env python3
"""Install or verify the repo hook links declared by the settings master."""
# trace:BUG-2014 | ai:codex
import argparse
import json
import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
# trace:BUG-2911 | ai:claude
CONTAINED_NOTE = (
    'a contained Claude seat cannot write .claude/settings*.json, .claude/hooks/, '
    '.mcp.json, aida-core/templates/settings.json or aida-core/templates/hooks/, '
    'because Claude Code runs them on the host; make this change in a '
    'non-contained lane (codex) or ask the operator'
)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sync', action='store_true')
    args = parser.parse_args()
    settings = json.loads((ROOT / 'aida-core/templates/settings.json').read_text())
    paths = sorted({
        path
        for entries in settings['hooks'].values()
        for entry in entries
        for hook in entry['hooks']
        for path in re.findall(r'\.claude/hooks/[\w-]+\.sh', hook.get('command', ''))
    })
    tracked = set(subprocess.check_output(
        ['git', 'ls-files', '-z', '--', '.claude/hooks'], cwd=ROOT,
    ).decode().split('\0'))
    errors = []
    for path in paths:
        target = ROOT / path
        master = ROOT / 'aida-core/templates/hooks' / target.name
        if args.sync:
            if not master.is_file():
                errors.append(f'MISSING: hook master {master.relative_to(ROOT)}')
                continue
            link = '../../aida-core/templates/hooks/' + target.name
            # trace:BUG-2911 | ai:claude: a correct link is never rewritten, and a
            # write a contained Claude seat is denied fails loudly, never silently.
            if target.is_symlink() and os.readlink(target) == link:
                print(f'OK: {path}')
                continue
            try:
                target.parent.mkdir(parents=True, exist_ok=True)
                target.unlink(missing_ok=True)
                target.symlink_to(link)
            except OSError as error:
                errors.append(f'DENIED: {path} ({error}): {CONTAINED_NOTE}')
                continue
            print(f'Linked: {path}')
        elif not target.is_file() or path not in tracked:
            errors.append(f'MISSING or UNTRACKED: {path}')
        # trace:BUG-2014 | ai:codex
        elif not target.is_symlink():
            errors.append(f'NOT A SYMLINK: {path}')
        elif target.resolve() != master.resolve():
            errors.append(f'WRONG MASTER: {path}')
        elif not os.access(target, os.X_OK):
            errors.append(f'NOT EXECUTABLE: {path}')
        else:
            print(f'OK: {path} (tracked link to executable master)')
    for error in errors:
        print(error)
    return bool(errors)


if __name__ == '__main__':
    raise SystemExit(main())
