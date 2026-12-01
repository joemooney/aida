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

    def git(*args, cwd=repo):
        return subprocess.check_output(["git", *args], cwd=cwd, env=env, text=True)

    def terminal(*args, success=True):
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
                    answer = (b"y" if b'codex = "native"' in prompt or b"one-time grant" in prompt or b"Write these entries?" in prompt
                              else b"2" if b"Choose [1]" in prompt else b"")
                    child.stdin.write(answer + b"\n")
                    child.stdin.flush()
                    pending = b""
            status = child.wait(timeout=5)
            assert status != 124 and (status == 0) == success, output.decode(errors="replace")
            return output.decode()

    git("init", "-qb", "main")
    git("config", "user.email", "fixture@example.org")
    git("config", "user.name", "fixture")
    git("commit", "-q", "--allow-empty", "-m", "initial")
    init = ("init", "--footprint", "full", "--agent", "codex", "--node-name", "fixture",
            "--no-hooks", "--no-skills", "--no-post-hooks", "--no-schedule",
            "--commit")  # trace:TASK-3952 | ai:claude — relies on committed scaffolding
    explanation = "Codex native sandbox opt-in written. Codex uses its native sandbox, not AIDA containment"
    # No GitHub URL is attached before the preview or publication.
    git("init", "--bare", "-b", "main", str(root / "hub.git"))
    gh = root / "gh"
    gh.write_text('#!/bin/sh\n[ "$1 $2" = "repo create" ] || exit 1\n'
                  'git remote add origin "$HOME/../hub.git" && '
                  'git push -u origin HEAD\n')
    gh.chmod(0o755)
    fresh = root / "fresh"
    fresh.mkdir()
    (fresh / "README.md").write_text("# Fixture\n")
    git("init", "-qb", "main", cwd=fresh)
    git("config", "user.name", "fixture", cwd=fresh)
    git("config", "user.email", "fixture@example.org", cwd=fresh)
    git("remote", "add", "mirror", "https://forge.example.org/acme/fixture", cwd=fresh)
    git("add", "README.md", cwd=fresh)
    git("commit", "-qm", "initial", cwd=fresh)
    (fresh / ".codex").mkdir()
    old_config = 'sandbox_mode = "read-only"\n'
    (fresh / ".codex/config.toml").write_text(old_config)
    (fresh / ".aida").mkdir()
    (fresh / ".aida/agents.toml").write_text('[agents]\ncontained = true\n[agents.codex]\ndefault_flags = ["--sandbox=danger-full-access"]\n')
    # The offer names only attached remotes; native lands after the scaffold commit.
    result = terminal(*init, str(fresh), "--github")
    assert "api.github.com" not in result, result
    scaffold = git("log", "-1", "--format=%H", "--grep=scaffold AIDA", cwd=fresh).strip()
    settings = tomllib.loads(git("show", f"{scaffold}:.aida/config.toml", cwd=fresh))["contained"]
    assert scaffold and "forge.example.org" in settings["allowed_hosts"]
    for where in (fresh, root / "hub.git"):
        assert tomllib.loads(git("show", "HEAD:.aida/config.toml", cwd=where))["contained"]["vendors"]["codex"] == "native"
    # The Codex backup sits beside its config, owner-only and gitignored.
    backup = fresh / ".codex/config.toml.bak"
    assert old_config in backup.read_text() and backup.stat().st_mode & 0o777 == 0o600
    assert not any(path.endswith(".bak") for path in git("ls-tree", "-r", "--name-only", scaffold, cwd=fresh).splitlines())
    assert not (dirty := git("status", "--porcelain", cwd=fresh)), dirty
    failed = root / "failed"
    git("init", "-qb", "main", str(failed))
    git("config", "user.name", "fixture", cwd=failed)
    git("config", "user.email", "fixture@example.org", cwd=failed)
    (failed / "README.md").write_text("# Fixture\n")
    gh.write_text('#!/bin/sh\n[ "$1 $2" = "repo create" ] || exit 1\n'
                  'git remote add mirror https://forge.example.org/acme/fixture\nexit 1\n')
    result = terminal(*init, str(failed), "--github", success=False)
    assert "Warning: remote setup failed" in result and "gh repo create" in result and f"cd {shlex.quote(os.path.realpath(failed))} && aida remote create" in result, result
    scaffold = git("log", "-1", "--format=%H", "--grep=scaffold AIDA", cwd=failed).strip()
    assert scaffold
    settings = tomllib.loads(git("show", "HEAD:.aida/config.toml", cwd=failed))["contained"]
    assert settings["vendors"]["codex"] == "native" and "api.github.com" not in result, result
    # Accepting native but declining the scaffold commit leaves no native policy.
    declined = root / "declined"
    git("init", "-qb", "main", str(declined))
    git("config", "user.name", "fixture", cwd=declined)
    git("config", "user.email", "fixture@example.org", cwd=declined)
    git("commit", "-q", "--allow-empty", "-m", "initial", cwd=declined)
    result = terminal(*init[:-1], str(declined))
    assert "Opt Codex into" in result and explanation not in result, result
    assert 'codex = "native"' not in (declined / ".aida/config.toml").read_text()
    assert git("rev-list", "--count", "HEAD", cwd=declined).strip() == "1"
    git("remote", "add", "origin", str(root / "absent.git"), cwd=failed)
    result = terminal(*init, str(failed), "--github", success=False)
    assert f"git -C {shlex.quote(os.path.realpath(failed))} push -u origin main" in result and "aida remote create" not in result, result
    result = terminal(*init)
    assert explanation in result, result
    path = ".aida/config.toml"
    assert tomllib.loads(git("show", f"main:{path}"))["contained"]["vendors"]["codex"] == "native"
    terminal("team", "allow-seat", "fixture", "advisor")
    terminal("agent", "new", "codex", "--role", "advisor", "--description", "fixture", "--no-resume", "--no-mail-wake", "--no-prompt")
    assert "--sandbox\nworkspace-write\n" in (home / "launch").read_text()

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
