#!/usr/bin/env python3
"""Run ci.yml shell checks under GitLab.

trace:STORY-2606 | ai:codex
"""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

import yaml


ROOT = Path(__file__).resolve().parents[2]
TOKEN = re.compile(r"\s*(\|\||&&|==|!=|[!(),]|'[^']*'|[A-Za-z_][A-Za-z0-9_.-]*)")
INSTALL_STEPS = {
    "Install Rust toolchain", "Pin stable toolchain & verify cargo",
    "Install Linux dependencies", "Install zsh (shell-wrapper test matrix)",
    "Install awk engines", "Prepare Linux dependency cache",
}
# The adapter computes docs-only selection itself (`full_ci`) and supplies it as
# `steps.changes.outputs.full_ci`; the upstream step that publishes that output
# is validated byte-for-byte and never executed. trace:STORY-2695 | ai:claude
SELECT_STEP = {
    "name": "Select full or docs-only CI", "id": "changes",
    # trace:BUG-3095 | ai:codex
    "env": {
        "EVENT": "${{ github.event_name }}",
        "REF": "${{ github.ref }}",
        "RUNNER": "${{ runner.environment }}",
        "FULL_CI": "${{ steps.paths.outputs.full_ci }}",
        "INPUT_DOCS": "${{ steps.paths.outputs.input_docs }}",
    },
    "run": """full=true
if [[ "$EVENT $REF" != "push refs/heads/main" && "$RUNNER" != self-hosted && "$FULL_CI" == false && "$INPUT_DOCS" == false ]]; then
  full=false
fi
echo "full_ci=$full" >> "$GITHUB_OUTPUT"
""",
}
# Runner files only a dell1-only step may name; such a step never runs here.
SELF_HOSTED_ONLY_VARIABLES = {"GITHUB_ENV", "GITHUB_WORKSPACE"}
# Runner-owned shell inputs must be explicitly supplied, never inherited by accident.
# trace:STORY-2606 | ai:codex
RUNNER_VARIABLES = {"GITHUB_STEP_SUMMARY", "RUNNER_TEMP", "GITHUB_EVENT_NAME"}
RUNNER_REFERENCE = re.compile(r"\$\{?((?:RUNNER_|GITHUB_)[A-Za-z0-9_]+)")
ACTIONS = {
    "actions/checkout", "dorny/paths-filter", "dtolnay/rust-toolchain",
    "Swatinem/rust-cache", "taiki-e/install-action", "actions/upload-artifact",
    # GitLab uses its provisioned image and never executes GitHub cache actions.
    # trace:BUG-2668 | ai:codex
    "actions/cache/restore", "actions/cache/save",
}
ARTIFACT_PATTERNS = (
    "test-run.log", "test-timings.json", "changed-files.txt",
    "nextest/ci/junit-*.xml", "cargo-timings/*", "ci-summary.md",
)
SUBSTITUTIONS = {
    "matrix.shard": "${GDMA_LANE}",
    "github.base_ref": "${GDMA_BASE_REF}",
    "github.event_name": "${GDMA_EVENT_NAME}",
}
# Optional deployment settings. trace:TASK-4380 | ai:claude
PROFILE_DEBUG = ("none", "line-tables-only", "limited", "full")
GUARD_INTERVAL = 30
GUARD_LIMIT = 20


class GuardRefused(Exception):
    pass


class Expression:
    def __init__(self, text, context):
        text = text.strip()
        if text.startswith("${{") and text.endswith("}}"):
            text = text[3:-2].strip()
        self.tokens = []
        position = 0
        while position < len(text):
            match = TOKEN.match(text, position)
            if not match:
                raise ValueError(f"Unsupported workflow expression near {text[position:]!r}")
            self.tokens.append(match.group(1))
            position = match.end()
        self.position = 0
        self.context = context

    def take(self, token):
        if self.position < len(self.tokens) and self.tokens[self.position] == token:
            self.position += 1
            return True
        return False

    def require(self, token):
        if not self.take(token):
            raise ValueError(f"Expected {token!r} in workflow expression")

    def value(self):
        result = self.disjunction()
        if self.position != len(self.tokens):
            raise ValueError("Unexpected workflow expression tokens")
        return result

    def disjunction(self):
        result = self.conjunction()
        while self.take("||"):
            right = self.conjunction()
            result = result or right
        return result

    def conjunction(self):
        result = self.comparison()
        while self.take("&&"):
            right = self.comparison()
            result = right if result else result
        return result

    def comparison(self):
        result = self.atom()
        for operator in ("==", "!="):
            if self.take(operator):
                right = self.atom()
                # GitHub compares expression strings without regard to case.
                if isinstance(result, str) and isinstance(right, str):
                    result, right = result.lower(), right.lower()
                equal = result == right
                return equal if operator == "==" else not equal
        return result

    def atom(self):
        if self.take("!"):
            return not self.atom()
        if self.take("("):
            result = self.disjunction()
            self.require(")")
            return result
        if self.position >= len(self.tokens):
            raise ValueError("Incomplete workflow expression")
        token = self.tokens[self.position]
        self.position += 1
        if token.startswith("'"):
            return token[1:-1]
        if self.take("("):
            if token in {"cancelled", "always", "success"}:
                self.require(")")
                return self.context[token]
            if token == "startsWith":
                left = self.disjunction()
                self.require(",")
                right = self.disjunction()
                self.require(")")
                return str(left).lower().startswith(str(right).lower())
            raise ValueError(f"Unsupported workflow function {token}")
        if token not in self.context:
            raise ValueError(f"Unknown workflow context {token}")
        return self.context[token]


def condition(text, context):
    return Expression(text, context).value()


def shell(text):
    def substitute(match):
        key = match.group(1).strip()
        if key not in SUBSTITUTIONS:
            raise ValueError(f"Unsupported shell interpolation {key}")
        return SUBSTITUTIONS[key]
    return re.sub(r"\$\{\{(.*?)\}\}", substitute, text)


def step_command(step):
    command = shell(step["run"])
    if step.get("name") == "Live bwrap OS-wrap confinement gate":
        # Host namespace policy is provisioned by the administrator, like the
        # equivalent preparation in Install Linux dependencies. Keep the probe.
        command = command.replace(
            "sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 || true\n", "", 1)
    return command


def excludes(filters):
    rules = filters.get("full_ci")
    if (not isinstance(rules, list) or len(rules) < 2 or rules[0] != "**" or
            not all(isinstance(p, str) and re.fullmatch(r"!(?:\*\*/\*\.[\w-]+|[\w./-]+(?:/\*\*)?)", p)
                    for p in rules[1:])):
        raise ValueError("ci.yml: missing or unsupported full_ci excludes")
    return [p[1:] for p in rules[1:]]


def matches(path, rules):
    return any(path == rule or rule.endswith("/**") and path.startswith(rule[:-2])
               or rule.startswith("**/*.") and path.endswith(rule[4:]) for rule in rules)


def input_docs(step):
    """Validate the two upstream filters before interpreting their path syntax."""
    settings = step.get("with", {})
    filters = yaml.safe_load(settings.get("filters", ""))
    docs = filters.get("input_docs") if isinstance(filters, dict) else None
    if (step.get("id") != "paths" or
            settings.get("predicate-quantifier") != "some-with-excludes" or
            set(filters) != {"full_ci", "input_docs"} or
            not isinstance(docs, list) or not docs or
            not all(isinstance(p, str) and re.fullmatch(r"[\w./-]+(?:/\*\*)?", p) for p in docs)):
        raise ValueError("Unmapped upstream path-filter policy")
    excludes(filters)
    return docs


def full_ci(base, docs=(), skipped=None):
    try:
        result = subprocess.run(
            # Both names of a rename count: a document moved out of the inputs too.
            ["git", "diff", "--no-renames", "--name-only", "-z", f"{base}...HEAD"],
            cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True,
        )
    except subprocess.CalledProcessError:
        # Missing objects or merge bases must never suppress the suite.
        print("Baseline unavailable; selecting full CI", file=sys.stderr)
        return True
    paths = result.stdout.decode().split("\0")
    if skipped is None:
        workflow = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
        step, = (s for s in workflow["jobs"]["build"]["steps"] if s.get("id") == "paths")
        skipped = excludes(yaml.safe_load(step["with"]["filters"]))
    return any(path and (matches(path, docs) or not matches(path, skipped)) for path in paths)


def event_name(environ):
    return "pull_request" if environ.get("CI_PIPELINE_SOURCE") == "merge_request_event" else "push"


# trace:BUG-3160 | ai:codex
def base_branch(environ):
    return environ.get("CI_MERGE_REQUEST_TARGET_BRANCH_NAME") or environ.get("CI_DEFAULT_BRANCH", "main")


def context(lane, full, failed=False, environ=None):
    environ = {} if environ is None else environ
    return {
        "matrix.shard": lane, "runner.os": "Linux",
        "runner.environment": "github-hosted",
        "github.event_name": event_name(environ),
        "github.base_ref": base_branch(environ),
        "github.event.pull_request.base.sha": environ.get("CI_MERGE_REQUEST_DIFF_BASE_SHA", ""),
        "github.event.merge_group.base_sha": "",
        "github.event.before": environ.get("CI_COMMIT_BEFORE_SHA", ""),
        # GitLab has no GitHub ref or cache result. Validate the save guard
        # without treating a GitLab pipeline as a GitHub cache writer.
        "github.ref": "",
        # Only the dell1-only source step reads these. trace:STORY-2695 | ai:claude
        "github.sha": environ.get("CI_COMMIT_SHA", ""),
        "github.event.pull_request.head.sha": "",
        "steps.paths.outputs.input_docs": "true" if full else "false",
        "steps.paths.outputs.full_ci": "true" if full else "false",
        "steps.linux-dependency-cache.outputs.cache-hit": "",
        "steps.changes.outputs.full_ci": "true" if full else "false",
        "cancelled": False, "always": True, "success": not failed,
        "true": True, "false": False,
    }


def step_environment(step, current, parent):
    environment = parent.copy()
    for key, value in step.get("env", {}).items():
        if isinstance(value, str) and value.startswith("${{"):
            value = condition(value, current)
        if isinstance(value, str) and "${{" in value:
            raise ValueError("Unsupported embedded environment expression")
        environment[key] = str(value)
    return environment


def validate_job(job, current):
    # trace:STORY-2606 | ai:codex
    # Relay ci/<attempt> jobs always execute the full lane inventory. Accept
    # only the exact upstream tier gate, never arbitrary dependencies/policy.
    # trace:STORY-2735 | ai:codex
    if ("needs" in job or "if" in job) and not (
        job.get("needs") == "tier"
        and job.get("if") == "needs.tier.outputs.full == 'true'"
    ):
        raise ValueError("Unsupported upstream tier gate")
    if set(job) - {"needs", "if", "name", "runs-on", "defaults", "timeout-minutes", "env", "strategy", "steps"}:
        raise ValueError("Unsupported upstream job settings")
    strategy = job.get("strategy", {})
    if set(strategy) - {"fail-fast", "matrix"}:
        raise ValueError("Unsupported upstream strategy settings")
    matrix = strategy.get("matrix", {})
    if set(matrix) - {"os", "shard"}:
        raise ValueError("Unsupported upstream matrix settings")
    if matrix.get("os", ["ubuntu-latest"]) != ["ubuntu-latest"]:
        raise ValueError("Unsupported upstream matrix OS")
    # trace:STORY-2672 | ai:codex
    # GitLab always uses its provisioned image; accept only the reviewed GitHub
    # routing policy, never arbitrary runner expressions.
    guarded_runner = (
        "${{ contains(fromJSON('[\"lib-0\",\"lib-1\",\"cli-0\",\"cli-1\"]'), matrix.shard) && "
        "((needs.tier.outputs.dell1 == 'MAIN' && fromJSON('[\"self-hosted\",\"Linux\",\"X64\",\"aida-dell1\",\"MAIN\"]')) || "
        "(needs.tier.outputs.dell1 == 'TRAIN' && fromJSON('[\"self-hosted\",\"Linux\",\"X64\",\"aida-dell1\",\"TRAIN\"]'))) "
        "|| matrix.os }}")
    if job.get("runs-on", "${{ matrix.os }}") not in ("${{ matrix.os }}", guarded_runner):
        raise ValueError("Unsupported upstream runner")
    if set(job.get("defaults", {})) - {"run"}:
        raise ValueError("Unsupported upstream defaults")
    allowed = {"name", "id", "if", "run", "uses", "with", "env", "shell", "timeout-minutes"}
    # Job env is evaluated before a runner exists (GitHub context availability).
    job_context = {key: value for key, value in current.items()
                   if key.split(".")[0] in {"github", "needs", "strategy", "matrix",
                                            "vars", "secrets", "inputs"}}
    step_environment(job, job_context, {})
    if job.get("defaults", {}).get("run", {}) not in ({}, {"shell": "bash --noprofile --norc -e -o pipefail {0}"}):
        raise ValueError("Unsupported upstream run defaults")
    validate_selection(job["steps"])
    for step in job["steps"]:
        if set(step) - allowed:
            raise ValueError("Unsupported upstream step settings")
        condition(step.get("if", "true"), current)
        step_environment(step, current, {})
        if "uses" in step:
            action = step["uses"].split("@", 1)[0]
            if action not in ACTIONS:
                raise ValueError("Unmapped upstream action")
            if action == "dorny/paths-filter":
                input_docs(step)
        elif step.get("name") == SELECT_STEP["name"]:
            if step != SELECT_STEP:
                raise ValueError("Unmapped upstream full-CI selection step")
        elif "run" in step:
            if step.get("shell", "bash") not in {"bash", "bash --noprofile --norc -e -o pipefail {0}"}:
                raise ValueError("Unsupported upstream shell")
            command = step_command(step)
            if step.get("name") not in INSTALL_STEPS:
                # The apt helper installs packages however its path is spelled.
                # trace:BUG-2922 | ai:claude
                if re.search(r"\b(?:sudo|apt-get|apt-install\.sh)\b", command):
                    raise ValueError("Unmapped upstream image installation step")
                references = set(RUNNER_REFERENCE.findall(command))
                # This step never executes in the hosted-equivalent adapter.
                if step.get("if") == "runner.environment == 'self-hosted'":
                    references -= SELF_HOSTED_ONLY_VARIABLES
                unknown = references - RUNNER_VARIABLES
                if unknown:
                    raise ValueError(f"Unsupported runner variables: {', '.join(sorted(unknown))}")
        else:
            raise ValueError("Unmapped upstream step")


def validate_selection(steps):
    """Require one reviewed producer per selection output, before its readers.

    The adapter supplies `steps.paths.outputs.full_ci` and
    `steps.changes.outputs.full_ci` itself, so upstream must really define
    them: a reader with no producer, a second producer, or a producer after
    its first reader would make this adapter run steps GitHub would not.
    trace:STORY-2695 | ai:claude
    """
    def producers(name):
        return [index for index, step in enumerate(steps) if step.get("id") == name]

    def readers(name):
        # Every expression-bearing field: a condition, env, action input or command.
        return [index for index, step in enumerate(steps)
                if f"steps.{name}.outputs." in json.dumps(step, sort_keys=True)]

    for name in ("paths", "changes"):
        found, used = producers(name), readers(name)
        if len(found) > 1:
            raise ValueError(f"Upstream defines more than one {name} output producer")
        if used and not found:
            raise ValueError(f"Upstream reads {name} outputs that no step produces")
        if used and found[0] >= used[0]:
            raise ValueError(f"Upstream reads {name} outputs before their producer")
    for index in producers("changes"):
        if steps[index] != SELECT_STEP:
            raise ValueError("Unmapped upstream full-CI selection step")
    for index in producers("paths"):
        step = steps[index]
        if (step.get("uses", "").split("@", 1)[0] != "dorny/paths-filter" or
                step.get("if") != "runner.environment != 'self-hosted'"):
            raise ValueError("Unmapped upstream path-filter producer")


def clean_artifacts():
    """Remove previous-run reports before any command can fail or skip tests."""
    # trace:STORY-2606 | ai:codex
    destination = ROOT / ".ci-artifacts"
    if destination.exists():
        shutil.rmtree(destination)
    for pattern in ARTIFACT_PATTERNS:
        for source in (ROOT / "target").glob(pattern):
            if source.is_file():
                source.unlink()


def collect_artifacts():
    destination = ROOT / ".ci-artifacts"
    destination.mkdir(exist_ok=True)
    for pattern in ARTIFACT_PATTERNS:
        for source in (ROOT / "target").glob(pattern):
            if source.is_file():
                relative = source.relative_to(ROOT / "target")
                target = destination / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, target)


def deployment_settings(environ):
    """Return (guard, profile variables, temp parent); an empty value counts as not set."""
    guard = environ.get("GDMA_STEP_GUARD")
    if guard:
        try:
            # Check the resolved file, so that a link cannot lead outside.
            guard = (ROOT / guard).resolve(strict=True)
        except (OSError, RuntimeError, ValueError):
            raise ValueError("GDMA_STEP_GUARD does not exist") from None
        if not (guard.is_relative_to(ROOT.resolve()) and guard.is_file() and os.access(guard, os.X_OK)):
            raise ValueError("GDMA_STEP_GUARD is not an executable file inside the repository")
    profile = environ.get("GDMA_PROFILE_DEBUG")
    if profile and profile not in PROFILE_DEBUG:
        raise ValueError(f"GDMA_PROFILE_DEBUG must be one of {', '.join(PROFILE_DEBUG)}")
    parent = environ.get("GDMA_RUNNER_TEMP_PARENT")
    if parent and not (os.path.isabs(parent) and os.path.isdir(parent)):
        raise ValueError("GDMA_RUNNER_TEMP_PARENT is not an existing absolute directory")
    variables = ("CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG") if profile else ()
    return guard, dict.fromkeys(variables, profile), parent


def kill_group(process):
    """Kill the session of our own child, which must not be reaped yet."""
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait()


def ask_guard(guard, group, environment):
    """Return only if the guard agrees. trace:TASK-4380 | ai:claude"""
    try:
        # A file, not a pipe: a child the guard leaves behind cannot block us.
        with tempfile.TemporaryFile() as errors:
            process = subprocess.Popen(
                [str(guard), str(group)], cwd=ROOT, env=environment, stdin=subprocess.DEVNULL,
                stderr=errors, start_new_session=True)
            try:
                returncode = process.wait(timeout=GUARD_LIMIT)
                if returncode == 0:
                    return
                reason = f"guard exit code {returncode}"
            except subprocess.TimeoutExpired:
                kill_group(process)
                reason = f"guard ran longer than {GUARD_LIMIT} seconds"
            errors.seek(max(0, errors.seek(0, os.SEEK_END) - 8192))
            lines = errors.read(8192).decode(errors="replace").splitlines()
    except OSError as error:
        raise GuardRefused(f"guard could not run: {error.strerror}") from error
    lines = ["".join(filter(str.isprintable, line)).strip() for line in lines]
    raise GuardRefused(": ".join([reason, *[line[:300] for line in lines if line][-1:]]))


def wait_guarded(process, timeout, guard, environment):
    """Wait like process.wait(timeout), asking the guard after each slice."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            return process.wait(timeout=min(GUARD_INTERVAL, max(0, deadline - time.monotonic())))
        except subprocess.TimeoutExpired:
            if time.monotonic() >= deadline:
                raise
        ask_guard(guard, process.pid, environment)


def main(argv=None, environ=None):
    environ = dict(os.environ if environ is None else environ)
    parser = argparse.ArgumentParser()
    parser.add_argument("--lane", default=environ.get("GDMA_LANE", "gates"))
    parser.add_argument("--collect", action="store_true")
    args = parser.parse_args(argv)
    if args.collect:
        collect_artifacts()
        return 0
    workflow = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
    job = workflow["jobs"]["build"]
    lanes = job["strategy"]["matrix"]["shard"]
    if args.lane not in lanes:
        raise ValueError("Unknown CI lane")
    # Validate the complete input before any upstream command can have effects.
    for full in (True, False):
        for failed in (True, False):
            validate_job(job, context(args.lane, full, failed, environ))
    guard, profile, temp_parent = deployment_settings(environ)
    clean_artifacts()
    paths = next((s for s in job["steps"] if s.get("id") == "paths"), None)
    docs = input_docs(paths) if paths else ()
    skipped = excludes(yaml.safe_load(paths["with"]["filters"])) if paths else None
    full = True
    base_ref = base_branch(environ)
    if environ.get("CI_PIPELINE_SOURCE") == "merge_request_event":
        full = full_ci(f"origin/{base_ref}", docs, skipped)
    elif environ.get("CI_COMMIT_BRANCH") != environ.get("CI_DEFAULT_BRANCH", "main"):
        before = environ.get("CI_COMMIT_BEFORE_SHA", "")
        if re.fullmatch(r"[0-9a-f]{40}", before) and before != "0" * 40:
            full = full_ci(before, docs, skipped)
    # The default branch and pushes without a baseline run the full suite.
    environment = environ.copy()
    environment["GDMA_LANE"] = args.lane
    environment["GDMA_BASE_REF"] = base_ref
    environment["GDMA_EVENT_NAME"] = event_name(environ)
    # Match the expression context for PR guards in upstream run bodies.
    # trace:TASK-3785 | ai:codex
    environment["GITHUB_EVENT_NAME"] = event_name(environ)
    (ROOT / "target").mkdir(exist_ok=True)
    environment["GITHUB_STEP_SUMMARY"] = str(ROOT / "target/ci-summary.md")
    environment["RUNNER_TEMP"] = tempfile.mkdtemp(prefix="gdma-runner-", dir=temp_parent or ROOT / "target")
    environment.pop("AIDA_SESSION_ROLE", None)
    initial = context(args.lane, full, environ=environ)
    environment = step_environment(workflow, initial, environment)
    environment = step_environment(job, initial, environment)
    failed = False
    for step in job["steps"]:
        name = step.get("name", step.get("uses", "upstream step"))
        current = context(args.lane, full, failed, environ)
        expression = step.get("if", "true")
        selected = bool(condition(expression, current))
        # GitHub's status functions permit cleanup/reporting after an earlier failure.
        if failed and not re.search(r"\b(?:cancelled|always|success)\s*\(", expression):
            selected = False
        if not selected:
            continue
        if "uses" in step:
            action = step["uses"].split("@", 1)[0]
            if action not in ACTIONS:
                raise ValueError(f"Unmapped upstream action: {action}")
            continue
        if name in INSTALL_STEPS or name == SELECT_STEP["name"]:
            continue
        if "run" not in step:
            raise ValueError(f"Unmapped upstream step: {name}")
        print(f"\n=== {name} ===", flush=True)
        # Step subprocess caps are separate; GitLab enforces the whole-job 40m budget.
        timeout = step.get("timeout-minutes", job.get("timeout-minutes", 40)) * 60
        try:
            command = step_command(step)
            if guard:
                ask_guard(guard, 0, environment)  # No process group exists yet.
            process = subprocess.Popen(
                ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", command],
                cwd=ROOT, env={**step_environment(step, current, environment), **profile},
                stdin=subprocess.DEVNULL, start_new_session=True,
            )
            try:
                returncode = (wait_guarded(process, timeout, guard, environment)
                              if guard else process.wait(timeout=timeout))
            except subprocess.TimeoutExpired:
                # Kill descendants before cleanup/collection can observe late writes.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait()
                raise
            except GuardRefused:
                if process.poll() is None:
                    kill_group(process)
                raise
            failed = failed or returncode != 0
        except subprocess.TimeoutExpired:
            print(f"Timed out: {name}", file=sys.stderr)
            failed = True
        except GuardRefused as refusal:
            print(f"Step guard refused: {name}: {refusal}", file=sys.stderr)
            failed = True
            break  # Not even an always() step may run now.
    collect_artifacts()
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
