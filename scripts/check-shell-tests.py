"""Require a runnable workflow command or a current exception for every shell test.

A step is read from its first line on, as long as each line is one whole simple
command. What stands inside or after a condition, a loop, a function, a
here-document, a text over several lines or an `exit` counts as not run, so a
test there is named as missing: put its line higher up. NOT seen: `eval`, a
script that is called and calls the test (named as missing too), or something
else under the name of `bash`.
"""
# trace:TASK-4435 | ai:codex
from pathlib import Path
import re
import runpy
import shlex
import subprocess
import sys

import yaml


condition_can_run = runpy.run_path(
    str(Path(__file__).with_name("discover-python-tests.py"))
)["condition_can_run"]

KNOWN_RED = {
    "test_bug_1802_unauthorized_review.sh": "TASK-4435: hard-coded manifest in an old checkout",
    "test_bug_1810_store_trailer.sh": "TASK-4435: hard-coded hook in an old checkout",
    "test_bug_1809_is_ancestor_timeout.sh": "TASK-4435: reads .requirements[0] from a JSON list",
    "test_bug_1786_interactive_claim_phase.sh": "TASK-4435: interactive claim phase assertion fails",
    "test_task_1514_read_tolerant.sh": "TASK-4435: init runs outside a Git repository",
    "test_sweep_blob_tags.sh": "TASK-4435: the first store object need not be the test task",
    "test_bug238_edit_followups.sh": "TASK-4435: completing an approved task exits early",
    "test_aida_worker.sh": "TASK-4435: drain status lacks the Worker directives line",
}

# Credit standalone commands, including the batch step's failure bookkeeping.
COMMAND = re.compile(
    r'(?:(?:bash|sh)\s+|(?=\./))(?P<quote>["\x27]?)(?:\./)?tests/'
    r'(?P<name>test_[^/\s]+\.sh)(?P=quote)'
    r'(?:\s+\|\|\s+failed\+=\((?P=name)\))?(?:\s+#.*)?'
)


# The first word of a line after which a later line may not be run.
STOP = re.compile(
    r"(?:if|for|while|until|case|select|function|exit|exec|return|\{|\(|\[\[|\(\()(?=[\s;(]|$)"
    r"|[\w-]+\s*\(\)"
)


def simple_lines(body):
    """The lines before the first one that is not a whole simple command."""
    for line in map(str.strip, body.splitlines()):
        if not line or line.startswith("#"):
            continue
        try:
            shlex.split(line, comments=True)
        except ValueError:
            return
        if STOP.match(line) or "<<" in line or line.endswith(("\\", "&&", "||", "|", "{", "(", "then", "do")):
            return
        yield line


def routes(job):
    matrix = job.get("strategy", {}).get("matrix", {})
    if not isinstance(matrix, dict) or "exclude" in matrix:
        return set()
    shards = matrix.get("shard", [])
    if not isinstance(shards, list):
        return set()
    result = set()
    for shard in shards:
        check = f"matrix.shard == '{shard}'"
        result.add(check)
        full = "steps.changes.outputs.full_ci == 'true'"
        result.update((f"{check} && {full}", f"{check} && ({full})"))
    return result


def invocations(workflows):
    names = set()
    for path in workflows:
        workflow = yaml.load(path.read_text(), Loader=yaml.BaseLoader)
        for job in workflow["jobs"].values():
            if not condition_can_run(job.get("if", "true"), {"needs.tier.outputs.full == 'true'"}):
                continue
            allowed = routes(job)
            for step in job.get("steps", []):
                if not condition_can_run(step.get("if", "true"), allowed):
                    continue
                for line in simple_lines(step.get("run", "")):
                    match = COMMAND.fullmatch(line)
                    if match:
                        names.add(match["name"])
    return names


def problems(tracked, scheduled, exceptions):
    for name in sorted(tracked - scheduled - exceptions.keys()):
        yield f"tests/{name}: Add a runnable workflow step or list the test with its reason."
    for name, reason in sorted(exceptions.items()):
        if name not in tracked:
            yield f"tests/{name}: Remove the exception for this missing test."
        elif name in scheduled:
            yield f"tests/{name}: Remove the exception now that a workflow runs this test."
        elif not reason.strip():
            yield f"tests/{name}: Give a reason for the exception."


def main():
    paths = subprocess.check_output([
        "git", "ls-files", "-z", "--", ":(glob)tests/test_*.sh",
        ":(glob).github/workflows/*.yml", ":(glob).github/workflows/*.yaml",
    ]).decode().split("\0")
    files = [Path(path) for path in paths if path]
    tracked = {path.name for path in files if path.parent == Path("tests")}
    workflows = [path for path in files if path.parent == Path(".github/workflows")]
    scheduled = invocations(workflows)
    errors = list(problems(tracked, scheduled, KNOWN_RED))
    for error in errors:
        print(error, file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
