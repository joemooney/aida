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
               TERM="dumb", NO_COLOR="1", AIDA_TELEMETRY="0")
    vendor = root / "codex"
    vendor.write_text('#!/bin/sh\n[ "$1" = --version ] && { echo "codex-cli 1.0"; exit; }\n'
                      'case " $* " in *" --probe-seat "*) while [ "$1" != -- ]; do shift; done; shift; exec "$@";; esac\n'
                      'printf "%s\\n" "$@" > "$HOME/launch"\n')
    vendor.chmod(0o755)

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True)

    def terminal(*args, native=b"y"):
        # script gives inline-grant issuance a controlling terminal.
        argv = ["timeout", "45", "script", "-qec", shlex.join([aida, *args]), "/dev/null"]
        with subprocess.Popen(argv, cwd=repo, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
            output = pending = b""
            while chunk := child.stdout.read1(8192):
                output += chunk
                pending += chunk
                if re.search(rb"\[(?:[yY]/[nN](?:/\?)?|1)\][:?]? *$", pending):
                    prompt = pending.splitlines()[-1]
                    if b'codex = "native"' in prompt:
                        answer = native
                    else:
                        answer = (b"y" if b"one-time grant" in prompt
                                  else b"2" if b"Choose [1]" in prompt else b"")
                    child.stdin.write(answer + b"\n")
                    child.stdin.flush()
                    pending = b""
            assert child.wait(timeout=5) == 0, output.decode(errors="replace")
            return output.decode()

    git("init", "-qb", "main")
    git("config", "user.email", "fixture@example.org")
    git("config", "user.name", "fixture")
    git("commit", "-q", "--allow-empty", "-m", "initial")
    path = ".aida/config.toml"
    config = repo / path
    if sys.argv[2] == "pipes":
        # trace:BUG-3053 | ai:codex
        def piped_init(answer):
            result = subprocess.run([aida, "init", "--agent", "codex"], cwd=repo, env=env,
                                    input=answer, text=True, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, timeout=45)
            assert result.returncode == 0 and "Opt Codex into" not in result.stdout, result.stdout
            return tomllib.loads(config.read_text())["contained"].get("vendors", {})

        assert "codex" not in piped_init("")
        # A clean, committed config makes the second init eligible to ask.
        git("add", path)
        git("commit", "-qm", "initial config", "--", path)
        assert "codex" not in piped_init("y\n")
        config.write_text(config.read_text() + '\n[contained.vendors]\ncodex = "aida"\n')
        git("commit", "-qm", "existing policy", "--", path)
        original = config.read_bytes()
        assert piped_init("y\n")["codex"] == "aida"
        assert config.read_bytes() == original
        return
    init = ("init", "--footprint", "full", "--agent", "codex", "--node-name", "fixture",
            "--no-hooks", "--no-skills", "--no-post-hooks", "--no-schedule",
            "--commit")  # trace:TASK-3952 | ai:claude — relies on committed scaffolding
    explanation = "Codex native sandbox opt-in written. Codex uses its native sandbox, not AIDA containment"
    result = terminal(*init)
    assert explanation in result, result
    assert tomllib.loads(git("show", f"main:{path}"))["contained"]["vendors"]["codex"] == "native"
    terminal("team", "allow-seat", "fixture", "advisor")
    launch = ("agent", "new", "codex", "--role", "advisor", "--description", "fixture",
              "--no-resume", "--no-mail-wake", "--no-prompt")
    terminal(*launch)
    assert "--sandbox\nworkspace-write\n" in (home / "launch").read_text()

    # Remove the committed opt-in to exercise ordinary distributed re-init.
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
    for answer in (b"n", b""):
        result = terminal("init", "--agent", "codex", native=answer)
        assert ('Opt Codex into' in result and
                'codex = "native"? If you say no, AIDA leaves this setting unset and refuses to start '
                "Codex in this project's contained sessions and lanes, but you can decide later with "
                "`aida init --agent codex`. [y/N]: " in result), result
        assert "codex" not in tomllib.loads(config.read_text())["contained"]["vendors"], result
    refused = subprocess.run([aida, *launch, "--no-exec"], cwd=repo, env=env,
                             capture_output=True, text=True, timeout=45)
    assert refused.returncode != 0 and "without a trusted policy" in refused.stdout + refused.stderr, refused
    # The preview starts nothing; it shows that an uncontained launch is not refused.
    (home / "launch").unlink()
    preview = subprocess.run([aida, *launch, "--no-default-flags", "--no-exec"], cwd=repo, env=env,
                             stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=45)
    commands = [line for line in preview.stdout.splitlines() if line.startswith("command: ")]
    assert preview.returncode == 0 and len(commands) == 1 and "--sandbox" not in commands[0], preview
    assert not (home / "launch").exists(), preview
    unpublished_base = git("rev-parse", "main").strip()
    result = terminal(*init)
    assert explanation in result, result
    assert tomllib.loads(git("show", f"main:{path}"))["contained"]["vendors"]["codex"] == "native"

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


with tempfile.TemporaryDirectory() as directory:
    exercise(Path(directory), sys.argv[1])
