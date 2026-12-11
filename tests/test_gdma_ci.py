# trace:STORY-2606 | ai:codex
import importlib.util
import io
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch

import yaml


ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("gdma_ci", ROOT / "ci/gdma/run-upstream.py")
adapter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(adapter)
sources_spec = importlib.util.spec_from_file_location("gdma_sources", ROOT / "ci/gdma/check-sources.py")
sources = importlib.util.module_from_spec(sources_spec)
sources_spec.loader.exec_module(sources)
# The reviewed producers of the path-filter and selection outputs, in order.
# trace:STORY-2695 | ai:claude
SELECTION = [step for step in yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
             ['jobs']['build']['steps'] if step.get('id') in ('paths', 'changes')]


class ExpressionTests(unittest.TestCase):
    def test_boolean_and_string_values(self):
        context = adapter.context("gates", True)
        self.assertTrue(adapter.condition("matrix.shard == 'gates' && runner.os == 'Linux'", context))
        self.assertEqual(adapter.condition("${{ matrix.shard == 'gates' && '1' || '' }}", context), "1")
        self.assertFalse(adapter.condition("matrix.shard == 'contracts'", context))
        self.assertTrue(adapter.condition("!cancelled() && (true || false)", context))

    def test_string_comparisons_ignore_case(self):
        current = adapter.context("gates", True)
        self.assertTrue(adapter.condition("matrix.shard == 'GATES'", current))
        self.assertFalse(adapter.condition("runner.os != 'LINUX'", current))
        self.assertTrue(adapter.condition("startsWith(runner.os, 'LIN')", current))

    def test_context_uses_injected_gitlab_environment(self):
        current = adapter.context("gates", True, environ={
            "CI_PIPELINE_SOURCE": "merge_request_event",
            "CI_MERGE_REQUEST_DIFF_BASE_SHA": "a" * 40,
            "CI_COMMIT_BEFORE_SHA": "b" * 40,
        })
        self.assertEqual(current["github.event_name"], "pull_request")
        self.assertEqual(current["github.event.pull_request.base.sha"], "a" * 40)
        self.assertEqual(current["github.event.before"], "b" * 40)

    def test_prefix_function(self):
        self.assertTrue(adapter.condition("startsWith(matrix.shard, 'lib-')", adapter.context("lib-0", True)))

    def test_unknown_inputs_fail_closed(self):
        for expression in ("secrets.TOKEN", "unknown()", "true; echo unsafe", "(true", "true + false"):
            with self.subTest(expression=expression), self.assertRaises(ValueError):
                adapter.condition(expression, adapter.context("gates", True))

    def test_shell_substitution_preserves_variable_quoting(self):
        self.assertEqual(adapter.shell('git fetch origin "${{ github.base_ref }}"'),
                         'git fetch origin "${GDMA_BASE_REF}"')
        with self.assertRaises(ValueError):
            adapter.shell("echo ${{ secrets.TOKEN }}")

    def test_docs_and_metadata_only_changes(self):
        result = subprocess.CompletedProcess([], 0, stdout=b'docs/a.txt\0README.md\0.gitignore\0LICENSE\0')
        with patch.object(adapter.subprocess, "run", return_value=result):
            self.assertFalse(adapter.full_ci("base"))
        result.stdout += b'ci/gdma/prepare.sh\0'
        with patch.object(adapter.subprocess, "run", return_value=result):
            self.assertTrue(adapter.full_ci("base"))

    def test_every_current_ci_expression_and_shell_is_supported(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        job = workflow['jobs']['build']
        for lane in ('lib-0', 'lib-1', 'cli-0', 'cli-1', 'rest', 'gates', 'contracts'):
            for full in (True, False):
                for failed in (True, False):
                    context = adapter.context(lane, full, failed)
                    adapter.validate_job(job, context)
                    adapter.step_environment(job, context, {})
                    for step in job['steps']:
                        with self.subTest(lane=lane, full=full, name=step.get('name')):
                            adapter.condition(step.get('if', 'true'), context)
                            adapter.step_environment(step, context, {})
                            if 'uses' in step:
                                self.assertIn(step['uses'].split('@')[0], adapter.ACTIONS)
                            elif step.get('name') == adapter.SELECT_STEP['name']:
                                self.assertEqual(step, adapter.SELECT_STEP)
                            elif 'run' in step and step.get('name') not in adapter.INSTALL_STEPS:
                                command = adapter.shell(step['run'])
                                references = set(adapter.RUNNER_REFERENCE.findall(command))
                                if step.get('if') == "runner.environment == 'self-hosted'":
                                    references -= adapter.SELF_HOSTED_ONLY_VARIABLES
                                self.assertLessEqual(references, adapter.RUNNER_VARIABLES)

    # trace:STORY-2672 | ai:codex
    def test_guarded_routing_is_closed_and_gitlab_uses_hosted_setup(self):
        import copy
        job = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']
        current = adapter.context('lib-0', True)
        self.assertEqual(current['runner.environment'], 'github-hosted')
        adapter.validate_job(job, current)
        # Includes a TRAIN job asking for the MAIN class label and a route
        # that drops the class label altogether. trace:STORY-2695 | ai:claude
        for runner in ('self-hosted', ['self-hosted', 'Linux'],
                       job['runs-on'].replace('"aida-dell1","TRAIN"', '"aida-dell1","MAIN"'),
                       job['runs-on'].replace(',"TRAIN"]', ']'),
                       job['runs-on'].replace("needs.tier.outputs.dell1 == 'MAIN'", 'true')):
            self.assertNotEqual(runner, job['runs-on'])
            changed = copy.deepcopy(job)
            changed['runs-on'] = runner
            with self.subTest(runner=runner), self.assertRaises(ValueError):
                adapter.validate_job(changed, current)
        setup = next(step for step in job['steps'] if step.get('name') == 'Install Linux dependencies')
        self.assertTrue(adapter.condition(setup['if'], current))
        probe = next(step for step in job['steps'] if step.get('name') == 'Verify self-hosted prerequisites')
        self.assertFalse(adapter.condition(probe['if'], current))

    # trace:STORY-2672 | ai:codex
    def test_job_environment_refuses_unavailable_contexts(self):
        for context in ('runner.environment', 'steps.probe.outputs.value', 'env.VALUE', 'job.status'):
            job = {'env': {'VALUE': '${{ ' + context + ' }}'}, 'steps': []}
            with self.subTest(context=context), self.assertRaises(ValueError):
                adapter.validate_job(job, adapter.context('lib-0', True))

    def test_hosted_adapter_environment_does_not_require_live_bwrap(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        job = workflow['jobs']['build']
        for lane in job['strategy']['matrix']['shard']:
            current = adapter.context(lane, True)
            environment = adapter.step_environment(workflow, current, {})
            environment = adapter.step_environment(job, current, environment)
            self.assertNotIn('AIDA_REQUIRE_BWRAP_LIVE', environment)
            for step in job['steps']:
                if adapter.condition(step.get('if', 'true'), current):
                    self.assertNotIn('AIDA_REQUIRE_BWRAP_LIVE',
                                     adapter.step_environment(step, current, environment))
                    self.assertNotIn('>> "$GITHUB_ENV"', step.get('run', ''))

    # trace:BUG-2922 | ai:claude
    def test_every_current_package_install_is_mapped(self):
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        installs = [step for step in workflow['jobs']['build']['steps']
                    if any(tool in step.get('run', '') for tool in ('apt-get', 'apt-install.sh'))]
        self.assertTrue(any('apt-install.sh' in step['run'] for step in installs))
        for step in installs:
            with self.subTest(name=step.get('name')):
                self.assertIn(step.get('name'), adapter.INSTALL_STEPS)

    # trace:BUG-2922 | ai:claude
    def test_unmapped_install_through_the_apt_helper_is_refused(self):
        current = adapter.context('gates', True)
        for command in ('scripts/ci/apt-install.sh jq', './scripts/ci/apt-install.sh jq',
                        'bash scripts/ci/apt-install.sh jq',
                        '"$GITHUB_WORKSPACE/scripts/ci/apt-install.sh" jq'):
            step = {'name': 'Install a new tool', 'run': command}
            with self.subTest(command=command):
                with self.assertRaisesRegex(ValueError, 'Unmapped upstream image installation step'):
                    adapter.validate_job({'steps': [step]}, current)
                adapter.validate_job({'steps': [{**step, 'name': 'Install awk engines'}]}, current)

    def test_live_probe_maps_only_known_host_preparation(self):
        step = {"name": "Live bwrap OS-wrap confinement gate", "run":
                "sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 || true\n"
                "echo probe"}
        self.assertEqual(adapter.step_command(step), "echo probe")
        step['run'] += "\nsudo unexpected"
        with self.assertRaises(ValueError):
            adapter.validate_job({'steps': [step]}, adapter.context('gates', True))

    def test_unavailable_baseline_selects_full_ci(self):
        with patch.object(adapter.subprocess, "run", side_effect=
                          subprocess.CalledProcessError(128, ["git", "diff"])):
            self.assertTrue(adapter.full_ci("a" * 40))

    def test_missing_baseline_object_in_real_clone_selects_full_ci(self):
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["git", "init", "--quiet", directory], check=True)
            subprocess.run(["git", "-c", "user.name=Fixture", "-c",
                            "user.email=fixture@example.invalid", "-c", "core.hooksPath=/dev/null",
                            "commit", "--quiet", "--allow-empty", "-m", "baseline"],
                           cwd=directory, check=True)
            with patch.object(adapter, "ROOT", Path(directory)):
                self.assertTrue(adapter.full_ci("a" * 40))



class ExecutionTests(unittest.TestCase):
    def run_workflow(self, steps, lane="gates", full=True, before="a" * 40, job_settings=None, stale=False,
                     environ=None, guard=None):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        workflows = root / ".github/workflows"
        workflows.mkdir(parents=True)
        workflow = {"env": {"GLOBAL_VALUE": "global"}, "jobs": {"build": {
            "strategy": {"matrix": {"shard": ["gates"]}},
            "env": {"JOB_VALUE": "${{ matrix.shard }}"}, "steps": steps}}}
        workflow["jobs"]["build"].update(job_settings or {})
        if stale:
            for name in (".ci-artifacts/old.xml", "target/nextest/ci/junit-old.xml",
                         "target/test-run.log", "target/test-timings.json",
                         "target/changed-files.txt", "target/cargo-timings/old.html",
                         "target/ci-summary.md"):
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("stale")
        (workflows / "ci.yml").write_text(yaml.safe_dump(workflow))
        if isinstance(guard, Path):
            (root / "guard.sh").symlink_to(guard)
        elif guard:
            (root / "guard.sh").write_text('#!/bin/sh\necho "$1" >> calls\n' + guard)
            (root / "guard.sh").chmod(0o755)
        environ = environ or ({"GDMA_STEP_GUARD": "guard.sh"} if guard else {})
        with patch.object(adapter, "ROOT", root), \
                patch.object(adapter, "full_ci", return_value=full):
            code = adapter.main(["--lane", lane], environ={
                "CI_COMMIT_BEFORE_SHA": before, "CI_PIPELINE_SOURCE": "push", **environ})
        return code, root

    # trace:TASK-3896 | ai:codex
    def test_hosted_steps_refuse_self_hosted_variables(self):
        for condition in ("true", "runner.environment == 'self-hosted' || true"):
            for variable in ("GITHUB_WORKSPACE", "GITHUB_ENV"):
                with self.subTest(condition=condition, variable=variable):
                    with self.assertRaisesRegex(ValueError, f"Unsupported runner variables: {variable}"):
                        self.run_workflow([{"if": condition, "run": f'echo "${variable}"'}])

    # trace:BUG-2668 | ai:codex
    def test_github_apt_cache_setup_is_skipped_on_gitlab(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
        job = workflow["jobs"]["build"]
        names = {"Prepare Linux dependency cache", "Restore Linux dependency archives",
                 "Install Linux dependencies", "Save Linux dependency archives"}
        steps = [step for step in job["steps"] if step.get("name") in names]
        self.assertEqual({step["name"] for step in steps}, names)
        with patch.object(adapter.subprocess, "Popen", wraps=subprocess.Popen) as spawn:
            code, _ = self.run_workflow(SELECTION + steps, job_settings={"env": job["env"]})
        self.assertEqual(code, 0)
        spawn.assert_not_called()

    def test_bug_2903_restore_and_save_use_the_prepare_outputs(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
        steps = {step.get("name"): step for step in workflow["jobs"]["build"]["steps"]}
        prepare = steps["Prepare Linux dependency cache"]
        restore = steps["Restore Linux dependency archives"]
        save = steps["Save Linux dependency archives"]
        outputs = f"steps.{prepare['id']}.outputs"
        self.assertEqual(restore["with"], {
            "path": "/var/cache/apt/archives/*.deb",
            "key": f"${{{{ {outputs}.cache-key }}}}",
            "restore-keys": f"${{{{ {outputs}.cache-prefix }}}}",
        })
        self.assertEqual(save["with"], {key: restore["with"][key] for key in ("path", "key")})
        cache_hit = f"steps.{restore['id']}.outputs.cache-hit"
        self.assertIn("github.ref == 'refs/heads/main'", save["if"])
        self.assertIn(f"{cache_hit} != 'true'", save["if"])
        for ref in ("refs/heads/main", "refs/pull/123/merge", "refs/heads/feature"):
            for hit in ("true", "false", ""):
                with self.subTest(ref=ref, hit=hit):
                    current = adapter.context("gates", True)
                    current.update({"github.ref": ref, cache_hit: hit})
                    self.assertEqual(adapter.condition(save["if"], current),
                                     ref == "refs/heads/main" and hit != "true")

    def test_bug_2903_fast_jobs_restore_the_build_cache_without_saving(self):
        jobs = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
        build_restore = next(step for step in jobs["build"]["steps"]
                             if step.get("uses", "").startswith("actions/cache/restore@"))
        for job, install_name in (("fast-gates", "Install source guard dependencies"),
                                  ("fast-compile", "Install compile dependencies")):
            with self.subTest(job=job):
                steps = jobs[job]["steps"]
                prepare = next(step for step in steps if step.get("name") == "Prepare Linux dependency cache")
                cache_steps = [step for step in steps if step.get("uses", "").startswith("actions/cache")]
                self.assertEqual(len(cache_steps), 1)
                restore, = cache_steps
                install = next(step for step in steps if step.get("name") == install_name)
                self.assertLess(steps.index(prepare), steps.index(restore))
                self.assertLess(steps.index(restore), steps.index(install))
                prefix = f"${{{{ steps.{prepare['id']}.outputs.cache-prefix }}}}"
                self.assertEqual(restore["uses"], "actions/cache/restore@v4")
                self.assertEqual(restore["with"], {"path": build_restore["with"]["path"],
                                                   "key": prefix, "restore-keys": prefix})
                self.assertIs(prepare["continue-on-error"], True)
                self.assertIs(restore["continue-on-error"], True)
                self.assertEqual(restore.get("timeout-minutes"), 2)
                # The GitLab adapter rejects continue-on-error, so check routing in YAML.
                self.assertNotIn("if", install)

    def test_failed_command_skips_ordinary_steps_but_runs_cleanup_and_collects_junit(self):
        code, root = self.run_workflow([
            {"run": 'test "$GLOBAL_VALUE/$JOB_VALUE/$STEP_VALUE" = global/gates/step; exit 1',
             "env": {"STEP_VALUE": "step"}},
            {"run": "touch should-not-exist"},
            {"if": "!cancelled()", "run": "mkdir -p target/nextest/ci; printf '<testsuites/>' > target/nextest/ci/junit-gates.xml"},
        ])
        self.assertEqual(code, 1)
        self.assertFalse((root / "should-not-exist").exists())
        self.assertEqual((root / ".ci-artifacts/nextest/ci/junit-gates.xml").read_text(), "<testsuites/>")

    def test_shell_context_and_summary_are_available(self):
        code, root = self.run_workflow([{"run":
            'test "$GDMA_LANE/$GDMA_EVENT_NAME/$GITHUB_EVENT_NAME" = gates/push/push; '
            'test -d "$RUNNER_TEMP"; test -w "$RUNNER_TEMP"; '
            'echo temp > "$RUNNER_TEMP/probe"; '
            'printf "%s" "$RUNNER_TEMP" > runner-temp-path; '
            'echo summary >> "$GITHUB_STEP_SUMMARY"'}])
        self.assertEqual(code, 0)
        self.assertEqual((root / ".ci-artifacts/ci-summary.md").read_text(), "summary\n")
        runner_temp = Path((root / "runner-temp-path").read_text())
        self.assertEqual(runner_temp.parent, root / "target")
        self.assertEqual((runner_temp / "probe").read_text(), "temp\n")

    def test_runner_inputs_are_supplied_and_temp_is_fresh_per_job(self):
        with patch.object(adapter.subprocess, "Popen", wraps=subprocess.Popen) as spawn:
            code, root = self.run_workflow([{"run": "true"}])
            self.assertEqual(code, 0)
            first = spawn.call_args.kwargs['env']
            self.assertLessEqual(adapter.RUNNER_VARIABLES, first.keys())
            with patch.object(adapter, "ROOT", root):
                self.assertEqual(adapter.main(["--lane", "gates"], environ={}), 0)
            second = spawn.call_args.kwargs['env']
            self.assertNotEqual(first['RUNNER_TEMP'], second['RUNNER_TEMP'])
            self.assertTrue(Path(second['RUNNER_TEMP']).is_dir())

    def test_merge_request_supplies_pr_event_to_shell_guards(self):
        # trace:TASK-3785 | ai:codex
        code, root = self.run_workflow([{
            "run": 'test "$GITHUB_EVENT_NAME" = push'}])
        self.assertEqual(code, 0)
        with patch.object(adapter, "ROOT", root), \
                patch.object(adapter, "full_ci", return_value=True), \
                patch.object(adapter.subprocess, "Popen", wraps=subprocess.Popen) as spawn:
            # A stale inherited GitHub value must not bypass a GitLab MR guard.
            code = adapter.main(["--lane", "gates"], environ={
                "CI_PIPELINE_SOURCE": "merge_request_event",
                "GITHUB_EVENT_NAME": "push"})
        self.assertEqual(spawn.call_args.kwargs['env']['GITHUB_EVENT_NAME'],
                         'pull_request')
        self.assertEqual(code, 1)  # The push-only assertion must now refuse.

    def test_new_branch_without_baseline_runs_full_ci(self):
        code, root = self.run_workflow(SELECTION + [
            {"if": "steps.changes.outputs.full_ci == 'true'", "run": "touch full-ci-ran"},
        ], full=False, before="0" * 40)
        self.assertEqual(code, 0)
        self.assertTrue((root / "full-ci-ran").exists())

    def test_unknown_lane_is_refused_before_execution(self):
        with patch.object(adapter.subprocess, "Popen") as run:
            with self.assertRaises(ValueError):
                self.run_workflow([{"run": "true"}], lane="unknown")
            run.assert_not_called()

    def test_docs_only_does_not_run_full_ci_step(self):
        code, root = self.run_workflow(SELECTION + [
            {"if": "steps.changes.outputs.full_ci == 'true'", "run": "exit 1"},
            {"run": "touch docs-guard-ran"},
        ], full=False)
        self.assertEqual(code, 0)
        self.assertTrue((root / "docs-guard-ran").exists())

    def test_unsupported_later_input_refuses_before_first_command(self):
        for step in ({"uses": "unmapped/action@v1"},
                     {"if": "false", "run": "echo ${{ secrets.TOKEN }}"},
                     {"run": "true", "continue-on-error": True},
                     {"run": "true", "shell": "python"},
                     {"run": "true", "env": {"VALUE": "prefix-${{ secrets.TOKEN }}"}},
                     {"if": "false", "run": "sudo echo unmapped"},
                     {"run": "apt-get install new-package"},
                     {"run": 'echo "$RUNNER_UNKNOWN"'},
                     {"run": 'echo "${GITHUB_UNKNOWN:-}"'}):
            with self.subTest(step=step), patch.object(adapter.subprocess, "Popen") as run:
                with self.assertRaises(ValueError):
                    self.run_workflow([{"run": "touch premature"}, step])
                run.assert_not_called()

    # trace:STORY-2695 | ai:claude
    def test_selection_outputs_need_exactly_one_reviewed_producer_in_order(self):
        import copy
        paths, select = SELECTION
        self.assertEqual((paths['id'], select['id']), ('paths', 'changes'))
        reader = {"if": "steps.changes.outputs.full_ci == 'true'", "run": "touch premature"}
        renamed = dict(copy.deepcopy(select), name='Another selector')
        unconditional = {key: value for key, value in paths.items() if key != 'if'}
        other_action = dict(copy.deepcopy(paths), uses='actions/checkout@v5')
        early_reader = dict(copy.deepcopy(paths), env={
            'VALUE': "${{ steps.changes.outputs.full_ci }}"})
        cases = {
            'removed selector': [paths, reader],
            'removed path filter': [select, reader],
            'both removed': [reader],
            'selector after reader': [paths, reader, select],
            'path filter after selector': [select, paths, reader],
            'two selectors': [paths, select, select, reader],
            'two path filters': [paths, paths, select, reader],
            'unreviewed selector': [paths, renamed, reader],
            'selector id on a command': [paths, {"id": "changes", "run": "true"}, reader],
            'path filter also on dell1': [unconditional, select, reader],
            'paths id on another action': [other_action, select, reader],
            'path filter reads the selector': [early_reader, select, reader],
        }
        for name, steps in cases.items():
            with self.subTest(case=name), patch.object(adapter.subprocess, "Popen") as run:
                with self.assertRaises(ValueError):
                    self.run_workflow(copy.deepcopy(steps))
                run.assert_not_called()
        code, root = self.run_workflow(copy.deepcopy([paths, select, reader]))
        self.assertEqual(code, 0)
        self.assertTrue((root / "premature").exists())

    def test_real_workflow_refuses_once_its_selector_is_removed(self):
        import copy
        job = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['build']
        current = adapter.context('lib-0', True)
        adapter.validate_job(job, current)
        for removed in ('paths', 'changes'):
            changed = copy.deepcopy(job)
            changed['steps'] = [step for step in job['steps'] if step.get('id') != removed]
            self.assertEqual(len(changed['steps']), len(job['steps']) - 1)
            with self.subTest(removed=removed), self.assertRaises(ValueError):
                adapter.validate_job(changed, current)

    def test_unsupported_job_settings_refuse_before_first_command(self):
        settings = [{key: value} for key, value in (
            ("container", "image"), ("services", {}), ("if", "false"),
            ("continue-on-error", True), ("needs", ["other"]),
            ("runs-on", "windows-latest"), ("defaults", {"working-directory": "elsewhere"}),
        )]
        settings += [{"strategy": {"matrix": {"shard": ["gates"], key: value}}}
                     for key, value in (("include", []), ("exclude", []),
                                        ("unknown", []), ("os", ["windows-latest"]))]
        settings.append({"strategy": {"matrix": {"shard": ["gates"]}, "max-parallel": 2}})
        for job_settings in settings:
            with self.subTest(settings=job_settings), patch.object(adapter.subprocess, "Popen") as run:
                with self.assertRaises(ValueError):
                    self.run_workflow([{"run": "touch premature"}], job_settings=job_settings)
                run.assert_not_called()

    def test_failure_before_tests_cannot_collect_previous_run_artifacts(self):
        code, root = self.run_workflow([{"run": "exit 1"}], stale=True)
        self.assertEqual(code, 1)
        self.assertEqual(list((root / ".ci-artifacts").rglob("*")), [])
        self.assertFalse((root / "target/nextest/ci/junit-old.xml").exists())
        self.assertFalse((root / "target/test-run.log").exists())
        self.assertFalse((root / "target/ci-summary.md").exists())
        # GitLab after_script collection must not resurrect old reports either.
        with patch.object(adapter, "ROOT", root):
            self.assertEqual(adapter.main(["--collect"], environ={}), 0)
        self.assertEqual(list((root / ".ci-artifacts").rglob("*")), [])

    def test_timeout_kills_grandchildren_before_cleanup_and_collection(self):
        code, root = self.run_workflow([
            {"run": "mkdir -p target/nextest/ci; "
             "(sleep 1; echo late > target/nextest/ci/junit-late.xml) & wait",
             "timeout-minutes": 0.005},
            {"if": "always ()", "run": "sleep 1.2; touch cleanup-ran"},
        ])
        self.assertEqual(code, 1)
        self.assertTrue((root / "cleanup-ran").exists())
        self.assertFalse((root / "target/nextest/ci/junit-late.xml").exists())
        self.assertFalse((root / ".ci-artifacts/nextest/ci/junit-late.xml").exists())

    # trace:TASK-4380 | ai:claude
    def assert_gone(self, pids):
        command = ["cat", *(f"/proc/{pid}/cmdline" for pid in pids)]  # Empty for a zombie.
        deadline = time.monotonic() + 5
        while (left := subprocess.run(command, capture_output=True).stdout) and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertEqual(left, b"")

    def test_unset_or_empty_settings_change_no_command_or_environment(self):
        empty = dict.fromkeys(("GDMA_STEP_GUARD", "GDMA_PROFILE_DEBUG", "GDMA_RUNNER_TEMP_PARENT"), "")
        step = {"run": "true", "env": {"CARGO_PROFILE_DEV_DEBUG": "0"}}
        for extra in ({}, empty):
            with patch.object(adapter.subprocess, "Popen", wraps=subprocess.Popen) as spawn:
                _, root = self.run_workflow([step], environ=extra)
                self.assertEqual(Path(spawn.call_args.kwargs["env"].pop("RUNNER_TEMP")).parent, root / "target")
                spawn.assert_called_once_with(
                    ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", "true"],
                    cwd=root, stdin=subprocess.DEVNULL, start_new_session=True, env={
                        "CI_COMMIT_BEFORE_SHA": "a" * 40, "CI_PIPELINE_SOURCE": "push", **extra, **step["env"],
                        "GDMA_LANE": "gates", "GDMA_BASE_REF": "main", "GDMA_EVENT_NAME": "push",
                        "GITHUB_EVENT_NAME": "push", "GLOBAL_VALUE": "global", "JOB_VALUE": "gates",
                        "GITHUB_STEP_SUMMARY": str(root / "target/ci-summary.md")})

    def test_invalid_settings_are_refused_by_name_before_any_step(self):
        guards = ("missing.sh", ".github", ".github/workflows/ci.yml", "/bin/sh", "../" * 30 + "bin/sh", "guard.sh")
        for name, value in [*(("GDMA_STEP_GUARD", guard) for guard in guards), ("GDMA_PROFILE_DEBUG", "2"),
                            ("GDMA_RUNNER_TEMP_PARENT", "."), ("GDMA_RUNNER_TEMP_PARENT", "/missing/x")]:
            with self.subTest(name=name, value=value), patch.object(adapter, "clean_artifacts") as clean:
                with self.assertRaisesRegex(ValueError, name):  # guard.sh links to the outside.
                    self.run_workflow([{"run": "true"}], environ={"GDMA_STEP_GUARD": "", name: value},
                                      guard=Path("/bin/sh"))
                clean.assert_not_called()  # It comes before every step.

    def test_profile_and_temp_parent_win_over_the_defaults(self):
        with tempfile.TemporaryDirectory() as parent:
            _, root = self.run_workflow([{
                "run": 'echo "$CARGO_PROFILE_DEV_DEBUG $CARGO_PROFILE_TEST_DEBUG $RUNNER_TEMP" > seen',
                "env": {"CARGO_PROFILE_DEV_DEBUG": "0"}}], environ={
                    "GDMA_PROFILE_DEBUG": "line-tables-only", "GDMA_RUNNER_TEMP_PARENT": parent})
            *profiles, temp = (root / "seen").read_text().split()
            self.assertEqual(profiles + [str(Path(temp).parent)], ["line-tables-only"] * 2 + [parent])

    def run_refused(self, step, guard):
        with patch.object(adapter, "collect_artifacts", wraps=adapter.collect_artifacts) as collect, \
                patch.object(adapter.sys, "stderr", io.StringIO()) as errors:
            code, root = self.run_workflow([{"name": "held", "run": step}, {"run": "touch later"},
                                            {"if": "always()", "run": "touch later"}], guard=guard)
        self.assertEqual(code, 1)
        collect.assert_called_once_with()
        self.assertFalse((root / "later").exists())
        return root, errors.getvalue()

    def test_guard_refusal_kills_the_step_group_and_ends_the_job(self):
        started = time.monotonic()
        with patch.object(adapter, "GUARD_INTERVAL", 0.2):
            root, errors = self.run_refused(
                "sleep 60 & echo $$ $! > pids; sleep 60",
                '[ "$1" = 0 ] && exit 0\nuntil [ -s pids ]; do sleep 0.05; done\n'
                "printf 'first\\n\\033disk full\\n\\n' >&2; exit 7\n")
        self.assertLess(time.monotonic() - started, 30)
        self.assert_gone(pids := (root / "pids").read_text().split())
        self.assertEqual((root / "calls").read_text().split(), ["0", pids[0]])
        self.assertEqual(errors, "Step guard refused: held: guard exit code 7: disk full\n")

    def test_refusal_or_hang_before_the_start_runs_no_step(self):
        self.run_refused("touch later", "exit 3\n")
        with patch.object(adapter, "GUARD_LIMIT", 2):
            root, errors = self.run_refused("touch later", "sleep 60 & echo $$ $! > pids; wait\n")
        self.assertIn("longer than 2 seconds", errors)
        self.assert_gone((root / "pids").read_text().split())

    def test_agreeing_guard_keeps_the_result_and_the_timeout_of_a_step(self):
        ends = "until [ -e asked ]; do sleep 0.05; done; exit "
        for step, guard, expected, ran in ((ends + "0", 0, 0, ["next", "always"]), (ends + "3", 0, 1, ["always"]),
                                           (ends + "0", 1, 1, []), ("sleep 60", 0, 1, ["always"])):
            with self.subTest(step=step, guard=guard), patch.object(adapter, "GUARD_INTERVAL", 0.2):
                code, root = self.run_workflow([
                    {"run": step, "timeout-minutes": 0.02 if step == "sleep 60" else 1},
                    {"run": "touch next"}, {"if": "always()", "run": "touch always"}],
                    guard=f'[ "$1" = 0 ] && exit 0\ntouch asked; sleep 0.5; exit {guard}\n')
                self.assertEqual((code, [n for n in ("next", "always") if (root / n).exists()]), (expected, ran))

    def test_literal_jobs_match_upstream_lane_set(self):
        config = yaml.safe_load((ROOT / ".gitlab/ci/gdma.yml").read_text())
        workflow = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
        lanes = workflow["jobs"]["build"]["strategy"]["matrix"]["shard"]
        self.assertEqual({name for name in config if not name.startswith(".")},
                         {f"gdma-ci: [{lane}]" for lane in lanes})
        for lane in lanes:
            job = config[f"gdma-ci: [{lane}]"]
            self.assertEqual(job["variables"]["GDMA_LANE"], lane)
            self.assertEqual(job["extends"], ".gdma-job")
        self.assertEqual(config[".gdma-job"]["variables"]["GIT_STRATEGY"], "clone")
        self.assertEqual(config[".gdma-job"]["image"], "$GDMA_CI_IMAGE")
        self.assertEqual(config[".gdma-job"]["tags"], ["$GDMA_RUNNER_TAG"])
        self.assertEqual(config[".gdma-job"]["rules"], [{"if":
            '$CI_PIPELINE_SOURCE == "push" && $GDMA_CI_IMAGE && $GDMA_RUNNER_TAG '
            '&& $CI_COMMIT_BRANCH =~ /^ci\\/[1-9][0-9]*$/'}])


class SourceTests(unittest.TestCase):
    def test_remote_policy_accepts_https_and_ssh(self):
        for remote in ("https://token@gitlab.example.invalid/group/repo.git",
                       "git@gitlab.example.invalid:group/repo.git"):
            sources.check_remote(remote, "gitlab.example.invalid")
        with self.assertRaises(ValueError) as error:
            sources.check_remote("https://secret@other.invalid/repo", "gitlab.example.invalid")
        self.assertNotIn("secret", str(error.exception))

    def test_registry_policy_uses_exact_host_and_path_boundary(self):
        approved = "https://packages.example.invalid/repository/npm/"
        sources.check_registry(approved, approved)
        sources.check_registry(approved + "pkg/-/pkg.tgz", approved, artifact=True)
        for url in ("http://packages.example.invalid/repository/npm/",
                    "https://packages.example.invalid/repository/npm-evil/pkg.tgz",
                    "https://secret@packages.example.invalid/repository/npm/pkg.tgz",
                    "https://other.invalid/repository/npm/pkg.tgz"):
            with self.subTest(url=url), self.assertRaises(ValueError):
                sources.check_registry(url, approved, artifact=True)

    def test_cargo_canonical_identity_requires_configured_replacement(self):
        approved = "https://packages.example.invalid/repository/cargo/"
        config = {"source": {"crates-io": {"replace-with": "mirror"},
                             "mirror": {"registry": "sparse+" + approved}}}
        lock = {"package": [{"source": "registry+https://github.com/rust-lang/crates.io-index"}]}
        sources.check_cargo(config, lock, "gitlab.example.invalid", approved)
        for invalid in ({}, {"source": {"crates-io": {"replace-with": "missing"}}}):
            with self.assertRaises(ValueError):
                sources.check_cargo(invalid, lock, "gitlab.example.invalid", approved)
        with self.assertRaises(ValueError):
            sources.check_cargo(config, {"package": [{"source": "git+https://other.invalid/repo"}]},
                                "gitlab.example.invalid", approved)

    def test_npm_downloads_cannot_escape_configured_registry(self):
        approved = "https://packages.example.invalid/repository/npm/"
        sources.check_npm({"packages": {"pkg": {"resolved": approved + "pkg/-/pkg.tgz"}}},
                          "gitlab.example.invalid", approved)
        with self.assertRaises(ValueError):
            sources.check_npm({"packages": {"pkg": {"resolved": "https://other.invalid/pkg.tgz"}}},
                              "gitlab.example.invalid", approved)


if __name__ == "__main__":
    unittest.main()
