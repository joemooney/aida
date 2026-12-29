"""Exercise the separated-crate ratchet against small, independent workspaces."""
# trace:TASK-4425 | ai:codex
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
CHECK = 'scripts/check-separated-crate-deps.py'
LEDGER = 'scripts/separated-crate-deps.json'
FILE = 'aida-tui/src/lib.rs'
OPEN = 'aida_core::db::cache::open'
CACHE = 'aida_core::db::cache::Cache'
CALL = f'fn read() {{ {OPEN}(); }}\n'


class SeparatedCrates(unittest.TestCase):
    def setUp(self):
        tree = tempfile.TemporaryDirectory()
        self.addCleanup(tree.cleanup)
        self.root = Path(tree.name)
        (self.root / 'scripts').mkdir()
        for path in (CHECK, 'scripts/check-exec-context.py'):
            shutil.copy(ROOT / path, self.root / path)
        self.write('Cargo.toml', '[workspace]\nmembers = ["aida-*"]\n')
        self.write('aida-core/Cargo.toml', '[package]\nname = "aida-core"\n')
        self.write('aida-tui/Cargo.toml', '[dependencies]\naida-core = { path = "../aida-core" }\n')
        self.write('scripts/store-writers.toml', """
            writer = [
                { path = "aida-core/src/db/cache.rs", item = "open" },
                { path = "aida-core/src/db/cache.rs", item = "impl Cache::save" },
                { path = "aida-core/src/db/cache.rs", item = "tests::test_writer" },
                { path = "aida-cli-lib/src/text.rs", item = "open" },
            ]
        """)
        self.write(FILE, '')
        self.ledger()

    def write(self, path, source):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(source)

    def ledger(self, count=0, reason='Existing reader (TASK-100)', target=OPEN):
        edges = {FILE: {target: {'count': count, 'reason': reason}}} if count else {}
        self.write(LEDGER, json.dumps({'edges': edges}))

    def check(self, *args, error=None, root=None):
        run = subprocess.run([sys.executable, CHECK, *args], cwd=root or self.root,
                             capture_output=True, text=True)
        output = run.stdout + run.stderr
        if error is None:
            self.assertEqual(run.returncode, 0, output)
        else:
            self.assertNotEqual(run.returncode, 0, output)
            self.assertIn(error, output)
        return output

    def git(self, *args):
        return subprocess.check_output(['git', '-c', 'user.name=Fixture',
                                        '-c', 'user.email=fixture@example.test',
                                        '-c', 'commit.gpgSign=false', *args],
                                       cwd=self.root, text=True).strip()

    def test_writer_function(self):
        self.write(FILE, '\n' + CALL)
        self.check(error=f'{FILE}:2: forbidden {OPEN}')

    def test_writer_type(self):
        self.write(FILE, f'fn read(cache: &{CACHE}) {{}}')
        self.check(error=f'{FILE}:1: forbidden {CACHE}')

    def test_renamed_group_import(self):
        self.write(FILE, 'use aida_core::{db::{cache::Cache as C}};\nfn read() { C::open(); }')
        self.ledger(1, target=CACHE)
        self.check(error=f'{FILE}:2: forbidden {CACHE} (1 -> 2)')

    def test_reexports_and_renames_across_modules(self):
        self.write(FILE, 'pub mod api;\nuse self::api::Reader as R;\nfn f() { R::open(); }\n'
                   'mod other { use super::api::*; fn f() { Reader::read(); } }')
        self.write('aida-tui/src/api.rs', 'pub use aida_core::db::{self as data};\n'
                   'pub use self::data::cache::Cache as Reader;\n'
                   'mod child { use super::Reader as Local; fn f() { Local::read(); } }')
        output = self.check(error=f'{FILE}:3: forbidden {CACHE}')
        self.assertIn(f'aida-tui/src/api.rs:3: forbidden {CACHE}', output)
        self.assertIn(f'{FILE}:2: forbidden {CACHE}', output)
        self.assertIn(f'{FILE}:4: forbidden {CACHE}', output)

    def test_core_exports(self):
        self.write('aida-core/src/lib.rs', 'pub use db::{Handle, open as start};\n'
                   'pub use crate::gates::decide as check;')
        self.write('aida-core/src/db/mod.rs', 'pub use cache::{Cache as Handle, open};')
        self.write(FILE, 'fn f() { aida_core::start(); aida_core::check(); }\n'
                   'fn g() { aida_core::db::cache::Cache::read(); }')
        output = self.check(error=f'{FILE}:1: forbidden {OPEN}')
        self.assertIn(f'{FILE}:1: forbidden aida_core::gates::decide', output)
        self.assertIn(f'{FILE}:2: forbidden aida_core::Handle', output)

    def test_glob(self):
        for source in ('use aida_core::db::*;', 'use aida_core::db as d;\nuse d::*;'):
            with self.subTest(source=source):
                self.write(FILE, '\n' + source)
                self.check(error=f'{FILE}:{source.count(chr(10)) + 2}: forbidden glob import aida_core::db::*')

    def test_gate_modules(self):
        for module in ('gates', 'gate_ledger_read'):
            with self.subTest(module=module):
                self.write(FILE, f'use aida_core::{module} as g;\nfn f() {{ g::read(); }}')
                self.check(error=f'{FILE}:2: forbidden aida_core::{module}::read')

    def test_readers_and_helpers(self):
        self.write(FILE, 'use aida_core::db::cache::{Reader, helper, test_writer};\n'
                   'fn f(r: Reader) { helper(); test_writer(); }')
        self.check()

    def test_same_name_harmless_function(self):
        self.write(FILE, 'fn f() { aida_core::text::open(); }')
        self.check()

    def test_cfg_test(self):
        self.write(FILE, '#[cfg(test)] mod tests { ' + CALL + '}\n'
                   '#[cfg(test)] #[allow(dead_code)] fn fixture() { ' + OPEN + '(); }\n'
                   'mod tests { ' + CALL + '}\n'
                   'const TEXT: &str = "' + OPEN + '"; // ' + OPEN)
        self.check()

    def test_count_above_ledger(self):
        self.write(FILE, CALL * 2)
        self.ledger(1)
        self.check(error=f'{FILE}:2: forbidden {OPEN} (1 -> 2)')
        before = (self.root / LEDGER).read_text()
        self.check('--update', error=f'{FILE}:2: forbidden {OPEN}')
        self.assertEqual((self.root / LEDGER).read_text(), before)

    def test_below_ledger(self):
        self.write(FILE, CALL)
        self.ledger(2)
        self.check(error=f'ledger is too large: {FILE} {OPEN} 2 -> 1; run {CHECK} --update')
        self.check('--update')
        entry = json.loads((self.root / LEDGER).read_text())['edges'][FILE][OPEN]
        self.assertEqual(entry, {'count': 1, 'reason': 'Existing reader (TASK-100)'})
        self.check()
        self.write(FILE, '')
        self.check('--update')
        self.assertEqual(json.loads((self.root / LEDGER).read_text()), {'edges': {}})

    def test_missing_spec(self):
        self.write(FILE, CALL)
        self.ledger(1, 'A reason without a spec')
        self.check(error='reason requires a spec ID')

    def test_duplicate_ledger_key(self):
        self.write(LEDGER, '{"edges": {}, "edges": {}}')
        self.check(error='duplicate key')

    def test_new_workspace_crate(self):
        self.write('aida-new/Cargo.toml', '[target."cfg(unix)".dependencies]\n'
                   'engine = { package = "aida-core", path = "../aida-core" }\n')
        self.check(error='aida-new depends on aida-core')

    def branch(self, count):
        self.write(FILE, CALL * count)
        self.ledger(count)
        self.git('init', '-q')
        self.git('add', '.')
        self.git('commit', '-qm', 'Existing reader (TASK-100)')
        base = self.git('rev-parse', 'HEAD')
        self.write(FILE, CALL * (count + 1))
        self.git('add', FILE)
        # The old ID is also in scope, so only the reason comparison can reject it.
        self.git('commit', '-qm', 'Add a reader (TASK-100 TASK-200)', '-m', 'Body only (TASK-300)')
        return base

    def test_raised_with_old_reason(self):
        base = self.branch(1)
        self.ledger(2)
        self.check('--base', base, error='growth requires a changed reason')

    def test_growth_requires_branch_subject(self):
        for count in (0, 1):
            with self.subTest(old=count):
                base = self.branch(count)
                self.ledger(count + 1, 'New reader (TASK-300)')
                self.check('--base', base, error='spec ID in branch commit subjects')
                self.ledger(count + 1, 'New reader (TASK-200)')
                self.check('--base', base)
                self.check('--base', 'HEAD', error='growth requires a changed reason')

    def test_real_tree(self):
        self.check(root=ROOT)


if __name__ == '__main__':
    unittest.main()
