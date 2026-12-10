"""Checked ratchet selection and negative controls. trace:STORY-2833 | ai:codex"""
import importlib.util
import json
from pathlib import Path
import unittest
import contextlib
from functools import partial
import io
import signal
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('structural_selection', ROOT / 'tests/test_ci_structural_guards.py')
selection = importlib.util.module_from_spec(spec)
spec.loader.exec_module(selection)


# Credential-routing and time-flag classification source guards; FAST, the lane
# pre-push gate and the integration-tip check must all run them (trace:STORY-2833 | ai:claude).
GUARDS = ('task_2001_every_host_remote_call_routes_its_credentials',
          'every_time_bound_flag_is_classified')
REQUIRED = {
    ('aida-cli-lib', 'story_1888_gate_paths'),
    ('aida-cli-lib', 'story_1728_command_registry_tests'),
    ('aida-cli-lib', 'bug_1985_host_status_guard'),
    ('aida-cli', 'checked_in_audit_'),
} | {('aida-cli-lib', guard) for guard in GUARDS}


def names(text):
    return set(selection.TEST.findall(selection._mask.mask_rust(text)))


def load_runner():
    spec = importlib.util.spec_from_file_location('ratchet_runner', ROOT / 'scripts/check-ratchets.py')
    runner = importlib.util.module_from_spec(spec)
    with patch.object(sys, 'path', [str(ROOT / 'scripts'), *sys.path]):
        spec.loader.exec_module(runner)
    return runner


class RatchetSet(unittest.TestCase):
    # trace:BUG-2871 | ai:codex
    def test_runner_reports_resource_breach_with_command(self):
        runner = load_runner()
        command = [sys.executable, '-c', 'import time; time.sleep(4)']
        for env, elapsed, meminfo, cause in (
            ({'AIDA_CI_MEM_FLOOR_MIB': '768'}, 0,
             lambda: {'MemAvailable': 500, 'MemTotal': 16384}, 'under the 768 MiB floor for 3 samples'),
            ({'AIDA_CI_TEST_DEADLINE_SECS': '1320'}, 1321, dict, 'past its 1320s budget'),
        ):
            with self.subTest(cause=cause), contextlib.redirect_stdout(io.StringIO()), \
                    contextlib.redirect_stderr(io.StringIO()) as error, \
                    patch.object(runner, 'run_watched', partial(runner.run_watched, period=0.02)):
                watch = runner.ResourceWatch('Ratchet set', env, lambda: 0, meminfo)
                watch.clock = lambda: elapsed
                start = time.monotonic()
                with self.assertRaises(SystemExit) as failed:
                    runner.run(command, watch=watch)
                self.assertLess(time.monotonic() - start, 2)
                self.assertEqual(failed.exception.code, 1)
                self.assertIn(f'::error::CI (Ratchet set: {" ".join(command)}):', error.getvalue())
                self.assertIn(cause, error.getvalue())

    def test_child_completion_after_deadline_is_a_timeout(self):
        runner = load_runner()
        now = [0]
        watch = runner.ResourceWatch('Ratchet set', {'AIDA_CI_TEST_DEADLINE_SECS': '2'}, lambda: now[0])
        now[0] = 1
        self.assertEqual(watch.poll_interval(5), 1)

        def stream(output):
            with output:
                self.assertEqual(output.read(), 'done\n')
            now[0] = 3  # Completion wins the wakeup race with the watchdog.

        with patch.object(watch, 'poll_interval', return_value=5), contextlib.redirect_stderr(io.StringIO()):
            code, _, cause = runner.run_watched([sys.executable, '-c', 'print("done")'], ROOT, watch,
                                                stream=stream, stdout=subprocess.PIPE, text=True)
        self.assertEqual(code, 0)
        self.assertIn('deadline: command finished after 3s', cause or '')

    # trace:BUG-2871 | ai:claude
    def test_between_poll_oom_requires_the_commands_cgroup(self):
        runner = load_runner()
        resource_watch = sys.modules[runner.run_watched.__module__]
        with tempfile.TemporaryDirectory() as directory:
            vmstat, events = Path(directory) / 'vmstat', Path(directory) / 'memory.events'
            for bumped, exit_code in ((vmstat, 101), (vmstat, -signal.SIGKILL), (events, 101), (events, -signal.SIGKILL)):
                with self.subTest(bumped=bumped.name, exit_code=exit_code):
                    vmstat.write_text('oom_kill 8\n')
                    events.write_text('oom_kill 8\n')
                    update = f'open({str(bumped)!r}, "w").write("oom_kill 9\\n")\n'
                    terminate = 'os.kill(os.getpid(), signal.SIGKILL)' if exit_code < 0 else 'raise SystemExit(101)'
                    command = [sys.executable, '-c', 'import os, signal\n' + update + terminate]
                    watch = runner.ResourceWatch('Ratchet set', {'AIDA_CI_MEM_FLOOR_MIB': '768'})
                    with patch.object(resource_watch, 'oom_kills', lambda path=vmstat, real=resource_watch.oom_kills: real(path)), \
                            patch.object(resource_watch, 'cgroup_memory_events', lambda pid: events), \
                            contextlib.redirect_stderr(io.StringIO()) as error:
                        code, _, cause = runner.run_watched(command, ROOT, watch, label='Ratchet set: test child')
                    self.assertEqual(code, exit_code)
                    breach = bumped == events  # A VM-wide rise or a bare SIGKILL keeps a FULL shard going.
                    self.assertEqual(cause is not None, breach)
                    expected = ('::error::CI (Ratchet set: test child): memory exhausted' if breach else
                                '::warning::CI (Ratchet set: test child): killed by SIGKILL, cause unknown')
                    self.assertIn(expected, error.getvalue()) if breach or exit_code < 0 else None

    def test_confirmed_third_low_sample_survives_a_clean_exit(self):
        runner = load_runner()
        resource_watch = sys.modules[runner.run_watched.__module__]
        threading = resource_watch.threading
        third, done_set, calls = threading.Event(), threading.Event(), []
        # run_watched's own `done` event reports when the main thread sets it.
        Done = type('Done', (threading.Event,), {'set': lambda self: (threading.Event.set(self), done_set.set())})

        def meminfo():
            calls.append(1)
            if len(calls) == 3:  # The third low sample is taken; the child exits 0 meanwhile.
                third.set(), done_set.wait(5)
            return {'MemAvailable': 1, 'MemTotal': 16384}

        watch = runner.ResourceWatch('Ratchet set', {'AIDA_CI_MEM_FLOOR_MIB': '768'}, meminfo=meminfo)
        with patch.object(resource_watch, 'threading', type('T', (), {'Event': Done, 'Thread': threading.Thread})), \
                contextlib.redirect_stderr(io.StringIO()):
            code, _, cause = runner.run_watched([sys.executable, '-c', 'print(1)'], ROOT, watch, period=0.01,
                                                stream=lambda output: (third.wait(5), output.read()),
                                                stdout=subprocess.PIPE, text=True)
        self.assertEqual((code, 'under the 768 MiB floor for 3 samples' in (cause or '')), (0, True))

    def test_unarmed_runner_keeps_its_process_group(self):
        runner = load_runner()
        command = [sys.executable, '-c', 'import os, time; assert os.getpgrp() != os.getpid(); time.sleep(0.15)']
        for env in ({}, {'AIDA_CI_MEM_FLOOR_MIB': '0', 'AIDA_CI_TEST_DEADLINE_SECS': '0'}):
            with self.subTest(env=env), patch('os.killpg') as kill, contextlib.redirect_stdout(io.StringIO()), \
                    patch.object(runner, 'run_watched', partial(runner.run_watched, period=0.02)):
                runner.run(command, watch=runner.ResourceWatch('Ratchet set', env, meminfo=lambda: {'MemAvailable': 0}))
                kill.assert_not_called()

    # trace:BUG-2664 | ai:codex
    def test_runner_distinguishes_cargo_diff_skip_from_zero_tests(self):
        runner = load_runner()
        skip = ('cargo: no compile inputs changed; CI covers it (no changes vs origin/main). '
                'Skipped; pass --force-build to run anyway.')
        zero = 'test result: ok. 0 passed; 0 failed;'
        command = ['cargo', 'test', '-p', 'aida-ci-guards', '--lib']
        with tempfile.TemporaryDirectory() as directory:
            cargo = Path(directory) / 'cargo'
            cargo.touch()
            cargo.chmod(0o755)
            env = {'PATH': directory}
            for lines, code in (([skip], 0), ([zero], 0), ([skip, zero], 0),
                                (['warning: ' + skip], 0), ([skip], 7)):
                with self.subTest(lines=lines, code=code), contextlib.redirect_stdout(io.StringIO()) as output:
                    message = '\n'.join(lines)
                    cargo.write_text(f'#!{sys.executable}\nimport sys\nprint({message!r}, file=sys.stderr)\n'
                                     f'sys.exit({code})\n')
                    if lines == [skip] and code == 0:
                        runner.run(command, env=env, require_tests=True, expected_tests=3)
                        self.assertIn('ratchets: skipped cargo test -p aida-ci-guards --lib', output.getvalue())
                    else:
                        with self.assertRaises(SystemExit) as failed:
                            runner.run(command, env=env, require_tests=True, expected_tests=3)
                        self.assertEqual(failed.exception.code,
                                         code or 'ratchets: refusing a successful command with no executed tests')
                        self.assertNotIn('ratchets: skipped', output.getvalue())

    def test_runner_refuses_empty_filters_and_failed_children(self):
        runner = load_runner()
        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(SystemExit):
                runner.run([sys.executable, '-c', 'print("test result: ok. 0 passed; 0 failed;")'], require_tests=True)
            with self.assertRaises(SystemExit) as failed:
                runner.run([sys.executable, '-c', 'raise SystemExit(7)'])
            self.assertEqual(failed.exception.code, 7)
            with self.assertRaisesRegex(SystemExit, 'expected 2 executed tests, got 1'):
                runner.run([sys.executable, '-c', 'print("test result: ok. 1 passed; 0 failed;")'],
                           require_tests=True, expected_tests=2)
            runner.run([sys.executable, '-c', 'print("test result: ok. 1 passed; 0 failed;")'], require_tests=True)

    def test_checked_modules_do_not_silently_gain_or_lose_tests(self):
        manifest = json.loads((ROOT / 'scripts/ratchet-set.json').read_text())
        self.assertEqual(manifest['version'], 1)
        self.assertTrue(REQUIRED <= {(group['package'], group['filter']) for group in manifest['groups']})
        exclusions = json.loads(selection.EXCLUSIONS.read_text())
        chosen = {}
        for group in manifest['groups']:
            if group['scope'] == 'filter':
                for name in group['tests']:
                    self.assertIn(group['filter'], name, 'cargo filter must select every listed test')
            chosen.setdefault(group['source'], set()).update(group['tests'])
        # Compare every #[test] in a selected module, unfiltered: each needs a
        # selection here or a justified per-test disposition (trace:STORY-2833 | ai:claude).
        for source, listed in chosen.items():
            actual = names((ROOT / source).read_text())
            self.assertTrue(actual, source)
            self.assertEqual(listed - actual, set(), f'{source}: remove stale ratchet selections')
            disposed = {test.rsplit('::', 1)[1] for test in exclusions
                        if test.rsplit('::', 1)[0] == source}
            self.assertEqual(actual - listed - disposed, set(),
                             f'{source}: select each new test in scripts/ratchet-set.json or justify '
                             'it in scripts/ci-structural-exclusions.json')
        self.assertEqual(set(manifest['shared_modules']), selection.selected())
        for path, listed in manifest['shared_modules'].items():
            self.assertEqual(names((ROOT / path).read_text()), set(listed), path)
        covered = {group['source'] + '::' + name for group in manifest['groups']
                   for name in group['tests']}
        for test, reason in json.loads(selection.EXCLUSIONS.read_text()).items():
            if 'covered in FAST after compilation by scripts/ratchet-set.json' in reason:
                self.assertIn(test, covered, 'Application ratchet disposition lost its selection')

    def test_new_test_in_a_ratchet_module_requires_listing(self):
        source = ROOT / 'aida-cli-lib/src/tests/story_1888_gate_paths_tests.rs'
        original = Path.read_text

        def injected(path, *args, **kwargs):
            text = original(path, *args, **kwargs)
            if path == source:
                text += '\n#[test]\nfn new_unlisted_guard() {}\n'
            return text

        with patch.object(Path, 'read_text', injected):
            with self.assertRaisesRegex(AssertionError, 'new_unlisted_guard'):
                self.test_checked_modules_do_not_silently_gain_or_lose_tests()

    # trace:STORY-2833 | ai:claude
    def test_new_test_in_a_mixed_module_requires_selection_or_disposition(self):
        # The name matches no group filter; the old filtered comparison let it through.
        source = ROOT / 'aida-cli-lib/src/tests/bug_2398_codex_tool_env_tests.rs'
        original = Path.read_text

        def injected(path, *args, **kwargs):
            text = original(path, *args, **kwargs)
            return text + '\n#[test]\nfn new_unlisted_behavior() {}\n' if path == source else text

        with patch.object(Path, 'read_text', injected):
            with self.assertRaisesRegex(AssertionError, 'new_unlisted_behavior'):
                self.test_checked_modules_do_not_silently_gain_or_lose_tests()

    # trace:STORY-2833 | ai:claude
    def test_failing_credential_or_time_flag_ratchet_blocks_fast_and_integration_tip(self):
        manifest = json.loads((ROOT / 'scripts/ratchet-set.json').read_text())
        groups = {group['filter']: group for group in manifest['groups']}
        runner = load_runner()
        for test in GUARDS:
            group = groups[test]
            self.assertEqual((group['package'], group['target'], group['tests']),
                             ('aida-cli-lib', ['--lib'], [test]))
            seen = []

            def fake(command, env=None, require_tests=False, expected_tests=None, why=None, *, watch=None):
                seen.append(command)
                if command[-1] == test:
                    # The guard's cargo test exits non-zero, as on an injected failure.
                    raise SystemExit(101)

            with patch.object(runner, 'run', fake), patch.object(sys, 'argv', ['check-ratchets.py', '--profile', 'dev']):
                with self.assertRaises(SystemExit) as failed:
                    runner.main()
            self.assertEqual(failed.exception.code, 101, test)
            self.assertIn(['cargo', 'test', '--profile', 'dev', '-p', 'aida-cli-lib', '--lib', '--', test], seen)
        # Integration PRs (head `integration`, not `train/`) take FAST, whose
        # fast-compile job runs this runner (see test_fast_compile_and_preflight_run_the_same_set).
        tiers_spec = importlib.util.spec_from_file_location('ci_tiers', ROOT / 'tests/test_ci_tiers.py')
        tiers = importlib.util.module_from_spec(tiers_spec)
        tiers_spec.loader.exec_module(tiers)
        full = tiers.JOBS['tier']['steps'][0]['env']['FULL']
        for action in ('opened', 'synchronize', 'reopened'):
            self.assertEqual(tiers.render(full, action=action, head='integration'), 'False', action)
        self.assertEqual(tiers.JOBS['fast-compile']['if'], "needs.tier.outputs.full != 'true'")
        # The integration-tip check refuses to push when check-ratchets fails;
        # check-ci-fast builds nothing, so it runs this runner separately.
        # trace:BUG-2782 | ai:claude
        sync = (ROOT / 'scripts/integration-sync-main.sh').read_text()
        self.assertRegex(sync, r'(?m)^make check-ci-fast \|\| die "check-ci-fast failed.*NOT pushed')
        self.assertRegex(sync, r'(?m)^make check-ratchets \|\| die "check-ratchets failed.*NOT pushed')
        makefile = (ROOT / 'Makefile').read_text()
        self.assertRegex(makefile, r'(?m)^check-ci-compile: check-ratchets ')
        self.assertRegex(makefile, r'(?m)^check-ratchets:.*\n\t@python3 scripts/check-ratchets.py --manual auto$')

    # trace:TASK-3937 | ai:claude
    def test_only_set_names_an_unregistered_removed_or_colliding_test_without_building(self):
        runner = load_runner()
        module = ('#[cfg(test)]\nmod tests {\n    #[test]\n    fn guard_one() {}\n'
                  '    #[tokio::test(flavor = "current_thread")]\n    async fn guard_two() {}\n'
                  '    #[test]\n    #[ignore]\n    fn guard_slow() {}\n'
                  '    #[cfg(windows)]\n    #[test]\n    fn guard_windows() {}\n    // #[test] fn guard_comment() {}\n}\n')
        manifest = {'shared_modules': {'pkg/src/shared.rs': ['shared_guard']},
                    'groups': [{'package': 'pkg', 'target': ['--lib'], 'filter': 'ratchet::tests::',
                                'source': 'pkg/src/ratchet.rs', 'tests': ['guard_one', 'guard_two']}]}
        unlisted = 'runs under cargo but is not listed in scripts/ratchet-set.json'
        group = 'group ratchet::tests:: (pkg --lib): '
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def drift(**files):
                for path, text in files.items():
                    (root / path).parent.mkdir(parents=True, exist_ok=True)
                    (root / path).write_text(text)
                return runner.set_drift(manifest, root)

            self.assertEqual(drift(**{'aida-ci-guards/Cargo.toml': '[lib]\npath = "lib.rs"\n',
                                      'aida-ci-guards/lib.rs': '#[path = "../pkg/src/shared.rs"]\npub mod shared;\n',
                                      'pkg/Cargo.toml': '[package]\nname = "pkg"\n',
                                      'pkg/src/lib.rs': 'pub mod ratchet;\nmod other;\n',
                                      'pkg/src/shared.rs': '#[test]\nfn shared_guard() {}\n',
                                      'pkg/src/ratchet.rs': module,
                                      'pkg/src/other.rs': 'mod inner {\n    #[test]\n    fn unrelated() {}\n}\n'}), [])
            ratchet = 'pkg/src/ratchet.rs'
            # A fixture module gains an unregistered test: named by module and test.
            self.assertEqual(drift(**{ratchet: module.replace('{}\n', '{}\n    #[test]\n    fn guard_new() {}\n', 1)}),
                             [f'{group}pkg/src/ratchet.rs: test ratchet::tests::guard_new {unlisted}'])
            # Renamed: the listed name is gone and the new one is unlisted.
            self.assertEqual(drift(**{ratchet: module.replace('guard_two', 'guard_2')}), [
                f'{group}pkg/src/ratchet.rs: test ratchet::tests::guard_2 {unlisted}',
                f'{group}pkg/src/ratchet.rs: listed test guard_two is not a test cargo runs (removed, renamed or ignored?)'])
            # A test elsewhere whose path contains the filter is still run by cargo.
            self.assertEqual(drift(**{ratchet: module, 'pkg/src/other.rs': 'mod ratchet { mod tests {\n#[test]\n'
                                                                          'fn guard_one() {}\n} }\n'}),
                             [f'{group}pkg/src/other.rs: test other::ratchet::tests::guard_one {unlisted}'])
            # A macro-generated test cannot be counted from source, so it is refused.
            self.assertEqual(drift(**{'pkg/src/other.rs': '', ratchet: module + 'macro_rules! case {\n'
                                      '    ($n:ident) => { #[test] fn $n() {} };\n}\n'}),
                             ['pkg/src/ratchet.rs: a macro-generated test (line 15) cannot be checked from source; '
                              'write ratchet tests as plain #[test] fns'])
            self.assertEqual(drift(**{ratchet: module, 'pkg/src/shared.rs': '#[test]\nfn shared_guard() {}\n'
                                      '#[test]\nfn shared_new() {}\n'}),
                             [f'shared_modules (aida-ci-guards --lib): pkg/src/shared.rs: test shared::shared_new {unlisted}'])
        # The real manifest matches main, and the pre-push gate (fast tier, no cargo) runs the check.
        self.assertEqual(runner.set_drift(json.loads((ROOT / 'scripts/ratchet-set.json').read_text())), [])
        import yaml
        import tomllib
        steps = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']['steps']
        self.assertIn({'name': 'Ratchet-set manifest source check', 'if': "matrix.shard == 'gates'", 'timeout-minutes': 2,
                       'run': 'python3 scripts/check-ratchets.py --only-set'}, steps)
        tiers = tomllib.loads((ROOT / 'scripts/ci-gate-tiers.toml').read_text())['tiers']
        self.assertEqual(tiers['Ratchet-set manifest source check'], 'fast')

    def test_fast_compile_and_preflight_run_the_same_set(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        steps = workflow['jobs']['fast-compile']['steps']
        # Full debuginfo can exhaust the hosted VM here, and a step override would
        # bring it back or rebuild what cargo check built. trace:BUG-2871 | ai:claude
        self.assertEqual(workflow['jobs']['fast-compile']['env'], {'CARGO_PROFILE_DEV_DEBUG': 'line-tables-only'})
        self.assertFalse([step for step in steps if 'CARGO_PROFILE_DEV_DEBUG' in step.get('env', {})])
        compile_index = next(i for i, step in enumerate(steps)
                             if 'cargo check --profile dev --workspace --tests' in step.get('run', ''))
        ratchet_index = next(i for i, step in enumerate(steps) if step.get('name') == 'Ratchet set')
        self.assertGreater(ratchet_index, compile_index)
        self.assertEqual(steps[ratchet_index]['run'].strip().splitlines()[-1], 'python3 scripts/check-ratchets.py --profile dev')
        self.assertIn('"Ratchet set"', (ROOT / 'aida-cli-lib/src/implementer_preflight.rs').read_text())
        import tomllib
        config = tomllib.loads((ROOT / '.aida/config.toml').read_text())
        self.assertIn('Ratchet set', config['preflight']['guards'])
        makefile = (ROOT / 'Makefile').read_text()
        self.assertRegex(makefile, r'(?m)^check-ci-compile: check-ratchets ')
        self.assertIn('python3 scripts/check-ratchets.py', makefile)

    def test_ratchet_step_arms_hosted_memory_floor_and_early_deadline(self):
        import yaml
        jobs = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']
        job = jobs['fast-compile']
        start = job['steps'][0]
        self.assertEqual(start['name'], 'Start fast-compile budget clock')
        ratchet = next(step for step in job['steps'] if step.get('name') == 'Ratchet set')
        shards = next(step for step in jobs['build']['steps'] if step.get('name') == 'Run tests')
        self.assertEqual(ratchet.get('env', {}).get('AIDA_CI_MEM_FLOOR_MIB'), shards['env']['AIDA_CI_MEM_FLOOR_MIB'])
        self.assertLess(1320, ratchet['timeout-minutes'] * 60)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            # Run both workflow bodies with a synthetic monotonic clock and a
            # ratchet entry point that prints the budget it actually receives.
            for name, script in (
                ('cut', 'echo "$TEST_UPTIME"'),
                ('python3', 'test "$*" = "scripts/check-ratchets.py --profile dev" && echo "$AIDA_CI_TEST_DEADLINE_SECS"'),
            ):
                (path / name).write_text('#!/bin/bash\n' + script + '\n')
                (path / name).chmod(0o755)
            github_env = path / 'github_env'
            env = dict(PATH=directory, GITHUB_ENV=str(github_env), TEST_UPTIME='100')
            subprocess.run(['/bin/bash', '-e', '-c', start['run']], env=env, check=True, timeout=5)
            name, value = github_env.read_text().strip().split('=', 1)
            env[name] = value
            budget = (job['timeout-minutes'] - 1) * 60
            for elapsed, expected in ((300, 1320), (19 * 60, budget - 19 * 60), (budget, 0)):
                with self.subTest(elapsed=elapsed):
                    env['TEST_UPTIME'] = str(100 + elapsed)
                    result = subprocess.run(['/bin/bash', '-e', '-c', ratchet['run']], env=env,
                                            capture_output=True, text=True, timeout=5)
                    if expected:
                        self.assertEqual((result.returncode, result.stdout.strip()), (0, str(expected)))
                    else:
                        self.assertEqual(result.returncode, 1)
                        self.assertIn('Ratchet set: python3 scripts/check-ratchets.py --profile dev): deadline:',
                                      result.stderr)


if __name__ == '__main__':
    unittest.main()
