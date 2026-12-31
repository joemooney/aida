"""Gate command-layer dependency ratchet regression fixtures."""
# trace:TASK-3785 | ai:codex
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('gate_ratchet', ROOT / 'scripts/check-gate-dependencies.py')
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


def ledger(edges):
    return {'version': 1, 'owner': 'TASK-3785', 'ceiling': sum(map(len, edges.values())), 'edges': edges}


class GateDependencies(unittest.TestCase):
    # trace:TASK-4400 | ai:codex
    def test_mixed_raw_alias_spellings_and_legacy_items(self):
        for alias, reference in [('r#union', 'union'), ('union', 'r#union')]:
            with self.subTest(alias=alias, reference=reference):
                source = (f'use crate::session as {alias}; '
                          f'fn f() {{ {reference}::launch(); {reference}::r#type(); }}')
                self.assertEqual(gate.edges(source), {'crate::session::launch', 'crate::session::type'})

    def test_aliases_grouped_imports_references_and_deduplication(self):
        source = '''
        use crate::{pr_cmd::{self as pr, ship as send}, session as sess};
        use sess::launch as start;
        fn a() { pr::ship(); send(); start(); sess::launch(); }
        fn b() { let callback = crate::pr_cmd::ship; }
        '''
        self.assertEqual(gate.edges(source), {'crate::pr_cmd::ship', 'crate::session::launch'})

    def test_literals_comments_and_other_layers_are_ignored(self):
        self.assertEqual(gate.edges('''
        // crate::session::fake();
        /* outer /* crate::pr_cmd::fake */ comment */
        const S: &str = r###"crate::merge_hold::fake()"###;
        fn a() { crate::gate::ship::check(); crate::forge::read(); }
        '''), set())

    # trace:BUG-2567 | ai:codex
    def test_current_crate_alias_references_and_imports(self):
        for source in (
                'extern crate self as root; root::session::new_item();',
                'extern crate self as root; use root::session::new_item;',
                'use root::session::new_item as make; extern crate self as root; make();',
                'extern crate self as r#root; use root::{session as sess}; sess::new_item();'):
            with self.subTest(source=source):
                self.assertEqual(gate.edges(source), {'crate::session::new_item'})

    def test_current_crate_alias_globs_refuse(self):
        for imported in ('root::*', 'root::session::*'):
            with self.subTest(imported=imported), self.assertRaisesRegex(
                    ValueError, 'glob import is forbidden'):
                gate.edges(f'extern crate self as root; use {imported};')

    def test_ancestor_paths_raw_identifiers_types_and_macros(self):
        self.assertEqual(gate.edges('''
        use super::super::pr_cmd as pr;
        fn a(x: crate::auto_complete::PhaseFailure) {
            pr::r#ship(); crate::pr_train::mark!();
            super::super::session::launch();
        }
        '''), {'crate::pr_cmd::ship', 'crate::auto_complete::PhaseFailure',
               'crate::pr_train::mark', 'crate::session::launch'})

    def test_tests_are_counted_but_enum_variants_are_one_item(self):
        self.assertEqual(gate.edges('''
        #[cfg(test)] mod tests { fn a() {
            crate::pr_ship::ShipStep::Merge; crate::pr_ship::ShipStep::Push;
        }}
        '''), {'crate::pr_ship::ShipStep'})

    def test_unresolved_ancestor_module_aliases_refuse(self):
        # trace:TASK-3785 | ai:codex
        for imported in ('super::super as root',
                         'super::super::{self as root}',
                         'super::{super::{self as root}}',
                         'super::{self as root}'):
            with self.subTest(imported=imported), self.assertRaisesRegex(
                    ValueError, 'unresolved ancestor-module path'):
                gate.edges(f'use {imported}; fn f() {{ root::session::new_item(); }}')

    def test_ancestor_visibility_is_not_an_import_binding(self):
        self.assertEqual(gate.edges('pub(super) fn f() {}'), set())

    def test_globs_cannot_hide_items(self):
        for source in ('use crate::*;', 'use crate::session::*;',
                       'use crate::pr_cmd as p; use p::*;'):
            with self.subTest(source=source), self.assertRaises(ValueError):
                gate.edges(source)

    def test_growth_refuses_raised_ceiling_and_replacement(self):
        old = ledger({'a.rs': ['crate::pr_cmd::a', 'crate::pr_cmd::b']})
        gate.check_growth(ledger({'b.rs': ['crate::pr_cmd::a']}), old)
        for new in (ledger({'a.rs': ['crate::pr_cmd::a', 'crate::pr_cmd::b', 'crate::pr_cmd::c']}),
                    ledger({'a.rs': ['crate::session::c']})):
            with self.assertRaises(ValueError):
                gate.check_growth(new, old)
        bad = ledger({'a.rs': ['crate::pr_cmd::a']})
        bad['ceiling'] += 1
        with self.assertRaises(ValueError):
            gate.validate(bad)

    def test_new_unstaged_gate_files_are_scanned(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / 'aida-cli-lib/src/gate/new.rs'
            path.parent.mkdir(parents=True)
            path.write_text('fn a() { crate::session::launch(); }')
            self.assertEqual(gate.scan(root), {str(path.relative_to(root)): ['crate::session::launch']})

    def test_base_bootstrap_shrink_and_growth(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def git(*args):
                return subprocess.check_output(['git', '-c', 'maintenance.auto=false', '-c', 'gc.auto=0', *args], cwd=root)
            git('init', '-q')
            path = root / 'aida-cli-lib/src/gate/new.rs'
            path.parent.mkdir(parents=True)
            path.write_text('fn a() { crate::session::launch(); }')
            (root / 'scripts').mkdir()
            (root / gate.ENGINE).write_text(json.dumps(engine_ledger({})))
            git('add', '.')
            git('-c', 'user.name=fixture', '-c', 'user.email=fixture@example.com', 'commit', '-qm', 'base')
            def run(base='HEAD'):
                with mock.patch.object(gate, 'ROOT', root), mock.patch.object(gate, 'scan', lambda: gate.scan_original(root)), mock.patch('sys.argv', ['ratchet', '--write-ledger', '--base', base]):
                    gate.main()
            with mock.patch.object(gate, 'scan_original', gate.scan, create=True):
                run()  # Initial introduction, no ledger in base.
                git('add', '.')
                git('-c', 'user.name=fixture', '-c', 'user.email=fixture@example.com', 'commit', '-qm', 'ledger')
                saved = (root / gate.LEDGER).read_text()
                # trace:BUG-2567 | ai:codex
                # Both spellings must fail the exact ledger check and must
                # not let --write-ledger introduce an item relative to base.
                for reference in ('root::session::new_item();',
                                  'use root::session::new_item;'):
                    path.write_text('fn a() { crate::session::launch(); }\n'
                                    f'extern crate self as root; {reference}')
                    for write in (False, True):
                        args = ['ratchet', '--base', 'HEAD'] + (['--write-ledger'] if write else [])
                        message = 'ceiling may only decrease' if write else 'ledger mismatch'
                        with self.subTest(reference=reference, write=write), \
                                mock.patch.object(gate, 'ROOT', root), \
                                mock.patch.object(gate, 'scan', lambda: gate.scan_original(root)), \
                                mock.patch('sys.argv', args), \
                                self.assertRaisesRegex(ValueError, message):
                            gate.main()
                        self.assertEqual((root / gate.LEDGER).read_text(), saved)
                # An alias added to an existing file must refuse with the old
                # ledger, including --base checks and attempted ledger writes.
                for imported in ('super::super as root',
                                 'super::super::{self as root}',
                                 'super::{super::{self as root}}'):
                    path.write_text('fn a() { crate::session::launch(); }\n'
                                    f'use {imported}; fn f() {{ root::session::new_item(); }}')
                    for write in (False, True):
                        args = ['ratchet', '--base', 'HEAD'] + (['--write-ledger'] if write else [])
                        with self.subTest(imported=imported, write=write), \
                                mock.patch.object(gate, 'ROOT', root), \
                                mock.patch.object(gate, 'scan', lambda: gate.scan_original(root)), \
                                mock.patch('sys.argv', args), \
                                self.assertRaisesRegex(ValueError, 'unresolved ancestor-module path'):
                            gate.main()
                        self.assertEqual((root / gate.LEDGER).read_text(), saved)
                path.write_text('fn a() { crate::session::launch(); crate::session::extra(); }')
                with self.assertRaises(ValueError):
                    run()
                self.assertEqual((root / gate.LEDGER).read_text(), saved)
                path.write_text('fn a() {}')
                run()
                self.assertEqual(json.loads((root / gate.LEDGER).read_text())['ceiling'], 0)
                with self.assertRaises(subprocess.CalledProcessError):
                    run('missing-ref')


# trace:STORY-4656 | ai:codex
def engine_ledger(exceptions):
    return {'version': 1, 'owner': 'STORY-4656', 'files': sorted(exceptions),
            'exceptions': exceptions, 'ceiling': sum(map(len, exceptions.values()))}


class EngineFiles(unittest.TestCase):
    file = 'aida-cli-lib/src/answer.rs'
    other = 'aida-cli-lib/src/other.rs'

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.path = self.root / self.file
        self.path.parent.mkdir(parents=True)
        self.path.write_text('fn answer() {}')
        patch = mock.patch.object(gate, 'ROOT', self.root)
        patch.start()
        self.addCleanup(patch.stop)

    def test_engine_refusals(self):
        for name in ('println', 'eprintln', 'print', 'eprint', 'dbg'):
            with self.subTest(name=name):
                self.assertEqual(gate.engine_sites(f'fn f() {{ {name}!("x"); }}', set()),
                                 {name + '!': 1})
        for path in ('std::io::stdout', 'std::io::stderr', 'std::io::stdin',
                     'std::process::exit', 'std::env::var', 'std::env::var_os',
                     'std::env::vars',
                     'crate::mail_key', 'crate::a::item', 'clap::Parser', 'colored::Colorize'):
            with self.subTest(path=path):
                self.path.write_text(f'fn f() {{\n    use {path};\n}}')
                with self.assertRaisesRegex(ValueError, f'{self.file}:2:.*{path}.*let the command print'):
                    gate.check_engine(engine_ledger({self.file: []}), None, False)
        for path in ('crate::glyph', 'crate::glyphs'):
            self.path.write_text(f'fn f() {{\n    use {path};\n}}')
            with self.assertRaisesRegex(ValueError, f'line 2: forbidden engine path {path}'):
                gate.check_engine(engine_ledger({self.file: []}), None, False)
        with self.assertRaisesRegex(ValueError, 'write crate::module::item'):
            gate.engine_sites('use crate::a::*;', {'a'})

    def test_engine_alias(self):
        source = 'use crate::a as b;\nfn f() { b::f(); }'
        self.assertEqual(gate.engine_sites(source, set()), {'crate::a::f': 2})
        self.assertEqual(gate.engine_sites(source, {'a'}), {})
        self.assertEqual(gate.engine_sites('use std::env as e; e::vars();', set()),
                         {'std::env::vars': 1})
        self.assertEqual(gate.engine_sites('use std::println as say; say!("x");', set()),
                         {'println!': 1})

    def test_engine_grouped_multiline(self):
        source = '''use crate::{
            a::{f, g as h},
            mail_key,
        };
        use std::io::{stdin, stdout};
        use colored::{Colorize as Color};
        '''
        self.assertEqual(gate.engine_sites(source, set()), {
            'crate::a::f': 1, 'crate::a::g': 1, 'crate::mail_key': 1,
            'std::io::stdin': 5, 'std::io::stdout': 5, 'colored::Colorize': 6})

    def test_engine_program_only(self):
        source = '''
        // println!(); use clap::Parser; crate::a::f();
        const S: &str = "println!(); use clap::Parser; crate::a::f();";
        #[cfg(test)] mod test {
            use clap::Parser;
            fn f() { println!(); crate::a::f(); }
        }
        fn write(out: &mut impl std::io::Write) {
            writeln!(out, "ok");
            crate::other::f();
            aida_core::mailbox::read();
        }
        #[cfg(test)] mod more { fn f() { dbg!(1); } }
        '''
        self.assertEqual(gate.engine_sites(source, {'other'}), {})
        self.assertEqual(gate.engine_sites(source + 'print!("x");', {'other'}),
                         {'print!': source.count('\n') + 1})

    def test_engine_removal(self):
        old = engine_ledger({self.file: []})
        with self.assertRaisesRegex(ValueError, 'removed from list'):
            gate.check_engine(engine_ledger({}), old, False)
        self.path.unlink()
        gate.check_engine(engine_ledger({}), old, False)

    def test_engine_ceiling(self):
        old = engine_ledger({self.file: []})
        self.path.write_text('crate::a::f();')
        new = engine_ledger({self.file: ['crate::a::f']})
        with self.assertRaisesRegex(ValueError, 'engine ceiling'):
            gate.check_engine(new, old, False)
        with self.assertRaisesRegex(ValueError, 'crate::a::f'):
            gate.check_engine(old, old, True)
        with self.assertRaisesRegex(ValueError, 'engine ceiling'):
            gate.validate_engine(dict(new, ceiling=2))

    def test_engine_unused_exception(self):
        old = engine_ledger({self.file: ['crate::mail_key']})
        with self.assertRaisesRegex(ValueError, 'unused'):
            gate.check_engine(old, old, False)
        self.assertEqual(gate.check_engine(old, old, True), engine_ledger({self.file: []}))
        self.path.write_text('crate::a::f();')
        replacement = engine_ledger({self.file: ['crate::a::f']})
        with self.assertRaisesRegex(ValueError, 'new engine exception'):
            gate.check_engine(replacement, old, False)

    def test_engine_new_file(self):
        old = engine_ledger({self.file: []})
        (self.root / self.other).write_text('crate::a::f(); crate::mail_key();')
        new = engine_ledger({self.file: [], self.other: ['crate::a::f', 'crate::mail_key']})
        self.assertEqual(gate.check_engine(new, old, False), new)
        self.path.write_text('crate::a::g();')
        (self.root / self.other).write_text('crate::a::f();')
        swapped = engine_ledger({self.file: ['crate::a::g'], self.other: ['crate::a::f']})
        with self.assertRaisesRegex(ValueError, 'engine ceiling'):
            gate.check_engine(swapped, old, False)

    def test_engine_invalid_ledger(self):
        data = engine_ledger({self.file: []})
        for change in (dict(owner='other'), dict(version=True), dict(files=[self.file] * 2),
                       dict(files=[]), dict(exceptions={self.file: ['crate::a', 'crate::a']}),
                       dict(exceptions={self.file: ['crate::glyph']}, ceiling=1),
                       dict(exceptions={self.file: ['println!']}, ceiling=1),
                       engine_ledger({'aida-cli-lib/src/answer_tests.rs': []})):
            with self.subTest(change=change), self.assertRaises(ValueError):
                gate.validate_engine(dict(data, **change))

    def test_engine_real_tree(self):
        data = json.loads((ROOT / gate.ENGINE).read_text())
        with mock.patch.object(gate, 'ROOT', ROOT):
            self.assertEqual(gate.check_engine(data, data, False), data)

    def engine_fixture(self):
        scripts = self.root / 'scripts'
        scripts.mkdir()
        for name in ('check-gate-dependencies.py', 'check-exec-context.py'):
            (scripts / name).write_bytes((ROOT / 'scripts' / name).read_bytes())
        (self.root / gate.LEDGER).write_text(json.dumps(ledger({})))
        (self.root / gate.ENGINE).write_text(json.dumps(engine_ledger({self.file: []})))
        (self.path.parent / 'gate').mkdir()
        (self.path.parent / 'gate/new.rs').write_text('fn f() {}')

        def git(*args):
            subprocess.run(['git', '-c', 'maintenance.auto=false', '-c', 'gc.auto=0',
                            '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
                            *args], cwd=self.root, check=True)

        git('init', '-q')
        git('add', '.')
        git('commit', '-qm', 'base')

    def engine_run(self, *args):
        return subprocess.run([sys.executable, 'scripts/check-gate-dependencies.py', *args],
                              cwd=self.root, capture_output=True, text=True, timeout=5)

    def test_engine_ci_entry_point(self):
        self.engine_fixture()

        self.path.write_text('fn answer() {\n    println!("x");\n}')
        refused = self.engine_run('--base', 'HEAD')
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn(f'{self.file}:2: engine uses println!', refused.stderr)
        self.path.write_text('fn answer() {}')
        clean = self.engine_run('--base', 'HEAD')
        self.assertEqual(clean.returncode, 0, clean.stderr)
        (self.root / gate.ENGINE).write_text(json.dumps(engine_ledger({self.file: ['crate::mail_key']})))
        (self.root / gate.LEDGER).write_text(json.dumps(ledger({'old.rs': ['crate::session::launch']})))
        updated = subprocess.run([sys.executable, 'scripts/check-gate-dependencies.py',
                                  '--write-ledger', '--base', 'HEAD'], cwd=self.root,
                                 capture_output=True, text=True)
        self.assertEqual(updated.returncode, 0, updated.stderr)
        for name in (gate.ENGINE, gate.LEDGER):
            self.assertEqual(json.loads((self.root / name).read_text())['ceiling'], 0)

    def test_engine_base_comparison(self):
        self.engine_fixture()
        self.path.write_text('fn answer() { crate::mail_key("x"); }')
        for entries, message in (
                ({self.file: ['crate::mail_key']}, 'engine ceiling'),
                ({}, 'existing engine file removed from list')):
            with self.subTest(message=message):
                (self.root / gate.ENGINE).write_text(json.dumps(engine_ledger(entries)))
                current = self.engine_run()
                self.assertEqual(current.returncode, 0, current.stderr)
                compared = self.engine_run('--base', 'HEAD')
                self.assertNotEqual(compared.returncode, 0)
                self.assertIn(message, compared.stderr)

    def test_engine_super(self):
        for source in (
                'fn f() { super::mailbox_root::mail_key("x"); }',
                'use super::mailbox_root as root; fn f() { root::mail_key("x"); }',
                'use super::mailbox_root::mail_key as key; fn f() { key("x"); }'):
            with self.subTest(source=source):
                self.assertEqual(gate.engine_sites(source, set()), {'crate::mailbox_root::mail_key': 1})
        with self.assertRaisesRegex(ValueError, 'write crate::module::item'):
            gate.engine_sites('mod nested { fn f() { super::mail_key("x"); } }', set())

    def test_engine_globs(self):
        for path in ('std::process', 'std::io', 'std::env', 'clap', 'colored', 'crate', 'super'):
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, 'write crate::module::item'):
                gate.engine_sites(f'use {path}::*;', set())
        with self.assertRaisesRegex(ValueError, 'write crate::module::item'):
            gate.engine_sites('use std::process as p; use p::{self, *};', set())
        self.assertEqual(gate.engine_sites('#[cfg(test)] mod tests { use super::*; }', set()), {})

    def test_engine_extern_and_renames(self):
        for declaration in ('extern crate std;', 'extern crate std as s;', 'extern crate self as c;',
                            'pub extern crate other;', 'use std as s;', 'use crate as c;'):
            with self.subTest(declaration=declaration):
                with self.assertRaisesRegex(ValueError, 'write crate::module::item'):
                    gate.engine_sites(declaration, set())

    def test_engine_std(self):
        self.engine_fixture()
        for path in ('std::env::vars_os', 'std::env::args', 'std::env::args_os',
                     'std::env::current_dir', 'std::process::abort', 'std::process::id'):
            with self.subTest(path=path):
                self.path.write_text(f'fn answer() {{ let _ = {path}(); }}')
                refused = self.engine_run()
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn(f'engine uses {path}', refused.stderr)
        self.path.write_text('use std::env::args_os as args; fn answer() { args(); }')
        (self.root / gate.ENGINE).write_text(json.dumps(engine_ledger({self.file: ['std::env::args_os']})))
        allowed = self.engine_run()
        self.assertEqual(allowed.returncode, 0, allowed.stderr)
        for path in ('std::process::id', 'std::io::stdout', 'std::env', 'std::env::args::next'):
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, 'invalid engine exception'):
                gate.validate_engine(engine_ledger({self.file: [path]}))

    def test_engine_arguments(self):
        self.engine_fixture()
        (self.path.parent / 'cli.rs').write_text('pub struct Options;')
        (self.path.parent / 'mailbox_cmd_args.rs').write_text('pub enum MailboxCommand { Send }')
        for path in ('crate::cli::MailboxCommand', 'crate::MailboxCommand',
                     'crate::mailbox_cmd::MailboxCommand', 'crate::Options',
                     'crate::cli::parse', 'crate::mailbox_cmd_args::parse',
                     'crate::mailbox_cmd::run'):
            with self.subTest(path=path):
                self.path.write_text(f'use {path};')
                (self.root / gate.ENGINE).write_text(json.dumps(engine_ledger({self.file: [path]})))
                refused = self.engine_run()
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn(f'invalid engine exception: {path}', refused.stderr)
        self.path.write_text('fn answer(_: crate::other::nested::Options) {}')
        (self.root / gate.ENGINE).write_text(json.dumps(engine_ledger({self.file: ['crate::other::nested']})))
        refused = self.engine_run()
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('forbidden engine path crate::other::nested::Options', refused.stderr)

    def test_engine_local_names(self):
        types = {'Command', 'Options'}
        for source in ('fn a() { let list_args = 1; b(list_args); }',
                       'fn a(cli: u8) { b(cli); }',
                       'fn a(x: X) { b(x.next_cmd); let n = X { next_cmd: 1 }; }',
                       'enum Command { Go } fn a() -> Command { Command::Go }'):
            with self.subTest(source=source):
                self.assertEqual(gate.engine_sites(source, set(), types), {})
        for source in ('use crate::cli::Options;', 'use crate::Options as O; fn a(_: O) {}',
                       'use super::mailbox_cmd::X;', 'use super::mailbox_cmd as m; fn a() { m::run(); }',
                       'fn a(_: crate::other::nested::Options) {}'):
            with self.subTest(source=source), self.assertRaisesRegex(
                    ValueError, 'line 1: forbidden engine path crate::'):
                gate.engine_sites(source, {'other', 'Options', 'mailbox_cmd'}, types)

    def test_engine_glyph_render(self):
        path = 'crate::glyph_render::glyph'
        self.path.write_text(f'use {path};')
        with self.assertRaisesRegex(ValueError, 'invalid engine exception'):
            gate.check_engine(engine_ledger({self.file: [path]}), None, False)
        with self.assertRaisesRegex(ValueError, 'forbidden engine path'):
            gate.engine_sites('use crate::glyph_render as renderer;', {'glyph_render'})

    def test_engine_cfg(self):
        for condition in ('test', 'all(test, unix)', 'all(unix, test)'):
            for item in ('mod tests { #[test] fn check() { println!("ok"); } }',
                         'fn f() { println!("x"); }',
                         'use crate::mailbox_view::{OwnMail, ReadState};',
                         'impl A { fn f() { dbg!(1); } }',
                         'const N: usize = { let n = 1; crate::count(n) };',
                         'static S: usize = crate::COUNT;'):
                with self.subTest(condition=condition, item=item):
                    source = f'#[cfg({condition})] {item}\nfn f() {{ print!("x"); }}'
                    self.assertEqual(gate.engine_sites(source, set()), {'print!': 2})
        for condition in ('any(test, unix)', 'not(test)', 'all(unix, any(test, windows))'):
            with self.subTest(condition=condition):
                source = f'#[cfg({condition})] mod tests {{ fn f() {{ println!("x"); }} }}'
                self.assertEqual(gate.engine_sites(source, set()), {'println!': 1})
