"""Exercise interactive init and launch with an isolated home and a recording Codex."""
# trace:BUG-2752 | ai:codex
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib


def exercise(root, aida):
    repo, home = root / "repo", root / "home"
    repo.mkdir()
    home.mkdir()
    env = dict(HOME=str(home), USER="fixture", PATH=f"{root}:{os.environ['PATH']}",
               TERM="dumb", NO_COLOR="1", AIDA_TELEMETRY="0", AIDA_OUTPUT_FORMAT="human")
    vendor = root / "codex"
    vendor.write_text('#!/bin/sh\ntouch "$HOME/vendor-called"\n'
                      '[ "$1" = --version ] && { echo "codex-cli 1.0"; exit; }\n'
                      'case " $* " in *" --probe-seat "*) while [ "$1" != -- ]; do shift; done; shift; exec "$@";; esac\n'
                      'printf "%s\\n" "$@" > "$HOME/launch"\n')
    vendor.chmod(0o755)

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True)

    def terminal(*args, accept=True, status=0, **extra_env):
        # script gives inline-grant issuance a controlling terminal.
        argv = ["timeout", "45", "script", "-qec", shlex.join([aida, *args]), "/dev/null"]
        with subprocess.Popen(argv, cwd=repo, env=env | extra_env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
            output = pending = b""
            while chunk := child.stdout.read1(8192):
                output += chunk
                pending += chunk
                if re.search(rb"\[(?:[yY]/[nN](?:/\?)?|1)\][:?]? *$", pending):
                    prompt = pending.splitlines()[-1]
                    answer = ((b"y" if accept else b"n") if b'codex = "native"' in prompt
                              else b"y" if b"one-time grant" in prompt
                              else b"2" if b"Choose [1]" in prompt else b"")
                    child.stdin.write(answer + b"\n")
                    child.stdin.flush()
                    pending = b""
            assert child.wait(timeout=5) == status, output.decode(errors="replace")
            return output.decode()

    def assert_policy_report(result):
        sha = git("rev-parse", "--short=12", "HEAD").strip()
        assert f'Wrote {path}: [contained.vendors] codex = "native" (commit {sha})' in result, result
        assert tomllib.loads(git("show", f"main:{path}"))["contained"]["vendors"]["codex"] == "native"

    git("init", "-qb", "main")
    git("config", "user.email", "fixture@example.org")
    git("config", "user.name", "fixture")
    git("commit", "-q", "--allow-empty", "-m", "initial")
    init = ("init", "--footprint", "full", "--agent", "codex", "--node-name", "fixture",
            "--no-hooks", "--no-skills", "--no-post-hooks", "--no-schedule",
            "--commit")  # trace:TASK-3952 | ai:claude — relies on committed scaffolding
    path = ".aida/config.toml"
    assert_policy_report(terminal(*init))
    terminal("team", "allow-seat", "fixture", "advisor")
    launch = ("agent", "new", "codex")
    foreground = (*launch, "--role", "advisor", "--description", "fixture", "--no-resume",
                  "--no-mail-wake", "--no-prompt")
    recording = home / "launch"
    terminal(*foreground)
    assert b"--sandbox\nworkspace-write\n" in recording.read_bytes()

    # Remove the committed opt-in to exercise ordinary distributed re-init.
    config = repo / path
    body, count = re.subn(r'(?m)^codex = "native"$', "", config.read_text())
    assert count == 1
    config.write_text(body)
    git("commit", "-qm", "remove native policy", "--", path)
    git("switch", "-qc", "topic")
    git("commit", "-q", "--allow-empty", "-m", "topic tip")
    result = terminal(*init)
    assert "trusted default branch (main)" in result and "Opt Codex into" not in result, result
    assert "native" != tomllib.loads(config.read_text())["contained"]["vendors"].get("codex")
    git("switch", "-q", "main")
    unpublished_base = git("rev-parse", "main").strip()
    assert_policy_report(terminal(*init))

    git("update-ref", "refs/remotes/origin/main", unpublished_base)
    git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
    committed = git("rev-parse", "HEAD")
    for state in ("clean", "unstaged", "staged"):
        if state == "unstaged":
            with config.open("a") as stream:
                stream.write("\n# unrelated operator edit\n")
        elif state == "staged":
            git("add", "--", path)
        worktree, index = config.read_bytes(), git("show", f":{path}")
        result = terminal(*init)
        assert "policy committed locally but not pushed: run `git push origin main`" in result, result
        assert "Opt Codex into" not in result and "review and commit .aida/config.toml" not in result, result
        assert config.read_bytes() == worktree and git("show", f":{path}") == index, state
        assert git("rev-parse", "HEAD") == committed, state

    # A valid inline table that the editor declines must not abort role setup.
    config.write_text("contained = {}\n" + re.sub(r"(?ms)^\[contained(?:\.vendors)?\].*?(?=^\[|\Z)", "", config.read_text()))
    git("commit", "-qm", "inline policy", "--", path)
    # Role setup reports only under --verbose (short default output). trace:TASK-3961 | ai:claude
    result = terminal(*init, "--verbose")
    assert "Native sandbox opt-in skipped" in result and "global roles installed" in result, result

    # trace:STORY-HOME-1056 | ai:codex
    git("reset", "--hard", unpublished_base)
    git("symbolic-ref", "--delete", "refs/remotes/origin/HEAD")
    git("update-ref", "-d", "refs/remotes/origin/main")
    refusal = (
        b"`codex` cannot run an AIDA-contained session without a trusted policy; refusing to "
        b"launch it. For the native sandbox (not AIDA-contained): aida init --agent codex "
        b"(interactive opt-in for missing policy), or edit .aida/config.toml to set and commit "
        b'[contained.vendors] codex = "native" on the trusted default branch and publish it '
        b"if the project has a remote."
    )
    recording.unlink()
    original = config.read_bytes()
    prompt = "Opt Codex into"

    result = terminal(*foreground)
    assert prompt in result, result
    assert_policy_report(result)
    argv = recording.read_bytes()
    assert b"--sandbox\nworkspace-write\n" in argv, argv
    assert b"--ask-for-approval\nnever\n" in argv, argv
    recording.unlink()
    git("reset", "--hard", unpublished_base)

    for label, args, options, expect_prompt in (
        ("declined", foreground, {"accept": False}, True),
        ("background", (*launch, "--role", "implementer", "--bg", "STORY-1"), {}, False),
        ("headless", foreground, {"AIDA_HEADLESS": "1"}, False),
    ):
        result = terminal(*args, status=1, **options)
        assert (prompt in result) == expect_prompt, (label, result)
        assert b"Error: " + refusal in result.encode().splitlines(), (label, result)
        assert config.read_bytes() == original and git("rev-parse", "HEAD").strip() == unpublished_base, label
        assert not recording.exists(), label

    piped = subprocess.run([aida, *foreground], cwd=repo, env=env, input=b"y\n",
                           capture_output=True, timeout=45)
    assert piped.returncode == 1 and b"Error: " + refusal in piped.stderr.splitlines(), piped
    assert prompt.encode() not in piped.stdout
    assert config.read_bytes() == original and not recording.exists()
    assert git("rev-parse", "HEAD").strip() == unpublished_base

    remote = root / "origin.git"

    def story_4100_s1_local_offer_retry_and_push():
        git("init", "-q", "--bare", str(remote))
        git("remote", "add", "origin", "ssh://example.invalid/repo")
        git("remote", "set-url", "--push", "origin", str(remote))
        git("push", "origin", "main")
        ssh, marker = root / "ssh", root / "ssh.called"
        ssh.write_text('#!/bin/sh\ntouch "$0.called"\nexit 97\n')
        ssh.chmod(0o755)
        env["GIT_SSH_COMMAND"] = shlex.quote(str(ssh))

        called = home / "vendor-called"
        called.unlink()
        for preview in ("--no-exec", "--show-context", "--show-prompt"):
            result = terminal(*foreground, preview, status=1)
            assert b"Error: " + refusal in result.encode().splitlines(), result
            assert prompt not in result and not called.exists(), result
            assert config.read_bytes() == original and git("rev-parse", "HEAD").strip() == unpublished_base
            assert not marker.exists(), f"{preview} invoked SSH"

        result = terminal(*foreground, status=1)
        assert_policy_report(result)
        assert "git push origin refs/heads/main:refs/heads/main" in result, result
        local_commit = git("rev-parse", "HEAD")
        for extra in ((), ("--no-exec",)):
            retry = terminal(*foreground, *extra, status=1)
            assert "policy committed locally but not pushed: run `git push origin main`" in retry, retry
            assert prompt not in retry and not recording.exists(), retry
        assert git("rev-parse", "HEAD") == local_commit
        assert git("rev-parse", "origin/main").strip() == unpublished_base
        git("push", "origin", "main")
        git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
        for preview in ("--no-exec", "--show-context", "--show-prompt"):
            result = terminal(*foreground, preview)
            assert prompt not in result and not recording.exists(), result
            assert not marker.exists(), f"{preview} invoked SSH"
        git("symbolic-ref", "--delete", "refs/remotes/origin/HEAD")
        result = terminal(*foreground)
        assert prompt not in result and b"--sandbox\nworkspace-write\n" in recording.read_bytes(), result
        assert not marker.exists(), "launch or preview invoked SSH"

    story_4100_s1_local_offer_retry_and_push()


with tempfile.TemporaryDirectory() as directory:
    exercise(Path(directory), sys.argv[1])
