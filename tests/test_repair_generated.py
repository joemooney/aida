"""Real Git fixtures for the host-embedded regeneration driver.
trace:STORY-2710 | ai:codex
"""
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

DRIVER = Path(__file__).resolve().parents[1] / 'scripts/repair-generated.py'
spec = importlib.util.spec_from_file_location('repair_generated', DRIVER)
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)


class RepairGenerationTests(unittest.TestCase):
    def fixture(self, root, extra=''):
        def git(*args, check=True):
            return subprocess.run(('git', *args), cwd=root, check=check, capture_output=True, text=True)
        git('init', '-q', '-b', 'main')
        git('config', 'user.name', 'Test')
        git('config', 'user.email', 'test@example.invalid')
        (root / 'scripts').mkdir()
        (root / 'scripts/exec-context-legacy.json').write_text('base\n')
        (root / 'source.rs').write_text('base\n')
        (root / 'scripts/check-exec-context.py').write_text(
            'from pathlib import Path\nimport sys\n'
            'if "--write-ledger" in sys.argv:\n'
            '    Path("scripts/exec-context-legacy.json").write_text("regenerated\\n")\n' + extra)
        git('add', '.')
        git('commit', '-qm', 'base')
        git('checkout', '-qb', 'pr')
        (root / 'scripts/exec-context-legacy.json').write_text('pr\n')
        git('commit', '-qam', 'pr')
        git('checkout', 'main')
        (root / 'scripts/exec-context-legacy.json').write_text('main\n')
        git('commit', '-qam', 'main')
        base = git('rev-parse', 'HEAD').stdout.strip()
        git('checkout', 'pr')
        self.assertEqual(git('merge', '--no-edit', 'main', check=False).returncode, 1)
        return git, base

    def run_driver(self, root, base, phase, env=None):
        return subprocess.run(('python3', str(DRIVER), base, phase), cwd=root,
                              capture_output=True, text=True, env=env)

    # trace:TASK-3803 | ai:codex
    def test_cli_help_golden_regenerates_alongside_ledger(self):
        path = 'aida-cli-lib/src/tests/golden/cli_help_snapshot.txt'
        entries = [products for name, products, _, _ in driver.REGISTRY if name == 'cli-help']
        self.assertEqual(entries, [(path,)])
        self.assertTrue(driver.registered(path, '100644'))
        self.assertFalse(driver.registered(path, '120000'))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'repo'
            root.mkdir()
            git, _ = self.fixture(root)
            git('merge', '--abort')
            git('checkout', 'main')
            golden = root / path
            golden.parent.mkdir(parents=True)
            golden.write_text('rendered help\n')
            ledger = root / 'scripts/exec-context-legacy.json'
            ledger.write_text('regenerated\n')
            git('add', '.')
            git('commit', '-qm', 'clean generated outputs')

            # Model the cargo invocation without rebuilding Rust in the Git fixture.
            cargo = root.parent / 'cargo'
            cargo.write_text(
                '#!/usr/bin/env python3\n'
                'import os, sys\n'
                'from pathlib import Path\n'
                'assert os.environ["AIDA_UPDATE_SNAPSHOTS"] == "1"\n'
                'assert sys.argv[1:] == ["test", "--locked", "--profile", "agent", "-p", '
                '"aida-cli-lib", "--lib", "--", "--exact", '
                '"command_registry::story_1728_command_registry_tests::help_surface_matches_golden_snapshot"]\n'
                f'Path({path!r}).write_text("rendered help\\n")\n')
            cargo.chmod(0o755)
            env = {'PATH': f'{cargo.parent}{os.pathsep}{os.defpath}'}
            result = self.run_driver(root, 'HEAD', 'generate', env)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(git('status', '--porcelain').stdout, '')

            golden.unlink()
            golden.symlink_to(ledger)
            result = self.run_driver(root, 'HEAD', 'generate', env)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('CLI help golden must be a regular file', result.stderr)
            self.assertTrue(golden.is_symlink())
            self.assertEqual(ledger.read_text(), 'regenerated\n')
            git('restore', '--', path)

            git('checkout', '-qb', 'help-pr')
            golden.write_text('PR help\n')
            git('commit', '-qam', 'PR generated help')
            git('checkout', 'main')
            golden.write_text('main help\n')
            ledger.write_text('stale ledger\n')
            git('commit', '-qam', 'main generated outputs')
            base = git('rev-parse', 'HEAD').stdout.strip()
            git('checkout', 'help-pr')
            self.assertEqual(git('merge', '--no-edit', 'main', check=False).returncode, 1)
            self.assertEqual(git('diff', '--name-only', '--diff-filter=U').stdout, path + '\n')
            result = self.run_driver(root, base, 'restore', env)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(golden.read_text(), 'main help\n')
            self.assertEqual(git('diff', '--name-only', '--diff-filter=U').stdout, '')
            result = self.run_driver(root, base, 'generate', env)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(golden.read_text(), 'rendered help\n')
            self.assertEqual(ledger.read_text(), 'regenerated\n')

            # trace:BUG-2756 | ai:codex — publication preserves the resolved
            # snapshot even if cargo partially overwrote it before failing.
            # trace:TASK-3887 | ai:codex
            cargo.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "from pathlib import Path\n"
                f"Path({path!r}).write_text('partial')\n"
                "print('discarded-start', 'x' * 20000, file=sys.stderr)\n"
                "print('error[E0308]: mismatched types', file=sys.stderr)\n"
                "sys.exit(23)\n")
            git('add', '.')
            result = self.run_driver(root, base, 'publish', env)
            self.assertEqual(result.returncode, 75, result.stderr)
            self.assertTrue(result.stderr.splitlines()[-1].startswith('snapshot regeneration failed: '))
            self.assertIn('exit status 23', result.stderr)
            self.assertIn('error[E0308]: mismatched types', result.stderr.splitlines()[-1])
            self.assertNotIn('discarded-start', result.stderr)
            self.assertLess(len(result.stderr), 5000)
            self.assertIn('; CI will verify', result.stderr)
            self.assertEqual(golden.read_text(), 'rendered help\n')
            git('commit', '-qm', 'resolved merge')
            remote = root.parent / 'remote.git'
            git('init', '--bare', str(remote))
            git('push', str(remote), 'HEAD:refs/heads/repair')
            self.assertEqual(git('--git-dir', str(remote), 'rev-parse', 'repair^2').stdout.strip(), base)

    # trace:TASK-3887 | ai:codex
    def test_publish_snapshot_timeout_reports_diagnostic_and_restores_golden(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'repo'
            root.mkdir()
            git, _ = self.fixture(root)
            git('merge', '--abort')
            golden = root / driver.CLI_HELP_GOLDEN
            golden.parent.mkdir(parents=True)
            golden.write_text('resolved help\n')
            git('add', driver.CLI_HELP_GOLDEN)
            git('commit', '-qm', 'fixture golden')
            cargo = root.parent / 'cargo'
            cargo.write_text(
                '#!/usr/bin/env python3\n'
                'import subprocess, sys, time\n'
                'from pathlib import Path\n'
                f'Path({driver.CLI_HELP_GOLDEN!r}).write_text("partial")\n'
                # Keep the stderr pipe open in a descendant until cleanup.
                'subprocess.Popen(["sleep", "30"], start_new_session=True)\n'
                'print("diagnostic before timeout", file=sys.stderr, flush=True)\n'
                'time.sleep(30)\n')
            cargo.chmod(0o755)
            result = subprocess.run(
                ('python3', str(DRIVER), 'HEAD', 'publish', '[]', '2'),
                cwd=root, env={'PATH': f'{cargo.parent}{os.pathsep}{os.defpath}'},
                capture_output=True, text=True, timeout=8)
            self.assertEqual(result.returncode, 75, result.stderr)
            warning = result.stderr.splitlines()[-1]
            self.assertIn('timed out', warning)
            self.assertIn('diagnostic before timeout', warning)
            self.assertEqual(golden.read_text(), 'resolved help\n')

    # trace:BUG-2869 | ai:codex
    def test_publish_exec_context_refusal_restores_pre_run_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(
                root,
                'if "--base" in sys.argv:\n'
                '    Path("source.rs").write_bytes(b"partial")\n'
                '    sys.exit(22)\n',
            )
            restored = self.run_driver(root, base, 'restore')
            self.assertEqual(restored.returncode, 0, restored.stderr)
            source = root / 'source.rs'
            original = b'resolved\r\n\xff'
            source.write_bytes(original)
            git('add', 'source.rs')
            ledger = root / driver.EXEC_CONTEXT_LEDGER
            original_ledger = ledger.read_bytes()

            result = self.run_driver(root, base, 'publish')
            self.assertNotIn(result.returncode, (0, 75), result.stderr)
            self.assertIn('exit status 22', result.stderr)
            self.assertEqual(source.read_bytes(), original)
            self.assertEqual(ledger.read_bytes(), original_ledger)

    def test_restore_and_regenerate_conflicted_ledger_retains_merge(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            self.assertEqual((root / 'scripts/exec-context-legacy.json').read_text(), 'main\n')
            self.assertEqual(self.run_driver(root, base, 'generate').returncode, 0)
            self.assertEqual((root / 'scripts/exec-context-legacy.json').read_text(), 'regenerated\n')
            self.assertEqual(git('rev-parse', 'MERGE_HEAD').stdout.strip(), base)
            self.assertEqual(git('diff', '--name-only', '--diff-filter=U').stdout, '')

    def test_unexpected_generator_write_refuses(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, base = self.fixture(root, '    Path("source.rs").write_text("unexpected")\n')
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            result = self.run_driver(root, base, 'generate')
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unregistered outputs', result.stderr)
            # The refused run restores the pre-run working tree, so no later
            # publication attempt can stage the generator's partial writes.
            self.assertIn('rolled back', result.stderr)
            self.assertEqual((root / 'source.rs').read_text(), 'base\n')
            self.assertEqual((root / 'scripts/exec-context-legacy.json').read_text(), 'main\n')

    def test_unresolved_authoritative_source_allows_restoration_but_blocks_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            # Add an unmerged source entry using a real three-stage index.
            oid = git('rev-parse', 'HEAD:source.rs').stdout.strip()
            subprocess.run(('git', 'update-index', '--index-info'), cwd=root,
                           input=f'0 {"0" * 40}\tsource.rs\n100644 {oid} 1\tsource.rs\n100644 {oid} 2\tsource.rs\n100644 {oid} 3\tsource.rs\n',
                           text=True, check=True, capture_output=True)
            before = (root / 'scripts/exec-context-legacy.json').read_bytes()
            result = self.run_driver(root, base, 'restore')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotEqual((root / 'scripts/exec-context-legacy.json').read_bytes(), before)
            result = self.run_driver(root, base, 'generate')
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('authoritative sources', result.stderr)
            git('add', 'source.rs')
            result = self.run_driver(root, base, 'generate')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(git('rev-parse', 'MERGE_HEAD').stdout.strip(), base)

    def test_real_source_conflict_with_registered_generator_reaches_resolution(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, _ = self.fixture(root)
            git('merge', '--abort')
            (root / 'source.rs').write_text('pr source\n')
            git('commit', '-qam', 'PR source change')
            git('checkout', 'main')
            (root / 'source.rs').write_text('main source\n')
            git('commit', '-qam', 'main source change')
            base = git('rev-parse', 'HEAD').stdout.strip()
            git('checkout', 'pr')
            self.assertEqual(git('merge', '--no-edit', 'main', check=False).returncode, 1)
            result = self.run_driver(root, base, 'restore')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(git('diff', '--name-only', '--diff-filter=U').stdout, 'source.rs\n')
            (root / 'source.rs').write_text('resolved source\n')
            git('add', 'source.rs')
            result = self.run_driver(root, base, 'generate')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(git('rev-parse', 'MERGE_HEAD').stdout.strip(), base)

    def test_failure_after_output_write_requires_generation_again(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root, '    raise RuntimeError("after output write")\n')
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            result = self.run_driver(root, base, 'generate')
            self.assertNotEqual(result.returncode, 0)
            # The partial product is rolled back to the staged (restored) bytes.
            self.assertEqual((root / 'scripts/exec-context-legacy.json').read_text(), 'main\n')
            self.assertEqual(git('rev-parse', 'MERGE_HEAD').stdout.strip(), base)
            # Retry runs the generator rather than treating a written product
            # as proof of success. Resolve the generator source for recovery.
            script = root / 'scripts/check-exec-context.py'
            script.write_text(script.read_text().replace('    raise RuntimeError("after output write")\n', ''))
            result = self.run_driver(root, base, 'generate')
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_template_mirror_uses_symlink_without_touching_unrelated_claude_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, _ = self.fixture(root)
            git('merge', '--abort')
            git('checkout', 'main')
            (root / 'aida-core/templates/commands').mkdir(parents=True)
            (root / 'aida-core/templates/commands/run.md').write_text('authoritative\n')
            (root / '.claude/commands').mkdir(parents=True)
            (root / '.claude/commands/run.md').symlink_to('../../aida-core/templates/commands/run.md')
            (root / '.claude/settings.json').write_text('local settings\n')
            (root / 'Makefile').write_text('sync-templates:\n\tln -sf ../../aida-core/templates/commands/run.md .claude/commands/run.md\n')
            git('add', '.')
            git('commit', '-qm', 'template mirror')
            base = git('rev-parse', 'HEAD').stdout.strip()
            git('checkout', 'pr')
            git('merge', '--no-edit', 'main', check=False)
            for phase in ('restore', 'generate'):
                result = self.run_driver(root, base, phase)
                self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((root / '.claude/commands/run.md').is_symlink())
            self.assertEqual((root / '.claude/commands/run.md').read_text(), 'authoritative\n')
            self.assertEqual((root / '.claude/settings.json').read_text(), 'local settings\n')

    def test_generator_timeout_rolls_back_new_and_modified_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root, '    Path("stray.txt").write_text("partial")\n'
                                           '    import time; time.sleep(30)\n')
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            result = subprocess.run(('python3', str(DRIVER), base, 'generate', '[]', '2'),
                                    cwd=root, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('timed out', result.stderr)
            self.assertFalse((root / 'stray.txt').exists())
            self.assertEqual((root / 'scripts/exec-context-legacy.json').read_text(), 'main\n')

    def test_resolved_mirrors_include_additions_and_allow_retirements(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            mirrors = {
                'commands/run.md': '.claude/commands/run.md',
                'commands/nested/run.md': '.claude/commands/nested/run.md',
                'skills/aida-run.md': '.claude/skills/aida-run/SKILL.md',
                'hooks/run.sh': '.claude/hooks/run.sh',
                'hooks/nested/run.sh': '.claude/hooks/nested/run.sh',
                '.aida/discipline/run.md': '.aida/discipline/run.md',
            }
            for source, mirror in mirrors.items():
                master = root / 'aida-core/templates' / source
                master.parent.mkdir(parents=True, exist_ok=True)
                master.write_text('old master')
                target = root / mirror
                target.parent.mkdir(parents=True, exist_ok=True)
                if mirror.startswith('.claude/'):
                    target.symlink_to(os.path.relpath(master, target.parent))
                else:
                    target.write_text('old master')
            git('add', '.')
            git('commit', '-qm', 'old mirrors')
            base = git('rev-parse', 'HEAD').stdout.strip()
            recipe = ['sync-templates:']
            for source, mirror in mirrors.items():
                (root / 'aida-core/templates' / source).unlink()
                new_source = source.replace('run', 'new')
                new_mirror = mirror.replace('run', 'new')
                master = root / 'aida-core/templates' / new_source
                master.write_text('new master')
                recipe.append(f'\trm -f {mirror}')
                recipe.append(f'\tmkdir -p {Path(new_mirror).parent}')
                if mirror.startswith('.claude/'):
                    target = os.path.relpath(master, (root / new_mirror).parent)
                    recipe.append(f'\tln -s {target} {new_mirror}')
                else:
                    recipe.append(f'\tcp {master.relative_to(root)} {new_mirror}')
            (root / 'Makefile').write_text('\n'.join(recipe) + '\n')
            # Resolved sources are staged; new mirrors do not yet exist, and
            # old mirrors remain tracked until the renderer removes them.
            git('add', 'aida-core/templates', 'Makefile')
            result = self.run_driver(root, base, 'generate')
            self.assertEqual(result.returncode, 0, result.stderr)
            for mirror in mirrors.values():
                self.assertFalse((root / mirror).is_symlink())
                self.assertFalse((root / mirror).exists())
                self.assertEqual((root / mirror.replace('run', 'new')).read_text(), 'new master')

    def test_generator_created_master_cannot_authorize_new_mirror(self):
        # The legitimate addition must not widen the pre-run inventory to
        # include a second master invented by the generator.
        # trace:STORY-2710 | ai:codex
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            master = root / 'aida-core/templates/commands/new.md'
            master.parent.mkdir(parents=True)
            master.write_text('staged master')
            (root / 'Makefile').write_text(
                'sync-templates:\n'
                '\tmkdir -p .claude/commands\n'
                '\tln -s ../../aida-core/templates/commands/new.md .claude/commands/new.md\n'
                '\tcp aida-core/templates/commands/new.md aida-core/templates/commands/invented.md\n'
                '\tln -s ../../aida-core/templates/commands/invented.md .claude/commands/invented.md\n')
            git('add', 'aida-core/templates', 'Makefile')
            before_index = git('ls-files', '-s').stdout
            for _ in range(2):
                result = self.run_driver(root, base, 'generate')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('unregistered outputs', result.stderr)
                self.assertIn('.claude/commands/invented.md', result.stderr)
                self.assertFalse((root / '.claude/commands/new.md').is_symlink())
                self.assertFalse((root / '.claude/commands/invented.md').is_symlink())
                self.assertFalse((master.parent / 'invented.md').exists())
                self.assertEqual(master.read_text(), 'staged master')
                self.assertEqual(git('ls-files', '-s').stdout, before_index)

    def test_staged_master_does_not_require_a_never_tracked_mirror(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            master = root / 'aida-core/templates/skills/aida-new.md'
            master.parent.mkdir(parents=True)
            master.write_text('master')
            (root / 'Makefile').write_text(
                'sync-templates:\n\tmkdir -p .agents/skills/aida-new\n'
                '\techo generated > .agents/skills/aida-new/SKILL.md\n')
            git('add', 'aida-core/templates', 'Makefile')
            result = self.run_driver(root, base, 'generate')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((root / '.agents/skills/aida-new/SKILL.md').read_text(), 'generated\n')

    def test_dirty_resume_failure_restores_prerun_bytes_modes_and_links(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root,
                '    Path("source.rs").write_text("generator corruption")\n'
                '    Path("notes").write_text("generator corruption")\n'
                '    Path("link").unlink()\n'
                '    Path("link").symlink_to("other")\n')
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            (root / 'source.rs').write_bytes(b'newer unstaged edits\x00\xff')
            (root / 'source.rs').chmod(0o751)
            (root / 'notes').write_bytes(b'untracked user notes')
            (root / 'link').symlink_to('source.rs')
            before_index = git('ls-files', '-s').stdout
            result = self.run_driver(root, base, 'generate')
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unregistered outputs', result.stderr)
            self.assertEqual((root / 'source.rs').read_bytes(), b'newer unstaged edits\x00\xff')
            self.assertEqual((root / 'source.rs').stat().st_mode & 0o777, 0o751)
            self.assertEqual((root / 'notes').read_bytes(), b'untracked user notes')
            self.assertEqual(os.readlink(root / 'link'), 'source.rs')
            self.assertEqual(git('ls-files', '-s').stdout, before_index)

    def test_rollback_does_not_follow_replaced_directory_symlink(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root,
                '    import shutil\n'
                '    shutil.rmtree("source-dir")\n'
                '    Path("source-dir").symlink_to("user-dir")\n')
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            for directory, content in [('source-dir', 'source edits'), ('user-dir', 'user edits')]:
                (root / directory).mkdir()
                (root / directory / 'file').write_text(content)
            result = self.run_driver(root, base, 'generate')
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((root / 'source-dir/file').read_text(), 'source edits')
            self.assertEqual((root / 'user-dir/file').read_text(), 'user edits')
            self.assertFalse((root / 'source-dir').is_symlink())

    def test_timeout_reaps_late_writing_recipe_descendant_before_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            (root / 'aida-core/templates/commands').mkdir(parents=True)
            (root / 'aida-core/templates/commands/run.md').write_text('master')
            # The descendant escapes make's process group and would write
            # after rollback unless the driver adopts, kills and reaps it.
            late = ('from pathlib import Path; import time; '
                    'Path("source.rs").write_text("partial"); '
                    'time.sleep(1.5); Path("source.rs").write_text("late corruption")')
            (root / 'spawn.py').write_text(
                'import subprocess, time, sys\n'
                f'subprocess.Popen([sys.executable, "-c", {late!r}], start_new_session=True)\n'
                'time.sleep(30)\n')
            (root / 'Makefile').write_text('sync-templates:\n\tpython3 spawn.py\n')
            git('add', '.')
            # Resume can have newer unstaged bytes than the saved index.
            (root / 'source.rs').write_bytes(b'newer resume edits\x00\xff')
            before_index = git('ls-files', '-s').stdout
            result = subprocess.run(('python3', str(DRIVER), base, 'generate', '[]', '0.6'),
                                    cwd=root, capture_output=True, text=True, timeout=8)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('timed out', result.stderr)
            self.assertIn('rolled back', result.stderr)
            self.assertEqual((root / 'source.rs').read_bytes(), b'newer resume edits\x00\xff')
            self.assertEqual(git('ls-files', '-s').stdout, before_index)
            time.sleep(1.6)
            self.assertEqual((root / 'source.rs').read_bytes(), b'newer resume edits\x00\xff')
            self.assertEqual(git('ls-files', '-s').stdout, before_index)

    def test_successful_generator_reaps_escaped_descendant_before_inspection(self):
        # A successful make exit also needs descendant teardown, before the
        # driver accepts its filesystem snapshot as final.
        # trace:STORY-2710 | ai:codex
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            late = ('from pathlib import Path; import time; '
                    'Path("started").write_text("ready"); '
                    'time.sleep(1); Path("source.rs").write_text("late corruption")')
            (root / 'spawn.py').write_text(
                'import subprocess, sys, time\nfrom pathlib import Path\n'
                f'subprocess.Popen([sys.executable, "-c", {late!r}], start_new_session=True)\n'
                'while not Path("started").exists(): time.sleep(0.01)\n')
            (root / 'Makefile').write_text('sync-templates:\n\tpython3 spawn.py\n')
            master = root / 'aida-core/templates/commands/run.md'
            master.parent.mkdir(parents=True)
            master.write_text('master')
            git('add', '.')
            (root / 'source.rs').write_text('unstaged resume edits')
            result = subprocess.run(('python3', str(DRIVER), base, 'generate'),
                                    cwd=root, capture_output=True, text=True, timeout=8)
            # The readiness file is an unauthorized write; rollback must wait
            # for the escaped process even though the recipe exited zero.
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unregistered outputs', result.stderr)
            self.assertFalse((root / 'started').exists())
            time.sleep(1.1)
            self.assertEqual((root / 'source.rs').read_text(), 'unstaged resume edits')

    def test_pack_rule_is_closed_over_staged_masters(self):
        with tempfile.TemporaryDirectory() as tmp:
            old = os.getcwd()
            os.chdir(tmp)
            try:
                Path('aida-core/templates/skills/aida-x').mkdir(parents=True)
                Path('aida-core/templates/skills/aida-x/SKILL.md').write_text('m')
                Path('aida-core/templates/skills/aida-x/examples').mkdir()
                Path('aida-core/templates/skills/aida-x/examples/e.md').write_text('h')
                staged = {'aida-core/templates/skills/aida-x/SKILL.md',
                          'aida-core/templates/skills/aida-x/examples/e.md'}
                new = (0o644, 'h')
                inventory = driver.expected_pack_outputs(staged, ())
                self.assertEqual(inventory, {
                    ".agents/skills/aida-x/SKILL.md",
                    ".agents/skills/aida-x/examples/e.md"})
                allowed = driver.pack_change_allowed
                self.assertTrue(allowed('.agents/skills/aida-x/SKILL.md', None, new, inventory))
                self.assertTrue(allowed('.agents/skills/aida-x/examples/e.md', None, new, inventory))
                self.assertFalse(allowed('.agents/skills/aida-x/SKILL.md', None, new, set()))
                self.assertFalse(allowed('.agents/skills/aida-x/run.sh', None, new, inventory))
                self.assertFalse(allowed('.agents/skills/aida-x/SKILL.md', None, ('link', 'x'), inventory))
                self.assertFalse(allowed('.agents/skills/other/SKILL.md', None, new, inventory))
                self.assertTrue(allowed('.agents/skills/aida-old/SKILL.md', new, None, inventory))
                self.assertTrue(allowed('.agents/skills/aida-h/SKILL.md', None, new,
                                        {'.agents/skills/aida-h/SKILL.md'}))
            finally:
                os.chdir(old)

    def test_pack_inventory_requires_a_real_skill_prompt(self):
        with tempfile.TemporaryDirectory() as tmp:
            old = os.getcwd()
            os.chdir(tmp)
            try:
                sources = {
                    'aida-core/templates/skills-portable/aida-override.md',
                    'aida-core/templates/skills/aida-helper/examples/example.md',
                }
                for source in sources:
                    path = Path(source)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text('template')
                self.assertEqual(driver.expected_pack_outputs(sources, ()), set())
                prompt = 'aida-core/templates/skills/aida-helper/SKILL.md'
                Path(prompt).write_text('prompt')
                sources.add(prompt)
                self.assertEqual(driver.expected_pack_outputs(sources, ()), {
                    '.agents/skills/aida-helper/SKILL.md',
                    '.agents/skills/aida-helper/examples/example.md',
                })
            finally:
                os.chdir(old)

    def test_pack_inventory_refuses_masters_through_symlinked_directories(self):
        with tempfile.TemporaryDirectory() as tmp:
            old = os.getcwd()
            os.chdir(tmp)
            try:
                Path('outside').mkdir()
                Path('outside/aida-linked.md').write_text('prompt')
                Path('aida-core/templates').mkdir(parents=True)
                Path('aida-core/templates/skills').symlink_to('../../outside')
                staged = {'aida-core/templates/skills/aida-linked.md'}
                self.assertEqual(driver.expected_pack_outputs(staged, ()), set())
                # Host-known outputs remain valid independently of lane masters.
                host = {'.agents/skills/aida-host/SKILL.md'}
                self.assertEqual(driver.expected_pack_outputs(staged, host), host)
            finally:
                os.chdir(old)

    def test_pack_inventory_is_frozen_before_generator_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git, base = self.fixture(root)
            self.assertEqual(self.run_driver(root, base, 'restore').returncode, 0)
            master = root / 'aida-core/templates/skills/aida-late.md'
            master.parent.mkdir(parents=True)
            master.write_text('staged master')
            git('add', str(master.relative_to(root)))
            # A missing working-tree master cannot authorize an output. The
            # generator recreates the same staged bytes; the output inventory
            # must not expand in response to that recreation.
            master.unlink()
            (root / 'Makefile').write_text(
                'sync-templates:\n'
                '\tmkdir -p .agents/skills/aida-late\n'
                '\techo -n "staged master" > aida-core/templates/skills/aida-late.md\n'
                '\techo generated > .agents/skills/aida-late/SKILL.md\n')
            # Establish the absent master before generation; its recreation is
            # itself refused as well as its unauthorized portable output.
            git('add', 'Makefile')
            git('commit', '-qm', 'staged generator')
            base = git('rev-parse', 'HEAD').stdout.strip()
            result = self.run_driver(root, base, 'generate')
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('.agents/skills/aida-late/SKILL.md', result.stderr)
            self.assertFalse((root / '.agents/skills/aida-late/SKILL.md').exists())

    def test_registry_excludes_local_extensions_and_unrelated_claude_files(self):
        self.assertTrue(driver.registered('.claude/skills/aida-test/SKILL.md', '120000'))
        self.assertFalse(driver.registered('.claude/commands/custom.md', '120000', {'aida-core/templates/commands/run.md'}))
        self.assertFalse(driver.registered('.aida/discipline/custom.md', '100644', {}))
        self.assertFalse(driver.registered('.claude/settings.json', '100644'))
        self.assertFalse(driver.registered('.claude/skills/local/SKILL.md', '120000'))
        self.assertFalse(driver.registered('.claude/commands/custom.local.md', '120000'))


# trace:BUG-3013 | ai:codex
class AbsentGeneratorTests(unittest.TestCase):
    mirror = '.aida/discipline/run.md'
    markers = '<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n'
    target = 'sync-templates  :\n\t@exit 1\n'

    def git(self, *args, check=True):
        return subprocess.run(('git', *args), cwd=self.root, check=check,
                              capture_output=True, text=True).stdout.strip()

    def write(self, path, data):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(data)

    def fixture(self, makefile=None, original='base\n'):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.git('init', '-q', '-b', 'main')
        self.git('config', 'user.name', 'Test')
        self.git('config', 'user.email', 'test@example.invalid')
        self.write('aida-core/templates/skills/run.md', 'skill')
        self.write('aida-core/templates/' + self.mirror, 'master')
        self.write(self.mirror, original)
        if makefile:
            self.write('Makefile', makefile)
        self.git('add', '.')
        self.git('commit', '-qm', 'base')
        self.base = self.git('rev-parse', 'HEAD')

    def repair(self, phase='publish'):
        return subprocess.run(('python3', str(DRIVER), self.base, phase),
                              cwd=self.root, capture_output=True, text=True)

    def kept(self):
        before = self.git('status', '--porcelain')
        result = self.repair()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('no generator for templates in this project; its files are kept as merged',
                      result.stderr.splitlines())
        self.assertEqual(self.git('status', '--porcelain'), before)

    def test_missing_generator_keeps_files(self):
        self.fixture()
        self.kept()
        self.assertEqual((self.root / self.mirror).read_text(), 'base\n')

    def test_deleted_mirror_stays_deleted(self):
        self.fixture()
        self.git('rm', self.mirror)
        self.kept()
        self.assertFalse((self.root / self.mirror).exists())

    def test_failed_generator_refuses(self):
        for makefile in (self.target, 'other:\n\t@true\n'):
            with self.subTest(makefile=makefile):
                self.fixture(makefile)
                result = self.repair()
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn('exit status', result.stderr)

    def test_makefile_only_in_index_runs_make(self):
        self.fixture()
        self.write('makefile', f'sync-templates:\n\t@echo generated > {self.mirror}\n')
        self.git('add', 'makefile')
        result = self.repair()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / self.mirror).read_text(), 'generated\n')

    def test_conflict_requires_resolution(self):
        self.fixture()
        self.git('checkout', '-qb', 'lane')
        self.write(self.mirror, 'ours\n')
        self.git('commit', '-qam', 'ours')
        self.git('checkout', 'main')
        self.write(self.mirror, 'theirs\n')
        self.git('commit', '-qam', 'theirs')
        self.base = self.git('rev-parse', 'HEAD')
        self.git('checkout', 'lane')
        self.git('merge', 'main', check=False)
        before = self.git('ls-files', '-u')
        self.assertTrue(before)
        self.assertEqual(self.repair('restore').returncode, 0)
        self.assertEqual(self.git('ls-files', '-u'), before)
        self.assertIn('ours\n=======\ntheirs', (self.root / self.mirror).read_text())
        result = self.repair()
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn('regeneration requires resolved authoritative sources', result.stderr)
        self.assertIn(self.mirror, result.stderr)
        self.write(self.mirror, 'merged\n')
        self.git('add', self.mirror)
        self.kept()
        self.assertEqual((self.root / self.mirror).read_text(), 'merged\n')

    def test_staged_markers_require_base_example(self):
        self.fixture()
        self.write(self.mirror, self.markers)
        self.git('add', self.mirror)
        self.write(self.mirror, 'clean working tree')
        result = self.repair()
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.mirror, result.stderr)
        self.fixture(original=self.markers)
        self.write(self.mirror, self.markers + 'example\n')
        self.git('add', self.mirror)
        self.kept()
        self.write(self.mirror, self.markers * 2)
        self.git('add', self.mirror)
        result = self.repair()
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn('unresolved conflict markers', result.stderr)

    def test_missing_tracked_makefile_refuses(self):
        for staged in (True, False):
            with self.subTest(staged=staged):
                self.fixture(self.target)
                (self.root / 'Makefile').unlink()
                if staged:
                    self.git('add', 'Makefile')
                result = self.repair()
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn('sync-templates', result.stderr)


class TrainRegenerationTests(unittest.TestCase):
    """The driver's train phase: deterministic, registered paths only, E2.
    trace:TASK-3963 | ai:claude
    """
    ROW = '{ id = "a", disposition = "blocked", blocker = "b" }'
    INVENTORY = 'version = 2\nwriter = [\n  %s,\n]\n'

    def tip(self, root, store_body, build_body='Path("docs/showcase/search-data.js").write_text("data\\n")\n'):
        def git(*args):
            return subprocess.run(('git', *args), cwd=root, check=True, capture_output=True, text=True).stdout
        git('init', '-q', '-b', 'main')
        (root / 'docs/showcase').mkdir(parents=True)
        (root / 'scripts').mkdir()
        (root / 'docs/showcase/search-data.js').write_text('data\n')
        (root / 'scripts/store-writers.toml').write_text(self.INVENTORY % self.ROW)
        prelude = 'import sys, time\nfrom pathlib import Path\n'
        (root / 'docs/showcase/build.py').write_text(prelude + build_body)
        (root / 'scripts/check-store-writers.py').write_text(
            prelude + 'assert sys.argv[1:3] == ["--regenerate", "--baseline"]\n' + store_body)
        git('add', '.')
        git('-c', 'user.name=T', '-c', 'user.email=t@e.invalid', 'commit', '-qm', 'tip')
        return git('rev-parse', 'HEAD').strip()

    def train(self, store_body='', names='["showcase-search", "store-writers"]', **kw):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base = self.tip(root, store_body, **kw)
            out = subprocess.run(('python3', str(DRIVER), base, 'train', names), cwd=root,
                                 capture_output=True, text=True)
            status = subprocess.run(('git', 'status', '--porcelain'), cwd=root,
                                    capture_output=True, text=True).stdout
            return out, status

    def test_clean_tip_regeneration_is_a_no_op(self):
        out, status = self.train()
        self.assertEqual(out.returncode, 0, out.stderr)
        report = __import__('json').loads(out.stdout)
        self.assertEqual([e['name'] for e in report], ['showcase-search', 'store-writers'])
        for output in (o for e in report for o in e['outputs']):
            self.assertEqual(output['before'], output['after'])
        self.assertEqual(status, '')

    def test_each_failure_mode_refuses_and_rolls_back(self):
        write = 'Path("scripts/store-writers.toml").write_text(%r)\n'
        cases = {
            'non-zero exit status': 'sys.exit(3)\n',
            'unregistered outputs': 'Path("scripts/other.txt").write_text("x")\n',
            'is not deterministic': 'Path("scripts/store-writers.toml").write_text("version = 2 # " + str(time.time_ns()))\n',
            'changed reviewed store-writers row': write % (self.INVENTORY % self.ROW.replace('"b"', '"edited"')),
            'non-blocked store-writers row': write % (self.INVENTORY % (self.ROW + ',\n  { id = "n", disposition = "s2_typed" }')),
        }
        for reason, body in cases.items():
            with self.subTest(reason):
                out, status = self.train(body)
                self.assertNotEqual(out.returncode, 0)
                self.assertIn(reason, out.stderr)
                self.assertIn('rolled back', out.stderr)
                self.assertEqual(status, '')
                self.assertEqual(out.stdout, '')

    def test_only_cheap_train_entries_may_run(self):
        for names in ('["cli-help"]', '["templates"]', '[]', '["store-writers", "nope"]'):
            out, _ = self.train(names=names)
            self.assertIn('train regeneration refuses entries', out.stderr)

    def test_new_blocked_rows_are_reported(self):
        row = self.ROW + ',\n  { id = "n", disposition = "blocked" }'
        out, status = self.train('Path("scripts/store-writers.toml").write_text(%r)\n' % (self.INVENTORY % row),
                                 names='["store-writers"]')
        self.assertEqual(out.returncode, 0, out.stderr)
        [entry] = __import__('json').loads(out.stdout)
        self.assertNotEqual(entry['outputs'][0]['before'], entry['outputs'][0]['after'])
        self.assertEqual(status, ' M scripts/store-writers.toml\n')

    # trace:TASK-3966 | ai:claude
    def test_the_ledger_check_covers_every_table_deletions_and_the_version(self):
        op = '{ id = "o", sites = ["s"], disposition = "blocked", lock = "l" }'
        route = '{ operation = "o", scope = "x" }'

        def inv(writer=self.ROW, ops=op, routes=route, version=2):
            text = f'version = {version}\nwriter = [\n  {writer},\n]\n'
            text += f'\noperation = [\n  {ops},\n]\n' if ops else ''
            return (text + (f'\nmediated_route = [\n  {routes},\n]\n' if routes else '')).encode()
        self.assertIsNone(driver.ledger_violation(inv(), inv()))
        # The generator re-derives an operation's sites; that is not review.
        self.assertIsNone(driver.ledger_violation(inv(), inv(ops=op.replace('"s"', '"t"'))))
        cases = {
            'deleted reviewed writer row': inv(writer='{ id = "z", disposition = "blocked" }'),
            'deleted reviewed operation row': inv(ops=''),
            'deleted reviewed mediated_route row': inv(routes=''),
            "row 'o' (operation)": inv(ops=op.replace('"l"', '"edited"')),
            "row 'o' (mediated_route)": inv(routes=route.replace('"x"', '"y"')),
            "non-blocked store-writers row 'p' (operation)":
                inv(ops=op + ', { id = "p", disposition = "s2_typed" }'),
            "row 'p' (mediated_route)": inv(routes=route + ', { operation = "p" }'),
            'header (version)': inv(version=3),
        }
        for reason, after in cases.items():
            with self.subTest(reason):
                self.assertIn(reason, driver.ledger_violation(inv(), after) or '')


if __name__ == '__main__':
    unittest.main()
