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
MANIFEST = 'aida-tui/Cargo.toml'
WRITER = 'db::cache::open'
READER = 'db::cache_refresh::note'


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
        self.write(MANIFEST, '[dependencies]\naida-core = { path = "../aida-core" }\n')
        self.write('aida-core/src/db/cache.rs', 'pub mod declared;')
        self.write('aida-core/src/db/cache_refresh/mod.rs', '')
        self.write('aida-core/src/gates.rs', 'pub struct GateDef;')
        self.write('aida-core/src/gate_ledger_read.rs', 'pub fn read_pr() {}')
        self.write('scripts/store-writers.toml', """
            writer = [
                { path = "aida-core/src/db/cache.rs", item = "open" },
                { path = "aida-core/src/db/cache.rs", item = "impl Cache::save" },
                { path = "aida-core/src/db/traits.rs", item = "trait Backend::add" },
                { path = "aida-core/src/db/cache.rs", item = "peek", disposition = "read_only" },
                { path = "aida-cli-lib/src/text.rs", item = "peek" },
            ]
        """)
        self.write(FILE, '')
        self.ledger()
        self.git('init', '-q')  # the check reads the tracked manifests

    def write(self, path, source):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(source)

    def ledger(self, entries=None, file=FILE):
        self.write(LEDGER, json.dumps({'files': {file: entries} if entries else {}}))

    def check(self, *args, error=None, root=None):
        if root is None:
            self.git('add', '-A')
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

    def test_whole_lowercase_path(self):
        self.write(FILE, 'fn read() { aida_core::db::cache_refresh::note(); }')
        self.check(error=f'{FILE}:1: {READER}: missing ledger entry')
        self.ledger({READER: 'reads the note'})
        self.check()

    def test_root_item(self):
        self.write(FILE, 'use ::aida_core::Requirement;')
        self.check(error=f'{FILE}:1: Requirement: missing ledger entry')
        self.ledger({'Requirement': 'reads a spec'})
        self.check()

    def test_first_capital_segment(self):
        self.write(FILE, 'fn f() { aida_core::models::RequirementsStore::new(); }')
        self.check(error='models::RequirementsStore: missing ledger entry')
        self.ledger({'models::RequirementsStore': 'constructs a local store'})
        self.check()

    def test_nested_group(self):
        self.write(FILE, 'use aida_core::{a::B, c::{d as other, E}};')
        entries = {'a::B': 'first', 'c::d': 'second', 'c::E': 'third'}
        for path in entries:
            self.ledger({k: v for k, v in entries.items() if k != path})
            self.check(error=f'{FILE}:1: {path}: missing ledger entry')
        self.ledger(entries)
        self.check()

    def test_self_is_module_even_when_listed(self):
        self.write(FILE, 'use aida_core::{db::cache::{self as alias, peek}};')
        for entries in ({}, {'db::cache': 'alias', 'db::cache::peek': 'reads'}):
            self.ledger(entries)
            self.check(error=f'{FILE}:1: module db::cache refused')

    def test_bare_crate(self):
        for source in ('use aida_core;', 'extern crate aida_core;', 'let x = aida_core;'):
            with self.subTest(source=source):
                self.write(FILE, '\n' + source)
                self.check(error=f'{FILE}:2: bare aida_core refused')

    def test_bare_alias(self):
        self.write(FILE, 'use aida_core as x;')
        self.check(error=f'{FILE}:1: bare aida_core refused')

    def test_glob(self):
        for source in ('use aida_core::*;', 'use aida_core::{db::{cache::*}};'):
            self.write(FILE, source)
            self.check(error=f'{FILE}:1: glob refused')

    def test_module_last_segment(self):
        for path in ('db::cache', 'db::cache_refresh', 'db::cache::declared'):
            with self.subTest(path=path):
                self.write(FILE, f'use aida_core::{path} as output;')
                self.ledger({path: 'alias'})
                self.check(error=f'{FILE}:1: module {path} refused')

    def test_renamed_dependency(self):
        self.write(MANIFEST, '[dev-dependencies]\nx = { package = "aida-core", version = "1" }')
        self.check(error=f'{MANIFEST}:2: renamed aida-core dependency x')
        self.write('Cargo.toml', '[workspace]\nmembers = ["aida-*"]\n'
                   '[workspace.dependencies]\nx = { package = "aida-core", version = "1" }')
        self.write(MANIFEST, '[target."cfg(unix)".dependencies]\nx.workspace = true')
        self.check(error=f'{MANIFEST}:2: renamed aida-core dependency x')

    def test_new_workspace_crate(self):
        self.write('aida-extra/Cargo.toml', '[dependencies]\naida-core = "1"')
        self.check(error='add aida-extra to SEPARATED or NOT_SEPARATED')

    def test_include(self):
        self.write(FILE, 'const S: &str = include_str!("text");')
        self.check()
        self.write(FILE, 'include!("local.rs");')
        self.check(error=f'{FILE}:1: include! refused')

    def test_path_must_be_rust_inside_crate(self):
        self.write('aida-tui/src/hidden', 'use aida_core::Secret;')
        self.write('aida-core/src/other.rs', '')
        for value in ('hidden', '../../aida-core/src/other.rs', '/abs/x.rs', './x.rs',
                      'a/../x.rs', 'a//x.rs', 'a\\\\x.rs'):
            with self.subTest(value=value):
                self.write(FILE, f'#[path = r#"{value}"#] mod different;')
                self.check(error=f'{FILE}:1: {value} refused')

    # trace:TASK-4425 | ai:claude
    def test_path_is_judged_as_written(self):
        # Valid in an inline module, where the file is in another folder:
        # the text is judged, nothing is looked up.
        self.write(FILE, 'mod ui { #[path = "helper.rs"] mod helper; }')
        self.check()
        self.write('aida-tui/src/ui/helper.rs', 'use aida_core::Requirement;')
        self.check(error='aida-tui/src/ui/helper.rs:1: Requirement: missing ledger entry')

    # trace:TASK-4425 | ai:claude
    def test_symbolic_link_refused(self):
        (self.root / 'aida-tui/src/link.rs').symlink_to(self.root / 'aida-core/src/gates.rs')
        self.check(error='aida-tui/src/link.rs: symbolic link refused')

    # trace:TASK-4425 | ai:claude
    def test_raw_module_names(self):
        self.write('aida-core/src/db/cache.rs', 'pub mod r#type;')
        self.write(FILE, 'use aida_core::db::cache::r#type as t;')
        self.ledger({'db::cache::type': 'alias'})
        self.check(error=f'{FILE}:1: module db::cache::type refused')

    # trace:TASK-4425 | ai:claude
    def test_path_dependency_outside_members(self):
        self.write('tools/extra/Cargo.toml', '[dependencies]\naida-core = { path = "../../aida-core" }')
        self.check(error='add tools/extra to SEPARATED or NOT_SEPARATED')
        self.write('tools/extra/other-Cargo.toml', '[dependencies]\naida-core = "1"')
        (self.root / 'tools/extra/Cargo.toml').unlink()
        self.check()

    def test_path_module_with_different_name(self):
        self.write(FILE, '#[path = "actual.rs"] mod different;')
        other = 'aida-tui/src/actual.rs'
        self.write(other, 'use aida_core::Requirement;')
        self.check(error=f'{other}:1: Requirement: missing ledger entry')
        self.ledger({'Requirement': 'reads a spec'}, other)
        self.check()

    def test_declared_targets(self):
        self.write('aida-core/src/other.rs', '')
        self.write('aida-tui/custom.rs', '')
        for section in ('[lib]', '[[bin]]', '[[test]]', '[[bench]]', '[[example]]', '[package]'):
            key = 'build' if section == '[package]' else 'path'
            with self.subTest(section=section):
                self.write(MANIFEST, f'{section}\n{key} = "custom.rs"')
                self.check()
                self.write(MANIFEST, f'{section}\n{key} = "../aida-core/src/other.rs"')
                self.check(error=f'{MANIFEST}:2: ../aida-core/src/other.rs refused')

    def test_outside_src(self):
        for path in ('build.rs', 'tests/t.rs', 'benches/b.rs', 'examples/e.rs', 'custom.rs'):
            file = f'aida-tui/{path}'
            self.write(file, 'use aida_core::Requirement;')
            self.check(error=f'{file}:1: Requirement: missing ledger entry')
            self.write(file, '')

    def test_cfg_does_not_hide_uses(self):
        for source in ('fn f(#[cfg(test)] x: u8) { aida_core::run(); }',
                       '#[cfg(test)] fn f() { aida_core::run(); }',
                       '#[cfg(test)] mod tests { use aida_core::run; }'):
            self.write(FILE, source)
            self.ledger()
            self.check(error=f'{FILE}:1: run: missing ledger entry')
            self.ledger({'run': 'calls the helper'})
            self.check()

    def test_local_aliases(self):
        self.write(FILE, 'fn a() { use aida_core::first as x; x(); }\n'
                         'fn b() { use aida_core::second as x; x(); }')
        self.ledger({'first': 'runs first'})
        self.check(error=f'{FILE}:2: second: missing ledger entry')
        self.ledger({'first': 'runs first', 'second': 'runs second'})
        self.check()

    def test_comments_and_strings(self):
        self.write(FILE, '/* aida_core::gates */ // aida_core::gates\n'
                         'let s = r#"aida_core::gates"#; let t = "aida_core::gates";')
        self.check()

    def test_unused_entry(self):
        self.write(FILE, 'use aida_core::read;')
        self.ledger({'read': 'reads', 'unused': 'stale'})
        self.check(error=f'ledger entry not used: {FILE} unused; remove it')
        self.check('--update')
        self.assertEqual(json.loads((self.root / LEDGER).read_text()),
                         {'files': {FILE: {'read': 'reads'}}})
        self.write(FILE, 'use aida_core::new;')
        self.check('--update', error='new: missing ledger entry')
        self.assertEqual(json.loads((self.root / LEDGER).read_text()),
                         {'files': {FILE: {'read': 'reads'}}})

    def test_writer_requires_spec(self):
        self.write(FILE, f'use aida_core::{WRITER};')
        self.ledger({WRITER: 'opens cache'})
        self.check(error=f'{FILE}:1: {WRITER}: writer or gate reason requires a spec ID')
        self.ledger({WRITER: 'opens cache for TASK-100'})
        self.check()

    def test_sensitive_paths(self):
        for path in ('db::cache::Cache', 'db::traits::Backend', 'Cache', 'Backend', 'open',
                     'gates::GateDef', 'gate_ledger_read::read_pr', 'GateDef', 'read_pr'):
            with self.subTest(path=path):
                self.write(FILE, f'use aida_core::{path};')
                self.ledger({path: 'no ID'})
                self.check(error='requires a spec ID')
                self.ledger({path: 'uses this item for TASK-100'})
                self.check()

    def test_read_only_rows_make_no_writer(self):
        self.write(FILE, 'use aida_core::{db::cache::peek, peek};')
        self.ledger({'db::cache::peek': 'reads cache', 'peek': 'reads a value'})
        self.check()

    # trace:TASK-4425 | ai:claude
    def test_writer_counts_by_last_segment(self):
        for path in ('db::CachedCache', 'other::open', 'db::Cache', 'x::y::Backend'):
            with self.subTest(path=path):
                self.write(FILE, f'use aida_core::{path};')
                self.ledger({path: 'no ID'})
                if path == 'db::CachedCache':  # only CONTAINS a writer's name: a reader
                    self.check()
                    continue
                self.check(error=f'{FILE}:1: {path}: writer or gate reason requires a spec ID')
                self.ledger({path: 'uses it for TASK-100'})
                self.check()

    # trace:TASK-4425 | ai:claude
    def test_cfg_attr_path_refused(self):
        self.write('aida-tui/src/actual.rs', '')
        for source in ('#[cfg_attr(unix, path = "../../aida-core/src/gates.rs")] mod g;',
                       '#[cfg_attr(unix, path = "actual.rs")] mod g;',
                       '#[cfg_attr(unix, cfg_attr(test, path = "actual.rs"))] mod g;',
                       '#![cfg_attr(unix, path = "actual.rs")]'):
            with self.subTest(source=source):
                self.write(FILE, source)
                self.check(error=f'{FILE}:1: path inside cfg_attr refused')
        self.write(FILE, '#[cfg_attr(test, derive(Debug))] struct S;')
        self.check()

    def test_growth_requires_branch_subject(self):
        self.git('init', '-q')
        self.git('add', '.')
        self.git('commit', '-qm', 'base')
        base = self.git('rev-parse', 'HEAD')
        self.git('commit', '--allow-empty', '-qm', 'Add a reader and a writer (TASK-100)')
        self.write(FILE, f'use aida_core::{{{WRITER}, {READER}}};')
        self.ledger({WRITER: 'opens cache for TASK-200', READER: 'reads the note'})
        self.check('--base', base, error='requires a spec ID in branch commit subjects')
        self.ledger({WRITER: 'opens cache for TASK-100', READER: 'reads the note'})
        self.check('--base', base)

    def test_duplicate_ledger_key(self):
        self.write(LEDGER, '{"files": {}, "files": {}}')
        self.check(error='duplicate key')

    def test_real_tree(self):
        self.check(root=ROOT)


if __name__ == '__main__':
    unittest.main()
