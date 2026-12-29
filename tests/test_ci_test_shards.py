#!/usr/bin/env python3
"""Coverage, failure, and safety regressions for CI fan-out.
trace:TASK-1949 | ai:codex
"""
import ast
import importlib.util
import io
import json
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest
import tomllib
from contextlib import redirect_stderr, redirect_stdout
from unittest.mock import patch

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('ci_shards', ROOT / 'scripts/ci-test-shards.py')
shards = importlib.util.module_from_spec(spec)
with patch.object(sys, 'path', [str(ROOT / 'scripts'), *sys.path]):
    spec.loader.exec_module(shards)
spec = importlib.util.spec_from_file_location('ci_gates', ROOT / 'scripts/check-ci-gates.py')
gates = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gates)
WATCHED_OK = (0, (None, None), None)  # run_watched: exit 0, no breach. trace:BUG-2768 | ai:claude
# main() reads the committed budget, which names none of a fixture's tests or
# binaries. trace:BUG-2940 | ai:claude
ANY_LIB_ENTRY = patch.object(shards, 'unknown_lib_entries', lambda *_: [])
ANY_BINARY = patch.object(shards, 'unknown_budget_binaries', lambda *_: [])


def target(name, kind='test'):
    return dict(name=name, kind=[kind], test=True, src_path=f'/repo/tests/{name}.rs')


class ShardsTest(unittest.TestCase):
    # trace:BUG-2671 | ai:codex
    def test_timing_step_reports_tests_did_not_run(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        steps = {step.get('name'): step for step in workflow['jobs']['build']['steps']}
        budget = steps['Test time budget']
        self.assertIn('touch "$RUNNER_TEMP/aida-tests-started"', steps['Run tests']['run'])
        for started, stale_log in [(False, False), (True, False), (False, True)]:
            with self.subTest(started=started, stale_log=stale_log), tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                summary = root / 'summary'
                if started:
                    (root / 'aida-tests-started').touch()
                if stale_log:
                    (root / 'target').mkdir()
                    (root / 'target/test-run.log').touch()
                result = subprocess.run(
                    ['bash', '-eo', 'pipefail', '-c', budget['run']],
                    cwd=root,
                    env={'GITHUB_STEP_SUMMARY': str(summary), 'RUNNER_TEMP': tmp},
                    capture_output=True, text=True, check=True)
                self.assertEqual(result.stdout, 'tests did not run\n')
                self.assertEqual(summary.read_text(), result.stdout)

    # trace:TASK-3779 | ai:codex
    def test_terminal_glyph_ratchet_is_a_required_ci_gate(self):
        command = 'python3 -m unittest tests/test_terminal_glyph_padding.py'
        github = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        steps = github['jobs']['build']['steps']
        matches = [step for step in steps if step.get('run') == command]
        self.assertEqual(len(matches), 1)
        self.assertEqual(matches[0]['if'], "matrix.shard == 'gates'")
        self.assertFalse(matches[0].get('continue-on-error', False))
        gitlab = yaml.safe_load((ROOT / '.gitlab-ci.yml').read_text())
        self.assertIn(command, gitlab['verify']['script'])
        self.assertFalse(gitlab['verify'].get('allow_failure', False))

    def test_cli_partition_is_complete_disjoint_and_stable(self):
        targets = [target(n) for n in ['d', 'a', 'c', 'b', 'new_test']]
        budgets = {'b:tests/b.rs': 100, 'c:tests/c.rs': 70}
        a, b = shards.cli_halves(targets, budgets)
        self.assertEqual([t['name'] for t in a], ['b', 'a', 'new_test'])
        self.assertEqual([t['name'] for t in b], ['c', 'd'])
        self.assertEqual(shards.cli_halves(list(reversed(targets)), budgets), (a, b))
        self.assertEqual(sorted(t['name'] for t in a+b), sorted(t['name'] for t in targets))

    def test_selections_include_unit_binary_integration_and_doctests(self):
        packages = [dict(name='aida-cli', targets=[target('aida', 'bin'), target('one'), target('two')]),
                    dict(name='aida-cli-lib', targets=[target('lib', 'lib'), target('future')])]
        plan = {s: shards.commands(s, packages, {}) for s in shards.SHARDS}
        for part in ('lib-0', 'lib-1', 'lib-2'):
            self.assertEqual(plan[part], [['cargo', 'test', '--no-fail-fast', '-p', 'aida-cli-lib', '--lib']])
        cli = plan['cli-0'][0] + plan['cli-1'][0]
        self.assertEqual(cli.count('--test'), 2)
        rest = plan['rest']
        self.assertIn('--workspace', rest[0])
        self.assertEqual(rest[0][4:8], ['--exclude', 'aida-cli', '--exclude', 'aida-cli-lib'])
        self.assertIn('aida-core/gitlab,aida-core/github,aida-core/jira', rest[0])
        self.assertEqual(rest[1][-3:], ['-p', 'aida-cli', '--bins'])
        self.assertEqual(rest[2][-3:], ['-p', 'aida-cli-lib', '--doc'])
        self.assertEqual(rest[3][-2:], ['--test', 'future'])

    # trace:TASK-1979 | ai:claude
    def test_lib_parts_are_a_disjoint_balanced_cover(self):
        # `leases::` also matches ship::leases::q and `tests::` matches cli::tests::b,
        # so those modules must share a part, or a test would run in both.
        names = ['tests::a', 'cli::tests::b', 'cli::x', 'ship::leases::q', 'leases::z',
                 'leases::w', 'other::y', 'other::v', 'root_test']
        a, b = shards.lib_parts(names, {}, 2)
        self.assertEqual(shards.lib_parts(list(reversed(names)), {}, 2), (a, b))
        ran_a, ran_b = shards.matched(a, names), shards.matched(b, names)
        self.assertFalse(ran_a & ran_b)
        self.assertEqual(ran_a | ran_b, set(names))
        for together in (['tests::', 'cli::'], ['leases::', 'ship::']):
            self.assertTrue(set(together) <= set(a) or set(together) <= set(b))
        self.assertIn('root_test', a + b)
        self.assertLessEqual(abs(len(ran_a) - len(ran_b)), 3)

    def test_lib_parts_balance_measured_seconds_not_counts(self):
        names = [f'slow::t{i}' for i in range(2)] + [f'fast::t{i}' for i in range(50)] + \
                [f'mid::t{i}' for i in range(10)] + ['new::t0']
        a, b = shards.lib_parts(names, {'slow': 100.0, 'fast': 5.0, 'mid': 90.0}, 2)
        self.assertEqual({tuple(a), tuple(b)}, {('slow::',), ('fast::', 'mid::', 'new::')})
        self.assertEqual(shards.lib_parts(names, {'slow': 100.0, 'fast': 5.0, 'mid': 90.0}, 2), (a, b))

    def test_lib_weights_read_test_times_from_dispatch_order(self):
        # Two workers: a and b start at once; c starts when a (the first
        # completion) frees a worker; d when b does.
        log = '\n'.join([
            'CI (lib-0)\tRun tests\t2026-10-20T08:00:00.0000000Z running 1001 tests',
            'CI (lib-0)\tRun tests\t2026-10-20T08:00:02.0000000Z test x::a ... ok',
            'CI (lib-0)\tRun tests\t2026-10-20T08:00:05.0000000Z test x::b ... ok',
            'CI (lib-0)\tRun tests\t2026-10-20T08:00:06.0000000Z test y::c ... FAILED',
            'CI (lib-0)\tRun tests\t2026-10-20T08:00:09.0000000Z test y::d ... ignored',
        ])
        self.assertEqual(shards.lib_test_seconds(log, threads=2),
                         {'x::a': 2.0, 'x::b': 5.0, 'y::c': 4.0, 'y::d': 4.0})
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / 'lib-0.log'
            path.write_text(log)
            self.assertEqual(shards.lib_weights([str(path)], 2), ['"x" = 7.0', '"y" = 8.0'])

    def test_three_lib_parts_cover_every_test_once(self):
        weights = {'slow': 1000, 'medium': 90, 'fast': 2, 'tiny': 1}
        names = [f'{module}::t{i}' for module, size in
                 [('slow', 1), ('medium', 5), ('fast', 200), ('tiny', 10)] for i in range(size)]
        parts = shards.lib_parts(names, weights, 3)
        self.assertEqual(parts, (['slow::'], ['medium::'], ['fast::', 'tiny::']))
        self.assertCountEqual([name for part in parts for name in shards.matched(part, names)], names)
        self.assertEqual(parts, shards.lib_parts(reversed(names), weights, 3))

    def test_lib_parts_refuses_an_unsplittable_binary(self):
        with self.assertRaises(ValueError):
            shards.lib_parts(['one::test', 'two::test'], {}, 3)

    @ANY_LIB_ENTRY
    def test_lib_lane_runs_its_part_as_filters(self):
        names = ['a::one', 'b::two', 'b::three', 'c::four']
        with patch.object(shards, 'lib_test_names', return_value=names), \
                patch.object(shards, 'run_watched', return_value=WATCHED_OK) as call:
            self.assertEqual(shards.main(['--shard', 'lib-1', '--profile', 'agent']), 0)
        command = call.call_args.args[0]
        self.assertEqual(command[command.index('--') + 1:], list(shards.lib_parts(names, {}, 3)[1]))
        self.assertEqual(command[command.index('--') - 2:command.index('--')], ['--profile', 'agent'])
        # trace:TASK-1957 | ai:claude
        with patch.object(shards, 'lib_test_names', return_value=names), \
                patch.object(shards, 'run_watched', return_value=WATCHED_OK) as call, \
                patch.object(shards, 'nextest_installed', return_value=True), \
                patch.object(shards, 'keep_junit') as keep:
            self.assertEqual(shards.main(['--shard', 'lib-2', '--runner', 'nextest', '--profile', 'agent']), 0)
        command = call.call_args.args[0]
        self.assertEqual(command[:3], ['cargo', 'nextest', 'run'])
        self.assertEqual(command[command.index('--') + 1:], list(shards.lib_parts(names, {}, 3)[2]))
        self.assertEqual(command[command.index('--') - 2:command.index('--')], ['--cargo-profile', 'agent'])
        self.assertEqual(keep.call_args.args[1:], ('lib-2', 0))

    # trace:BUG-2940 | ai:claude
    def test_unknown_lib_budget_entry_fails_the_lane_after_its_tests(self):
        names = ['a::one', 'b::two', 'c::three']
        entries = {'aida-cli-lib a::one': 20, 'aida-cli-lib a::gone': 20,
                   'aida-cli-lib::path_isolation x': 20, 'aida-core a::gone': 20}
        self.assertEqual(shards.unknown_lib_entries(entries, names), ['aida-cli-lib a::gone'])
        self.assertEqual(shards.unknown_lib_entries({}, names), [])
        # None of the committed lib entries is in `names`, so main reports them.
        with patch.object(shards, 'lib_test_names', return_value=names), \
                patch.object(shards, 'run_watched', return_value=WATCHED_OK) as call, \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()) as err:
            status = shards.main(['--shard', 'lib-0'])
        self.assertEqual((status, call.call_count), (1, 1))
        self.assertTrue(err.getvalue().startswith('::error::scripts/test-time-budget.toml names tests'))

    # trace:BUG-2940 | ai:claude
    def test_budget_entries_name_existing_binaries(self):
        packages = [dict(name='aida-cli', targets=[target('aida', 'bin'), target('one')]),
                    dict(name='aida-core', targets=[target('aida_core', 'lib')])]
        known = ['aida-core db::t', 'aida-cli::one t', 'aida-cli::bin/aida t', 'doctests:gone']
        unknown = ['aida-cli t', 'aida-cli::two t', 'gone t']
        self.assertEqual(shards.unknown_budget_binaries(known + unknown, packages), unknown)
        metadata = json.loads(subprocess.check_output(
            ['cargo', 'metadata', '--no-deps', '--format-version', '1'], cwd=ROOT))
        committed = tomllib.loads((ROOT / 'scripts/test-time-budget.toml').read_text())['budget']
        self.assertEqual(shards.unknown_budget_binaries(committed, metadata['packages']), [])
        with patch.object(shards, 'unknown_budget_binaries', return_value=['gone t']), \
                patch.object(shards, 'run_watched', return_value=WATCHED_OK) as call, \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()) as err:
            status = shards.main(['--shard', 'rest'])
        self.assertEqual((status, call.call_count), (1, 0))
        self.assertTrue(err.getvalue().startswith('::error::scripts/test-time-budget.toml names test binaries'))

    # trace:BUG-2859 | ai:codex
    def assert_union_refusal(self, shard, problems, diagnostic):
        stdout = io.StringIO()
        stderr = io.StringIO()
        with patch.object(shards, 'union_problems', return_value=problems), \
                patch.object(shards, 'run_watched', return_value=WATCHED_OK) as call, \
                redirect_stdout(stdout), redirect_stderr(stderr):
            status = shards.main(['--shard', shard])
        self.assertEqual(status, 1)
        call.assert_not_called()
        # Do not include captured workflow commands in assertion failures.
        self.assertEqual(len(stdout.getvalue()), 0, 'union refusal wrote to stdout')
        self.assertTrue(f'::error::{diagnostic}' in stderr.getvalue().splitlines(),
                        f'union refusal did not report: {diagnostic}')

    def test_union_guard_accepts_the_workspace_and_names_gaps(self):
        metadata = json.loads(subprocess.check_output(
            ['cargo', 'metadata', '--no-deps', '--format-version', '1'], cwd=ROOT))
        packages = [p for p in metadata['packages'] if p['id'] in metadata['workspace_members']]
        self.assertEqual(shards.union_problems(packages, {}), ([], []))
        lib = dict(target('lib', 'lib'), doctest=True)
        packages = [dict(name='aida-cli', targets=[target('aida', 'bin'), target('one'), target('two'),
                                                   dict(lib, name='cli'), target('macros', 'proc-macro')]),
                    dict(name='aida-cli-lib', targets=[lib, target('tool', 'bin'), target('ex', 'example')]),
                    dict(name='aida-core', targets=[dict(lib, name='core')])]
        gaps, repeats = shards.union_problems(packages, {})
        self.assertEqual(gaps, [
            ('aida-cli', 'doc', 'cli'), ('aida-cli', 'lib', 'cli'), ('aida-cli', 'lib', 'macros'),
            ('aida-cli-lib', 'bin', 'tool'), ('aida-cli-lib', 'example', 'ex')])
        self.assertEqual(repeats, [])
        self.assert_union_refusal(
            'rest', ([('aida-cli', 'lib', 'cli')], []),
            'no test shard runs these cargo test --workspace targets: aida-cli:lib:cli')

    def test_union_guard_refuses_a_target_two_shards_run(self):
        packages = [dict(name='aida-cli', targets=[target('aida', 'bin'), target('one'), target('two')]),
                    dict(name='aida-cli-lib', targets=[dict(target('lib', 'lib'), doctest=True)])]
        real = shards.commands

        def overlapping(shard, pkgs, budgets):
            # A rest lane that also ran every CLI integration target.
            extra = [['cargo', 'test', '-p', 'aida-cli', '--test', 'one']] if shard == 'rest' else []
            return real(shard, pkgs, budgets) + extra
        with patch.object(shards, 'commands', side_effect=overlapping):
            gaps, repeats = shards.union_problems(packages, {})
        self.assertEqual(gaps, [])
        self.assertEqual(repeats, [('aida-cli', 'test', 'one')])
        self.assert_union_refusal(
            'cli-0', ([], [('aida-cli', 'test', 'one')]),
            'more than one test shard runs these targets: aida-cli:test:one')

    def test_shard_union_fixtures_do_not_emit_annotations(self):
        fixtures = 'tests.test_ci_test_shards.ShardsTest'
        result = subprocess.run(
            [sys.executable, '-m', 'unittest',
             f'{fixtures}.test_union_guard_accepts_the_workspace_and_names_gaps',
             f'{fixtures}.test_union_guard_refuses_a_target_two_shards_run'],
            cwd=ROOT, capture_output=True, timeout=30)
        self.assertFalse(b'::error::' in result.stdout or b'::error::' in result.stderr,
                         'a shard-union fixture leaked a GitHub error annotation')
        self.assertEqual(result.returncode, 0, 'the shard-union fixture subprocess failed')

    def test_check_ci_list_labels_run_tests_with_its_real_local_command(self):
        listing = subprocess.run(['python3', 'scripts/check-ci-gates.py', '--list', '--tier', 'all'],
                                 cwd=ROOT, capture_output=True, text=True, check=True).stdout
        # trace:STORY-b6b1278890774ef993d2ebc327862470-732.Docs | ai:codex
        self.assertIn('Main pushes, train PRs and merge-group/schedule/manual runs are always full.', listing)
        self.assertIn('Approved-head tier: recording an approval applies ci:full', listing)
        self.assertIn('`aida pr train` admits a PR only once that full run is green.', listing)
        line = next(l for l in listing.splitlines() if l.startswith('PLAN  Run tests  '))
        self.assertIn('(local: python3 scripts/ci-test-shards.py --runner nextest --shard all --profile agent', line)
        self.assertNotIn('(local: cargo test --profile agent)', listing)

    def test_rest_keeps_core_features_supplied_by_excluded_cli(self):
        manifest = tomllib.loads((ROOT / 'aida-cli-lib/Cargo.toml').read_text())
        required = set(manifest['dependencies']['aida-core']['features'])
        packages = [dict(name='aida-cli', targets=[]), dict(name='aida-cli-lib', targets=[])]
        command = shards.commands('rest', packages, {})[0]
        supplied = {f.split('/', 1)[1] for f in command[command.index('--features') + 1].split(',')}
        self.assertLessEqual(required, supplied)

    # trace:BUG-2768 | ai:claude
    def test_resource_watch_names_shard_and_cause(self):
        now = [0.0]
        mem = dict(MemTotal=16000, MemAvailable=4000, SwapTotal=4096, SwapFree=4096)
        env = {'AIDA_CI_MEM_FLOOR_MIB': '768', 'AIDA_CI_TEST_DEADLINE_SECS': '100'}
        watch = shards.ResourceWatch('lib-1', env, lambda: now[0], lambda: dict(mem))
        self.assertIsNone(watch.sample())
        mem.update(MemAvailable=500, SwapFree=1096)
        self.assertIsNone(watch.sample())  # One low sample is a spike, not exhaustion.
        self.assertIsNone(watch.sample())
        mem['MemAvailable'] = 900  # Recovery resets the strike count.
        self.assertIsNone(watch.sample())
        mem['MemAvailable'] = 500
        self.assertIsNone(watch.sample())
        self.assertIsNone(watch.sample())
        self.assertIn('memory exhausted: MemAvailable 500 MiB of 16000 MiB', watch.sample())
        self.assertIn('min MemAvailable 500 MiB, peak swap used 3000 MiB', watch.summary())
        mem['MemAvailable'] = 4000
        now[0] = 100.0
        self.assertIn('deadline: still running after 100s, past its 100s budget', watch.sample())
        # Unset or empty disables both checks; an unreadable meminfo never fails a lane.
        quiet = shards.ResourceWatch('lib-0', {'AIDA_CI_MEM_FLOOR_MIB': ''}, lambda: 1e9, dict)
        self.assertIsNone(quiet.sample())
        # Only an armed watch moves the lane out of the terminal's process group.
        self.assertEqual((watch.armed, quiet.armed), (True, False))

    @ANY_LIB_ENTRY
    def test_breach_kills_the_lane_and_main_fails_with_the_cause(self):
        watch = shards.ResourceWatch('rest', {'AIDA_CI_TEST_DEADLINE_SECS': '1'})
        with patch('sys.stderr', new_callable=io.StringIO) as err:
            code, _, cause = shards.run_watched(['sleep', '30'], ROOT, watch, period=0.2)
        self.assertNotEqual(code, 0)
        self.assertIn('deadline', cause)
        self.assertIn('::error::CI (rest): deadline: still running', err.getvalue())
        names = ['a::one', 'b::two', 'c::three']
        with patch.object(shards, 'lib_test_names', return_value=names), \
                patch.object(shards, 'run_watched', return_value=(-15, (None, None), 'deadline: x')), \
                patch('sys.stdout', new_callable=io.StringIO) as out:
            self.assertEqual(shards.main(['--shard', 'lib-1']), 1)
        self.assertIn('# resource-watch lib-1:', out.getvalue())
        clean = shards.ResourceWatch('rest', {})
        self.assertEqual(shards.run_watched(['true'], ROOT, clean, period=0.2), (0, (None, None), None))

    # trace:BUG-2871 | ai:claude
    @ANY_BINARY
    def test_ordinary_failure_with_a_vm_wide_oom_keeps_full_continuation(self):
        watcher, real_run, ran = sys.modules[shards.run_watched.__module__], shards.run_watched, []
        with tempfile.TemporaryDirectory() as directory:
            vmstat = pathlib.Path(directory) / 'vmstat'
            vmstat.write_text('oom_kill 8\n')
            children = iter([f'open({str(vmstat)!r}, "w").write("oom_kill 9\\n"); raise SystemExit(101)', 'pass'])
            selections = [['cargo', 'test', '--no-fail-fast', '--test', name] for name in ('a', 'b')]
            with patch.dict('os.environ', {'AIDA_CI_MEM_FLOOR_MIB': '1'}), \
                    patch.object(shards, 'run_watched', lambda command, root, watch: ran.append(command) or real_run(
                        [sys.executable, '-c', next(children)], root, watch, period=0.05)), \
                    patch.object(shards.subprocess, 'check_output', return_value='{"packages": [], "workspace_members": []}'), \
                    patch.object(shards, 'union_problems', return_value=([], [])), \
                    patch.object(shards, 'commands', return_value=selections), \
                    patch.object(watcher, 'oom_kills', lambda path=vmstat, real=watcher.oom_kills: real(path)), \
                    patch.object(watcher, 'cgroup_memory_events', lambda pid: None), \
                    redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                self.assertEqual(shards.main(['--shard', 'rest']), 1)
        self.assertEqual(ran, selections)

    def test_compile_mode_runs_no_tests_and_preserves_failure(self):
        with patch.object(shards.subprocess, 'call', return_value=19) as call:
            self.assertEqual(shards.main(['--compile', '--profile', 'agent']), 19)
            self.assertEqual(call.call_args.args[0], ['cargo', 'test', '--workspace', '--no-run', '--profile', 'agent'])

    # trace:STORY-2735 | ai:codex
    def test_workflow_aggregate_fails_unless_all_lanes_succeed(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        build = workflow['jobs']['build']
        expected = ['lib-0', 'lib-1', 'lib-2', 'cli-0', 'cli-1', 'rest', 'gates', 'contracts', 'sandbox']
        self.assertEqual(build['strategy']['matrix']['shard'], expected)
        self.assertEqual(list(shards.SHARDS), expected[:6])
        self.assertFalse(build['strategy']['fail-fast'])
        aggregate = workflow['jobs']['build-result']
        # Label events that leave the tier alone report under another name.
        # trace:BUG-2578 | ai:claude
        self.assertTrue(aggregate['name'].endswith("|| 'Build (ubuntu-latest)' }}"))
        self.assertEqual(set(aggregate['needs']), {'tier', 'build', 'fast-gates', 'fast-compile'})
        self.assertTrue(aggregate['if'].startswith('${{ always() && '))
        command = aggregate['steps'][0]['run']
        for status in ('success', 'failure', 'cancelled', 'skipped'):
            result = subprocess.run(['bash', '-e', '-c', command],
                                    env={'TIER': 'success', 'FULL': 'true', 'BUILD': status,
                                         'GATES': 'skipped', 'COMPILE': 'skipped'})
            self.assertEqual(result.returncode == 0, status == 'success')
        steps = {s.get('name'): s for s in build['steps']}
        source = steps['Run tests']['run']
        self.assertEqual(gates.derive_compile_command('Run tests', source), 'python3 scripts/ci-test-shards.py --compile --profile agent')
        self.assertIn('--runner nextest --shard all --profile agent', gates.local_test_command(source))
        self.assertEqual(steps['Build aida binary for lib unit tests']['if'],
                         "${{ startsWith(matrix.shard, 'lib-') && (steps.changes.outputs.full_ci == 'true') }}")
        self.assertIn('!cancelled()', steps['Test shard root hygiene']['if'])

    # trace:TASK-4421 | ai:codex
    def test_sandbox_runs_only_the_live_gate_with_its_preparation(self):
        from tests.test_gdma_ci import adapter
        build = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']
        live = {'Build live bwrap test binaries', 'Live bwrap OS-wrap confinement gate'}
        tests = {'Install cargo-nextest', 'Run tests', 'Test shard root hygiene',
                 'Test time budget', 'Upload test timings'}
        for lane in build['strategy']['matrix']['shard']:
            with self.subTest(lane=lane):
                ctx = adapter.context(lane, True)
                selected = [step.get('name') for step in build['steps']
                            if adapter.condition(step.get('if', 'true'), ctx)]
                self.assertCountEqual([name for name in selected if name in live],
                                      live if lane == 'sandbox' else [])
                self.assertEqual(tests.intersection(selected), tests if lane in shards.SHARDS else set())
                if lane == 'sandbox':
                    self.assertIn('Install Linux dependencies', selected)
                    self.assertIn('Build all packages', selected)
                    self.assertEqual(adapter.step_environment(build, ctx, {})['AIDA_CI_PREBUILT_CLI'], '1')
                cache = next(step['with'] for step in build['steps']
                             if step.get('name') == 'Cache Rust dependencies')
                self.assertEqual(adapter.condition(cache['save-if'], ctx),
                                 lane not in ('contracts', 'sandbox', 'lib-1', 'lib-2'))

    def test_dell1_lists_match_and_are_matrix_members(self):
        build = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']
        hosted = set(json.loads(build['runs-on'].split("fromJSON('")[1].split("'")[0]))
        self.assertLessEqual(hosted, set(build['strategy']['matrix']['shard']))
        for file in ('controller.py', 'select-job.py'):
            source = (ROOT / 'scripts/runner' / file).read_text()
            for key in (('SHARDS', 'FAMILIES') if file == 'controller.py' else ('FAMILIES',)):
                value = ast.literal_eval(re.search(rf'^{key} = (.*)$', source, re.M)[1])
                names = set(value) if key == 'SHARDS' else set().union(*value.values())
                self.assertEqual(names, hosted, f'{file} {key}')

    # trace:TASK-4421 | ai:claude
    # A network step waits at most NETWORK_MINUTES; only the steps named here
    # may wait longer, up to their own number.
    NETWORK_MINUTES = 6
    NETWORK_EXCEPTIONS = {
        # Installs, sets up and probes; a slow package mirror needs it, as on main.
        'Install Linux dependencies': 12,
    }

    def test_network_steps_have_timeouts(self):
        build = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']
        names = {step.get('name', step.get('uses')) for step in build['steps']}
        self.assertLessEqual(set(self.NETWORK_EXCEPTIONS), names)
        for step in build['steps']:
            if 'uses' in step or re.search(r'\b(?:apt(?:-get|-install\.sh)?|curl|git fetch|rustup default)\s',
                                           step.get('run', '')):
                name = step.get('name', step.get('uses'))
                with self.subTest(step=name):
                    minutes = step.get('timeout-minutes', 0)
                    self.assertGreater(minutes, 0, name)
                    self.assertLessEqual(minutes, self.NETWORK_EXCEPTIONS.get(name, self.NETWORK_MINUTES), name)

    # trace:TASK-4421 | ai:claude
    # Steps that prepare a lane, not gates: in every lane, or only on a
    # self-hosted runner, on main, or in a docs-only run.
    PREPARATION = {
        'actions/checkout@v5', 'Adopt host-prepared exact source', 'Detect full-CI changes',
        'Select full or docs-only CI', 'CI docs-only short-circuit', 'Install Rust toolchain',
        'Pin stable toolchain & verify cargo', 'Prepare Linux dependency cache',
        'Restore Linux dependency archives', 'Install Linux dependencies', 'Save Linux dependency archives',
        'Install zsh (shell-wrapper test matrix)', 'Verify self-hosted prerequisites',
        'Cache Rust dependencies', 'Verify self-hosted cargo-nextest location',
        'Minimal aida-cli build for docs-only guards',
    }
    # Steps that run in more than one lane, and exactly in these.
    SHARED = {
        'Build all packages': {'gates', 'contracts', 'sandbox'},
        'Build aida binary for lib unit tests': {'lib-0', 'lib-1', 'lib-2'},
        'Build porcelain binary for CLI parity tests': {'cli-0', 'cli-1'},
        **{name: set(shards.SHARDS) for name in (
            'Install cargo-nextest', 'Run tests', 'Test shard root hygiene',
            'Test time budget', 'Upload test timings')},
    }

    def test_every_gate_runs_in_exactly_one_shard(self):
        """In a full hosted run, for every lane of the matrix, read from the
        conditions: a gate runs in one lane, never in two and never nowhere."""
        from tests.test_gdma_ci import adapter
        build = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']
        steps = [(step.get('name', step.get('uses')), step) for step in build['steps']]
        names = [name for name, _ in steps]
        self.assertEqual(len(names), len(set(names)), 'step names must be unique')
        self.assertLessEqual(self.PREPARATION | set(self.SHARED), set(names))
        lanes = build['strategy']['matrix']['shard']
        self.assertEqual(len(lanes), 9)
        runs = {name: set() for name in names}
        for lane in lanes:
            for event in ('pull_request', 'push'):
                ctx = adapter.context(lane, True)
                ctx['github.event_name'] = event
                for name, step in steps:
                    if adapter.condition(step.get('if', 'true'), ctx):
                        runs[name].add(lane)
        for name in names:
            if name in self.PREPARATION:
                continue
            with self.subTest(step=name):
                if name in self.SHARED:
                    self.assertEqual(runs[name], self.SHARED[name], name)
                else:
                    self.assertEqual(len(runs[name]), 1, f'{name} runs in {sorted(runs[name]) or "no lane"}')

    # trace:TASK-1957 | ai:claude
    def test_nextest_runner_keeps_selection_and_leaves_doctests_on_cargo_test(self):
        packages = [dict(name='aida-cli', targets=[target('one'), target('two')]),
                    dict(name='aida-cli-lib', targets=[target('lib', 'lib')])]
        docs = 0
        for shard in shards.SHARDS:
            for command in shards.commands(shard, packages, {}):
                self.assertEqual(shards.for_runner(command, 'cargo'), [command])
                rewritten = shards.for_runner(command, 'nextest', 'agent')
                if '--doc' in command:
                    self.assertEqual(rewritten, [command + ['--profile', 'agent']])
                    docs += 1
                    continue
                nextest = rewritten[0]
                self.assertEqual(nextest[:6], ['cargo', 'nextest', 'run', '--no-fail-fast', '--profile', 'ci'])
                self.assertEqual(nextest[8:], command[3:] + ['--cargo-profile', 'agent'])
                if '--workspace' in command:
                    # Its packages' doctests ran under cargo test; they still must.
                    self.assertEqual(rewritten[1], command[:3] + ['--doc'] + command[3:] + ['--profile', 'agent'])
                    docs += 1
                else:
                    self.assertEqual(len(rewritten), 1)
        self.assertEqual(docs, 2)

    def test_totals_count_libtest_and_nextest_logs_alike(self):
        log = ['     Running unittests src/lib.rs (target/debug/deps/x-0123)',
               # A test that re-runs its own binary as a child prints the child's result first.
               'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.0s',
               'test result: ok. 5 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 1.0s',
               '   Doc-tests x',
               'test result: ok. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.0s',
               '\x1b[32;1m     Summary\x1b[0m [  12.345s] 126 tests run: 120 passed (3 slow), 2 failed, '
               '1 timed out, 4 skipped',
               '     Summary [   1.0s] 8/10 tests run: 8 passed, 0 skipped']
        self.assertEqual(shards.totals(log), dict(passed=134, failed=4, ignored=6))
        # A child's lines in nextest's captured failure output (0.9.146
        # headers), after a cargo-test section, count nowhere and leave the
        # section's count; an indented `Running` there opens no section.
        for header in ('  stdout ───', '── stdout ──', '+ cargo nextest run --no-fail-fast --profile ci -p x --bins'):
            log = ['+ cargo test --no-fail-fast -p x --doc',
                   '     Running unittests src/lib.rs (target/debug/deps/x-0123)',
                   'test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.0s',
                   header,
                   '         Running unittests src/lib.rs (target/debug/deps/x-0123)',
                   '    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.0s',
                   '  stderr ───',
                   '     Summary [   1.0s] 7 tests run: 4 passed, 1 failed, 1 exec failed, 1 timed out, 0 skipped']
            self.assertEqual(shards.totals(log), dict(passed=104, failed=3, ignored=0), header)

    @ANY_LIB_ENTRY
    def test_totals_count_only_ignored_tests_in_a_filtered_lib_lane(self):
        # lib-0 under nextest: the other parts' 5260 tests are skipped too.
        log = ['+ cargo test -p aida-cli-lib --lib -- --list --format terse',
               '# lib-0: 40 module filters, 5260 tests filtered out',
               '+ cargo nextest run --no-fail-fast --profile ci --no-tests warn -p aida-cli-lib --lib -- a:: b::',
               '    Starting 4006 tests across 1 binary (5262 tests skipped)',
               '     Summary [ 300.0s] 4006 tests run: 4006 passed, 5262 skipped']
        self.assertEqual(shards.totals(log), dict(passed=4006, failed=0, ignored=2))
        # The cargo-test lane prints the same marker; libtest counts filtered
        # tests apart from ignored ones, so it takes nothing off.
        log[2:] = ['+ cargo test --no-fail-fast -p aida-cli-lib --lib -- a:: b::',
                   '     Running unittests src/lib.rs (target/debug/deps/aida_cli_lib-0123)',
                   'test result: ok. 4006 passed; 0 failed; 2 ignored; 0 measured; 5260 filtered out; finished in 9.0s']
        self.assertEqual(shards.totals(log), dict(passed=4006, failed=0, ignored=2))
        names = ['a::one', 'b::two', 'b::three', 'c::four']
        with patch.object(shards, 'lib_test_names', return_value=names), \
                patch.object(shards, 'run_watched', return_value=WATCHED_OK), \
                patch('sys.stdout', new_callable=io.StringIO) as out:
            shards.main(['--shard', 'lib-1'])
        marker = next(line for line in out.getvalue().splitlines() if line.startswith('# lib-1'))
        excluded = len(names) - len(shards.matched(shards.lib_parts(names, {}, 3)[1], names))
        self.assertEqual(shards.FILTERED_RE.search(marker).group(1), str(excluded))

    def test_each_nextest_invocation_keeps_its_own_junit_report(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = pathlib.Path(tmp) / 'nextest' / shards.NEXTEST_PROFILE / 'junit.xml'
            report.parent.mkdir(parents=True)
            self.assertIsNone(shards.keep_junit(tmp, 'rest', 0))
            for index in range(3):
                report.write_text(f'<run {index}/>')
                self.assertEqual(shards.keep_junit(tmp, 'rest', index).name, f'junit-rest-{index}.xml')
            self.assertFalse(report.exists())
            self.assertEqual(sorted(p.read_text() for p in report.parent.glob('junit-*.xml')),
                             ['<run 0/>', '<run 1/>', '<run 2/>'])

    # trace:TASK-1988 | ai:claude
    def test_nextest_gates_the_test_lanes(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        self.assertNotIn('nextest-shadow', workflow['jobs'])
        steps = {s.get('name'): s for s in workflow['jobs']['build']['steps']}
        run = steps['Run tests']
        self.assertNotIn('continue-on-error', run)
        self.assertIn('--runner nextest --shard "${{ matrix.shard }}"', run['run'])
        install = steps['Install cargo-nextest']
        self.assertEqual(install['if'], run['if'])
        self.assertRegex(install['uses'], r'^taiki-e/install-action@[0-9a-f]{40}$')
        self.assertRegex(install['with']['tool'], r'^cargo-nextest@\d+\.\d+\.\d+$')
        budget = steps['Test time budget']['run']
        self.assertIn('--junit target/nextest/ci/junit-*.xml', budget)
        self.assertNotIn('--lane', budget)
        self.assertIn('target/nextest/ci/junit-*.xml', steps['Upload test timings']['with']['path'])
        config = tomllib.loads((ROOT / '.config/nextest.toml').read_text())['profile'][shards.NEXTEST_PROFILE]
        self.assertEqual(config['retries'], 0)
        self.assertFalse(config['fail-fast'])
        self.assertEqual(config['slow-timeout']['period'], '10s')
        self.assertEqual(config['junit']['path'], 'junit.xml')
        nextest = tomllib.loads((ROOT / '.config/nextest.toml').read_text())
        self.assertEqual(nextest['test-groups']['serial'], {'max-threads': 1})
        # The whole list is pinned in order: nextest takes a setting from the
        # first override that matches, so an earlier one could undo a later one.
        # - serial_override, task_1283_protocol_cli: one test at a time.
        # - relay_override, the three-SHA AIDA-sized contract: CPU-heavy, so it
        #   reserves the pool and may exceed the ordinary kill.
        # - retention_override, story_1843_c2_session_end_retention: it scans all
        #   writers on the machine, so writers of other tests would invalidate its
        #   positive control. It reserves the pool but keeps the ordinary timeout.
        # - two_node_override, the two-node ship, watch and train test: it runs
        #   close to the ordinary kill, so it gets 300 s and shares the pool.
        # trace:TASK-3232 BUG-2927 BUG-2977 | ai:claude
        relay_test = 'aida_sized_relay_native_statuses_reach_required_pr_and_train_gates'
        relay_override = {
            'filter': f'test({relay_test})',
            'threads-required': 'num-test-threads',
            'slow-timeout': {'period': '10s', 'terminate-after': 54},
        }
        retention_override = {
            'filter': 'package(aida-cli) & binary(story_1843_c2_session_end_retention)',
            'threads-required': 'num-test-threads',
        }
        two_node_test = ('gate::review_publication::entry_tests::'
                         'two_node_ship_watch_rework_and_train_entry_points')
        two_node_override = {
            'filter': f'package(aida-cli-lib) & test(={two_node_test})',
            'slow-timeout': {'period': '10s', 'terminate-after': 30},
        }
        serial_override = {
            'filter': 'package(aida-cli) & binary(task_1283_protocol_cli)',
            'test-group': 'serial',
        }
        self.assertEqual(config['overrides'],
                         [serial_override, retention_override, relay_override, two_node_override])
        # No budget entry may outlast nextest's kill: it would never be reached.
        kill = 10 * config['slow-timeout']['terminate-after']
        budgets = tomllib.loads((ROOT / 'scripts/test-time-budget.toml').read_text())['budget']
        self.assertTrue(budgets)
        relay_key = f'aida-cli-lib forge::commit_ci::tests::{relay_test}'
        self.assertEqual(budgets[relay_key], 480)
        two_node_key = f'aida-cli-lib {two_node_test}'
        self.assertEqual(budgets[two_node_key], 280)
        kills = {key: 10 * override['slow-timeout']['terminate-after']
                 for key, override in ((relay_key, relay_override), (two_node_key, two_node_override))}
        for name, budget in budgets.items():
            with self.subTest(budget=name):
                self.assertLessEqual(budget, kills.get(name, kill))

    # trace:TASK-4308 | ai:codex
    @ANY_BINARY
    def test_missing_nextest_falls_back_locally_and_fails_in_ci(self):
        packages = [dict(name='aida-cli', targets=[target('one'), target('two')]),
                    dict(name='aida-cli-lib', targets=[dict(target('lib', 'lib'), doctest=True)])]
        metadata = json.dumps(dict(packages=[dict(p, id=p['name']) for p in packages],
                                   workspace_members=['aida-cli', 'aida-cli-lib'], target_directory='t'))
        for ci, expected_status, ran in (('', 0, 'test'), ('true', 1, None)):
            stdout = io.StringIO()
            stderr = io.StringIO()
            with self.subTest(ci=ci), patch.dict(shards.os.environ, {'CI': ci}), \
                    patch.object(shards.subprocess, 'check_output', return_value=metadata), \
                    patch.object(shards, 'union_problems', return_value=([], [])), \
                    patch.object(shards, 'nextest_installed', return_value=False), \
                    patch.object(shards, 'run_watched', return_value=WATCHED_OK) as call, \
                    redirect_stdout(stdout), redirect_stderr(stderr):
                self.assertEqual(shards.main(['--shard', 'cli-0', '--runner', 'nextest']), expected_status)
                self.assertEqual(call.call_args.args[0][1] if call.called else None, ran)
                if ci:
                    expected_error = '::error::cargo-nextest is not installed; the test lanes run under it\n'
                    self.assertTrue(stderr.getvalue() == expected_error,
                                    'CI did not emit exactly the missing-nextest error line')
                else:
                    self.assertFalse('::error::' in stderr.getvalue(), 'local fallback emitted a workflow error')
                    self.assertIn('running the same selections under cargo test', stdout.getvalue())

    def test_lib_weights_read_nextest_junit(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = pathlib.Path(tmp) / 'junit-lib-0-0.xml'
            report.write_text(
                '<testsuites><testsuite name="aida-cli-lib">'
                '<testcase name="a::x" time="1.25"/><testcase name="a::y" time="2.0"/>'
                '<testcase name="b::z" time="0.04"/></testsuite>'
                '<testsuite name="aida-cli::journey"><testcase name="a::w" time="9"/></testsuite>'
                '</testsuites>')
            self.assertEqual(shards.lib_weights([str(report)], 4), ['"a" = 3.2'])

    def test_root_guard_detects_loose_files_and_directories(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            subprocess.run(['git', 'init', '-q', tmp], check=True)
            (root / 'file').write_text('tracked')
            subprocess.run(['git', '-C', tmp, 'add', 'file'], check=True)
            self.assertEqual(shards.check_root(root), 0)
            # trace:BUG-2384 | ai:claude — capture the guard's `::error::`
            # line: printed raw, GitHub turns it into a run annotation
            # ("left untracked root entries: stray/") even on a green run.
            (root / 'leak').write_text('oops')
            with patch('sys.stderr', new_callable=io.StringIO) as err:
                self.assertEqual(shards.check_root(root), 1)
            self.assertIn('leak', err.getvalue())
            (root / 'leak').unlink()
            (root / 'stray').mkdir()
            (root / 'stray' / 'file').write_text('oops')
            with patch('sys.stderr', new_callable=io.StringIO) as err:
                self.assertEqual(shards.check_root(root), 1)
            self.assertIn('stray/', err.getvalue())

    def test_store_guard_accepts_an_actual_attached_store(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        body = next(s['run'] for s in workflow['jobs']['build']['steps']
                    if 'git -C .aida-store reset --hard' in s.get('run', ''))
        guard = body[body.index('if ['):body.index('\nBASE=')]
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            def git(*args):
                return subprocess.run(['git', '-C', tmp, *args], check=True, capture_output=True)
            git('init', '-q')
            (root / 'sentinel').write_text('main checkout')
            git('add', 'sentinel')
            git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
                '-c', 'core.hooksPath=/dev/null', 'commit', '-qm', 'fixture')
            git('update-ref', 'refs/remotes/origin/aida-store', 'HEAD')
            git('worktree', 'add', '--detach', '.aida-store', 'HEAD')
            result = subprocess.run(['bash', '-e', '-c', guard], cwd=tmp, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((root / 'sentinel').read_text(), 'main checkout')

    def test_both_store_guards_refuse_plain_directory_without_reset(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        bodies = [s['run'] for s in workflow['jobs']['build']['steps']
                  if 'git -C .aida-store reset --hard' in s.get('run', '')]
        self.assertEqual(len(bodies), 2)
        for body in bodies:
            guard = body[body.index('          if '):] if '          if ' in body else body[body.index('if ['):]
            guard = guard[:guard.index('\nBASE=')]
            with tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                subprocess.run(['git', 'init', '-q', tmp], check=True)
                (root / '.aida-store').mkdir()
                result = subprocess.run(['bash', '-e', '-c', guard], cwd=tmp, capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('not an attached git worktree', result.stdout)
                self.assertNotIn('reset', result.stderr)


class TallyTest(unittest.TestCase):
    def test_old_and_sharded_runs_count_test_steps_not_aggregate(self):
        spec = importlib.util.spec_from_file_location('ci_tally', ROOT / 'scripts/ci-flake-tally.py')
        tally = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tally)
        def job(name, result, ident=1):
            return dict(name=name, id=ident, steps=[] if result is None else [dict(name='Run tests', conclusion=result)])
        cases = [
            ([job('Build (ubuntu-latest)', 'success')], ('pass', [])),
            ([job('Build (ubuntu-latest)', None), job('CI (lib)', 'success'), job('CI (rest)', 'failure', 2)], ('fail', [2])),
            ([job('Build (ubuntu-latest)', None)] + [job(f'CI ({lane})', 'skipped') for lane in shards.SHARDS], ('docs-only', [])),
            ([job('CI (lib)', 'success'), job('CI (rest)', 'skipped', 2)], ('incomplete', [])),
            ([job(f'CI ({lane})', 'success') for lane in shards.SHARDS] + [job('CI (gates)', 'skipped'), job('CI (contracts)', 'skipped')], ('pass', [])),
            ([job(f'CI ({lane})', 'success') for lane in ('lib', 'cli-0', 'cli-1', 'rest')], ('pass', [])),
            ([job(f'CI ({lane})', 'success') for lane in ('lib-0', 'lib-1', 'cli-0', 'cli-1', 'rest')], ('pass', [])),
            ([job(f'CI ({lane})', 'success') for lane in ('lib-0', 'cli-0', 'cli-1', 'rest')], ('incomplete', [])),
            ([job(f'CI ({lane})', 'success') for lane in ('lib-0', 'lib-1', 'cli-0', 'cli-1', 'rest', 'sandbox')],
             ('incomplete', [])),
            ([job('CI (lib)', 'failure'), job('CI (rest)', 'failure', 2)], ('fail', [1, 2])),
        ]
        for jobs, expected in cases:
            with patch.object(tally, 'gh_json', return_value={'jobs': jobs}):
                self.assertEqual(tally.classify({'id': 123}), expected)

    # trace:TASK-1988 | ai:claude
    def test_failing_tests_names_libtest_and_nextest_failures(self):
        spec = importlib.util.spec_from_file_location('ci_tally', ROOT / 'scripts/ci-flake-tally.py')
        tally = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tally)
        log = b"\n".join([
            b"2026-10-20T18:40:00.1Z test a::b ... FAILED",
            b"2026-10-20T18:40:01.1Z         FAIL [   0.204s] (  3/120) aida-cli::journey slow::one",
            b"2026-10-20T18:40:02.1Z      TIMEOUT [ 180.002s] aida-cli-lib x::hangs",
            b"2026-10-20T18:40:03.1Z         FAIL [   0.204s] aida-cli::journey slow::one",
            b"2026-10-20T18:40:03.1Z         PASS [   0.204s] aida-cli::journey fine",
        ])
        with patch.object(tally, 'gh_raw', return_value=log):
            names, _ = tally.failing_tests(1)
        self.assertEqual(names, ['a::b', 'aida-cli-lib x::hangs', 'aida-cli::journey slow::one'])


if __name__ == '__main__':
    unittest.main()
