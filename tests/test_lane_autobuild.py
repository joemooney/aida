"""Exercise the operator cron using disposable Git repos and launcher commands."""
# trace:TASK-3812 | ai:codex
# trace:BUG-2687 | ai:claude
# trace:BUG-2791 | ai:claude
import fcntl
import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/aida-autobuild.sh"
CONFIG = ".aida/config.toml"


class AutobuildTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.home = Path(scratch.name)
        self.repo = self.home / "primary"
        self.upstream = self.home / "upstream"
        self.config = self.repo / CONFIG
        self.log = self.home / "autobuild.log"
        self.env = dict(
            PATH="/usr/bin:/bin",
            LANG="C.UTF-8",
            HOME=str(self.home),
            TMPDIR=str(self.home),
            AIDA_REPO_DIR=str(self.repo),
            AIDA_AUTOBUILD_LOG=str(self.log),
            GIT_CONFIG_NOSYSTEM="1",
            GIT_CONFIG_GLOBAL="/dev/null",
            GIT_AUTHOR_NAME="test",
            GIT_AUTHOR_EMAIL="test@example.org",
            GIT_COMMITTER_NAME="test",
            GIT_COMMITTER_EMAIL="test@example.org",
        )
        self.upstream.mkdir()
        self.git(self.upstream, "init", "-q", "-b", "main")
        (self.upstream / CONFIG).parent.mkdir()
        (self.upstream / CONFIG).write_text("cap = 3\n\n# policy\npolicy = 1\n")
        self.git(self.upstream, "add", CONFIG)
        self.git(self.upstream, "commit", "-qm", "base")
        self.git(self.home, "clone", "-q", str(self.upstream), str(self.repo))
        self.head = self.git(self.repo, "rev-parse", "HEAD")
        self.config.write_text(self.config.read_text().replace("cap = 3", "cap = 8"))
        self.git(self.repo, "update-index", "--skip-worktree", CONFIG)
        (self.home / "live").write_text(self.head)
        (self.home / ".local/bin").mkdir(parents=True)
        # CI per commit: $HOME/ci/<sha> holds its state, default green; a
        # $HOME/hook/<sha> script runs when that commit is queried.
        self.stub("gh", """
            sha=
            while (( $# )); do
                if [[ "$1" == --commit ]]; then sha=$2; fi
                shift
            done
            echo "$sha" >> "$HOME/ci-queries"
            if test -f "$HOME/hook/$sha"; then bash "$HOME/hook/$sha"; fi
            if test -f "$HOME/ci/$sha"; then cat "$HOME/ci/$sha"; else echo 'completed success'; fi
        """)
        self.stub("sleep", 'echo poll >> "$HOME/calls"')
        self.stub("aida", """
            case "$*" in
                --version) echo "aida 0.16.0 (built 2024-01-01 00:00:00 UTC, sha $(cat "$HOME/live"))" ;;
                "mailbox send"*) printf '%s\n' "$*" >> "$HOME/mail" ;;
                "dev build")
                    test "$AIDA_AUTOBUILD_LOCK_FD" = 9
                    flock -n 9
                    if flock -n -E 75 .git true; then
                        exit 1
                    else
                        test "$?" = 75
                    fi
                    test "$(git rev-parse HEAD)" = "$AIDA_AUTOBUILD_TARGET"
                    git merge-base --is-ancestor HEAD origin/main
                    test -z "$(git status --porcelain --untracked-files=no)"
                    grep -q '^cap = 8$' .aida/config.toml
                    echo build >> "$HOME/calls"
                    if ! test -f "$HOME/no-promotion"; then git rev-parse HEAD > "$HOME/live"; fi ;;
                *) exit 2 ;;
            esac
        """)
        self.stub(self.home / "lane-start.sh", """
            test "$*" = --check
            echo launcher >> "$HOME/calls"
        """)

    def stub(self, path, body):
        executable = self.home / ".local/bin" / path
        executable.write_text("#!/bin/bash\nset -euo pipefail\n" + body)
        executable.chmod(0o700)

    def git(self, root, *args):
        return subprocess.check_output(
            ["git", "-c", "maintenance.auto=false", "-c", "gc.auto=0", *args],
            cwd=root, env=self.env, text=True, stderr=subprocess.PIPE
        ).strip()

    def advance(self, old, new):
        path = self.upstream / CONFIG
        path.write_text(path.read_text().replace(old, new))
        self.git(self.upstream, "commit", "-qam", "incoming config")
        return self.git(self.upstream, "rev-parse", "HEAD")

    def ci(self, sha, state):
        (self.home / "ci").mkdir(exist_ok=True)
        (self.home / "ci" / sha).write_text(state + "\n")

    def queried(self):
        path = self.home / "ci-queries"
        return path.read_text().split() if path.exists() else []

    def run_cron(self, *args, code=0):
        result = subprocess.run(
            ["bash", str(SCRIPT), *args], cwd=self.repo, env=self.env,
            capture_output=True, text=True, timeout=20,
        )
        self.assertEqual(result.returncode, code, result.stderr + (self.log.read_text() if self.log.exists() else ""))
        self.stderr = result.stderr
        return self.log.read_text() if self.log.exists() else ""

    def test_rebases_override_promotes_and_checks_launcher(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.assertIn("promoted and verified", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), tip)
        self.assertEqual(self.config.read_text(), "cap = 8\n\n# policy\npolicy = 2\n")
        self.assertEqual(self.git(self.repo, "ls-files", "-v", CONFIG), f"S {CONFIG}")
        self.assertEqual((self.home / "calls").read_text(), "build\nlauncher\n")

    def test_in_progress_tip_promotes_the_older_green_commit_without_waiting(self):
        green = self.advance("policy = 1", "policy = 2")
        tip = self.advance("policy = 2", "policy = 3")
        self.ci(tip, "in_progress ")
        log = self.run_cron()
        self.assertIn(f"promoted and verified: {green}", log)
        self.assertIn(f"passed over: {tip[:12]} in_progress", log)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), green)
        self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), tip)
        self.assertEqual((self.home / "live").read_text().strip(), green)
        # The override is rebased onto the chosen commit, not the tip.
        self.assertEqual(self.config.read_text(), "cap = 8\n\n# policy\npolicy = 2\n")
        self.assertEqual(self.git(self.repo, "ls-files", "-v", CONFIG), f"S {CONFIG}")
        self.assertEqual((self.home / "calls").read_text(), "build\nlauncher\n")
        self.assertEqual(self.queried(), [tip, green])

    def test_red_tip_promotes_the_newest_green_commit_before_it(self):
        older = self.advance("policy = 1", "policy = 2")
        green = self.advance("policy = 2", "policy = 3")
        tip = self.advance("policy = 3", "policy = 4")
        self.ci(tip, "completed failure")
        self.assertIn(f"promoted and verified: {green}", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), green)
        self.assertNotIn(older, self.queried())

    def fail_query(self, sha):
        # The query prints a green-looking answer, then exits nonzero: an
        # unreadable result is never taken as green. trace:BUG-2687 | ai:claude
        (self.home / "hook").mkdir(exist_ok=True)
        (self.home / "hook" / sha).write_text("echo 'completed success'\nexit 1\n")

    def test_unreadable_tip_ci_passes_over_to_the_older_green_commit(self):
        green = self.advance("policy = 1", "policy = 2")
        tip = self.advance("policy = 2", "policy = 3")
        self.fail_query(tip)
        log = self.run_cron()
        self.assertIn(f"promoted and verified: {green}", log)
        self.assertIn(f"passed over: {tip[:12]} CI unknown (query failed, exit 1)", log)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), green)
        self.assertEqual((self.home / "live").read_text().strip(), green)
        self.assertEqual(self.queried(), [tip, green])

    def test_unreadable_ci_everywhere_promotes_nothing(self):
        mid = self.advance("policy = 1", "policy = 2")
        tip = self.advance("policy = 2", "policy = 3")
        self.fail_query(tip)
        self.fail_query(mid)
        log = self.run_cron()
        self.assertIn("no green commit newer than live", log)
        self.assertIn(f"{mid[:12]} CI unknown", log)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual((self.home / "live").read_text(), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_nothing_green_newer_than_live_skips(self):
        mid = self.advance("policy = 1", "policy = 2")
        tip = self.advance("policy = 2", "policy = 3")
        self.ci(tip, "in_progress ")
        self.ci(mid, "completed failure")
        log = self.run_cron()
        self.assertIn("no green commit newer than live", log)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual((self.home / "live").read_text(), self.head)
        self.assertFalse((self.home / "calls").exists())
        # The live commit itself is never queried.
        self.assertEqual(self.queried(), [tip, mid])

    def test_a_commit_without_a_ci_run_is_not_green(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.ci(tip, "")
        self.assertIn("no CI run", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_conflicting_override_refuses_without_mutating_checkout(self):
        self.advance("cap = 3", "cap = 4")
        original = self.config.read_bytes()
        self.assertIn("conflicts with the host override", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual(self.config.read_bytes(), original)
        self.assertEqual(self.git(self.repo, "ls-files", "-v", CONFIG), f"S {CONFIG}")
        self.assertFalse((self.home / "calls").exists())

    def test_dry_run_preserves_checkout_and_override(self):
        self.advance("policy = 1", "policy = 2")
        original = self.config.read_bytes()
        self.assertIn("dry run would fast-forward", self.run_cron("--dry-run"))
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual(self.config.read_bytes(), original)
        self.assertFalse((self.home / "calls").exists())

    def test_hidden_entry_probe_failure_refuses_before_fetch(self):
        self.advance("policy = 1", "policy = 2")
        self.stub("awk", "exit 2")
        self.assertIn("REFUSED: primary checkout must be on main with no visible tracked changes "
                      "or other hidden entries", self.run_cron(code=1))
        self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_red_ci_leaves_checkout_and_binary_alone(self):
        self.advance("policy = 1", "policy = 2")
        self.stub("gh", "echo 'completed failure'")
        self.assertIn("completed failure", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual((self.home / "live").read_text(), self.head)
        self.assertFalse((self.home / "calls").exists())

    def memory(self, floor, available):
        self.env["AIDA_AUTOBUILD_MIN_FREE_GB"] = floor
        (self.home / "memory").write_text(f"{available}\n")
        self.stub("awk", """
            for arg in "$@"; do
                if [[ "$arg" == /proc/meminfo ]]; then exec cat "$HOME/memory"; fi
            done
            exec /usr/bin/awk "$@"
        """)

    # trace:TASK-HOME-2163 | ai:claude
    # trace:TASK-4365 | ai:codex
    def test_low_memory_waits_then_skips_and_the_next_run_promotes(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.stub("sleep", 'echo "$1" >> "$HOME/sleeps"')
        self.memory("34", 33)
        self.assertIn(f"skip: only 33 GiB memory available, 34 needed to build {tip}", self.run_cron())
        self.assertEqual((self.home / "sleeps").read_text(), "20\n" * 30)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual((self.home / "live").read_text(), self.head)
        self.assertFalse((self.home / "calls").exists())
        tip = self.advance("policy = 2", "policy = 3")
        self.memory("34", 34)
        self.assertIn(f"promoted and verified: {tip}", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), tip)
        self.assertEqual((self.home / "live").read_text().strip(), tip)
        self.assertEqual((self.home / "calls").read_text(), "build\nlauncher\n")

    def test_memory_floor_with_leading_zero_is_decimal(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.memory("024", 23)
        self.assertIn(f"skip: only 23 GiB memory available, 24 needed to build {tip}", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.memory("024", 24)
        self.assertIn(f"promoted and verified: {tip}", self.run_cron())

    def test_invalid_memory_floors_are_refused_before_fetch(self):
        self.advance("policy = 1", "policy = 2")
        original = self.config.read_bytes()
        for value in ("lots", "-1", "1.5", "10000", "9" * 100):
            with self.subTest(value=value):
                self.env["AIDA_AUTOBUILD_MIN_FREE_GB"] = value
                self.run_cron(code=1)
                self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), self.head)
                self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
                self.assertEqual(self.config.read_bytes(), original)
                self.assertEqual((self.home / "live").read_text(), self.head)
                self.assertFalse((self.home / "calls").exists())
                self.assertIn("AIDA_AUTOBUILD_MIN_FREE_GB", self.stderr)
                self.assertIn(value, self.stderr)
                self.assertIn("0 to 9999", self.stderr)

    def test_invalid_memory_floor_is_refused_with_no_green_target_in_dry_run(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.ci(tip, "completed failure")
        self.env["AIDA_AUTOBUILD_MIN_FREE_GB"] = "lots"
        self.assertIn("0 to 9999", self.run_cron("--dry-run", code=1))
        self.assertEqual(self.queried(), [])

    def test_live_rollback_during_ci_defers_build_until_memory_is_checked(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.git(self.repo, "fetch", "-q", "origin", "main")
        (self.home / "live").write_text(tip)
        (self.home / "hook").mkdir()
        hook = self.home / "hook" / tip
        hook.write_text(f'echo {self.head} > "$HOME/live"\n')
        self.memory("34", 10)
        self.assertIn("skip: live version changed during the run", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), tip)
        self.assertEqual((self.home / "live").read_text().strip(), self.head)
        self.assertFalse((self.home / "calls").exists())
        hook.unlink()
        self.memory("34", 34)
        self.assertIn(f"promoted and verified: {tip}", self.run_cron())
        self.assertEqual((self.home / "calls").read_text(), "build\nlauncher\n")

    def test_hidden_symlink_is_refused(self):
        self.advance("policy = 1", "policy = 2")
        secret = self.home / "operator-config"
        secret.write_text(self.config.read_text())
        self.config.unlink()
        self.config.symlink_to(secret)
        self.assertIn("hidden config must be a regular file", self.run_cron(code=1))
        self.assertTrue(self.config.is_symlink())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_busy_lock_skips_without_fetching_or_building(self):
        self.advance("policy = 1", "policy = 2")
        lock = os.open(self.repo / ".git", os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX)
            log = self.run_cron()
            self.assertIn("build in progress, skipped", log)
        finally:
            os.close(lock)
        # A routine pre-fetch skip does not alarm on the unfetched tip.
        # trace:BUG-2791 | ai:claude
        self.assertNotIn("stale alarm", log)
        self.assertFalse((self.home / "mail").exists())
        self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), self.head)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_failed_fast_forward_restores_original_config(self):
        self.advance("policy = 1", "policy = 2")
        (self.upstream / "collision").write_text("tracked upstream")
        self.git(self.upstream, "add", "collision")
        self.git(self.upstream, "commit", "-qm", "add colliding file")
        (self.repo / "collision").write_text("operator file")
        original = self.config.read_bytes()
        self.assertIn("could not fast-forward", self.run_cron(code=1))
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertEqual(self.config.read_bytes(), original)
        self.assertEqual(self.git(self.repo, "ls-files", "-v", CONFIG), f"S {CONFIG}")
        self.assertEqual((self.repo / "collision").read_text(), "operator file")
        self.assertFalse((self.home / "calls").exists())

    def snapshot(self):
        files = {
            str(path.relative_to(self.repo)): path.read_bytes()
            for path in sorted(self.repo.rglob("*"))
            if path.is_file() and ".git" not in path.relative_to(self.repo).parts
        }
        return (self.git(self.repo, "rev-parse", "HEAD"), self.git(self.repo, "ls-files", "-s", "-v"),
                self.git(self.repo, "status", "--porcelain", "--untracked-files=all"), files)

    def test_head_lock_collision_leaves_checkout_byte_identical_and_fails_loudly(self):
        # Another git process holds HEAD.lock: the tree update succeeds, the
        # ref update cannot. The old merge left the target staged here.
        (self.upstream / "added").write_text("new upstream file\n")
        self.git(self.upstream, "add", "added")
        self.advance("policy = 1", "policy = 2")
        (self.repo / "untracked-operator-note").write_text("keep me\n")
        before = self.snapshot()
        (self.repo / ".git/HEAD.lock").write_text("held by another git process\n")
        log = self.run_cron(code=1)
        self.assertIn("could not fast-forward", log)
        self.assertIn("checkout restored unchanged", log)
        self.assertIn("aida-autobuild FAILED: main could not fast-forward", self.stderr)
        self.assertEqual(self.snapshot(), before)
        self.assertFalse((self.home / "calls").exists())
        # Once the lock is gone the next tick promotes normally.
        (self.repo / ".git/HEAD.lock").unlink()
        self.assertIn("promoted and verified", self.run_cron())

    def test_dirty_primary_refuses_naming_files_and_recovery(self):
        self.advance("policy = 1", "policy = 2")
        (self.repo / "stray").write_text("half-applied\n")
        self.git(self.repo, "add", "stray")
        log = self.run_cron(code=1)
        self.assertIn("REFUSED: primary checkout must be on main", log)
        self.assertIn("changed: A  stray", log)
        self.assertIn(f"recover with: git -C {self.repo} stash push -m autobuild-salvage", log)
        self.assertIn("REFUSED", self.stderr)
        self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), self.head)
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_stale_live_binary_mails_product_once_per_live_sha(self):
        self.env["GIT_COMMITTER_DATE"] = "@" + str(int(__import__("time").time()) - 3 * 3600)
        tip = self.advance("policy = 1", "policy = 2")
        del self.env["GIT_COMMITTER_DATE"]
        self.ci(tip, "completed failure")
        log = self.run_cron()
        self.assertIn("stale alarm: lane host", log)
        self.assertIn("is 1 main commit(s) / 3h behind origin/main", log)
        mail = (self.home / "mail").read_text().splitlines()
        self.assertEqual(len(mail), 1)
        self.assertTrue(mail[0].startswith("mailbox send --to product --queue-for-role"), mail)
        self.run_cron()
        self.assertEqual(len((self.home / "mail").read_text().splitlines()), 1)

    def record_git(self):
        # A fake git first on PATH: logs argv and the effective gc/maintenance
        # settings of every call (also those run under timeout), then runs git.
        real = shutil.which("git", path=self.env["PATH"])
        self.stub("git", f"""
            gc=$({real} config --get gc.auto || echo unset)
            mt=$({real} config --get maintenance.auto || echo unset)
            kept=$({real} config --get aida.inherited || echo unset)
            printf '%s\\tgc=%s maintenance=%s inherited=%s\\n' "$*" "$gc" "$mt" "$kept" >> "$HOME/git-calls"
            exec {real} "$@"
        """)
        return lambda: [line.split("\t") for line in (self.home / "git-calls").read_text().splitlines()]

    def test_every_git_call_disables_auto_gc_including_fetch_and_fast_forward(self):
        self.env.update(GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="aida.inherited", GIT_CONFIG_VALUE_0="kept")
        calls = self.record_git()
        self.advance("policy = 1", "policy = 2")
        self.assertIn("promoted and verified", self.run_cron())
        recorded = calls()
        for prefix in ("fetch -q origin refs/heads/main:refs/remotes/origin/main",
                       "-c core.hooksPath=/dev/null read-tree -m -u",
                       "-c core.hooksPath=/dev/null update-ref -m autobuild: fast-forward"):
            self.assertTrue(any(argv.startswith(prefix) for argv, _ in recorded), (prefix, recorded))
        for argv, settings in recorded:
            self.assertEqual(settings, "gc=0 maintenance=false inherited=kept", argv)

    def test_refused_primary_alarms_on_ls_remote_tip_not_frozen_ref(self):
        calls = self.record_git()
        (self.repo / "stray").write_text("half-applied\n")
        self.git(self.repo, "add", "stray")
        # Origin has not moved: live is current, no alarm.
        self.assertNotIn("stale alarm", self.run_cron(code=1))
        tip = self.advance("policy = 1", "policy = 2")
        log = self.run_cron(code=1)
        # The frozen origin/main still equals live; only ls-remote sees tip.
        self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), self.head)
        self.assertIn(f"stale alarm: lane host", log)
        self.assertIn(f"behind origin/main {tip[:12]}", log)
        self.assertIn("unknown number of commits (tip not fetched here)", log)
        self.assertIn("Last autobuild result: REFUSED:", log)
        self.assertEqual(len((self.home / "mail").read_text().splitlines()), 1)
        argvs = [argv for argv, _ in calls()]
        self.assertIn("ls-remote origin refs/heads/main", argvs)
        self.assertFalse([a for a in argvs if a.startswith("fetch")], argvs)

    def test_fresh_behind_binary_sends_no_alarm(self):
        tip = self.advance("policy = 1", "policy = 2")
        self.ci(tip, "completed failure")
        self.assertNotIn("stale alarm", self.run_cron())
        self.assertFalse((self.home / "mail").exists())

    def test_origin_main_moving_mid_check_still_promotes_the_chosen_commit(self):
        green = self.advance("policy = 1", "policy = 2")
        tip = self.advance("policy = 2", "policy = 3")
        self.ci(tip, "in_progress ")
        # While the tip's CI is read, another merge lands and is fetched.
        (self.home / "hook").mkdir()
        (self.home / "hook" / tip).write_text(
            f'cd "$HOME/upstream" && echo x > more && git add more && git commit -qm more\n'
            f'git -C "$HOME/primary" fetch -q origin refs/heads/main:refs/remotes/origin/main\n'
        )
        self.assertIn(f"promoted and verified: {green}", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), green)
        moved = self.git(self.upstream, "rev-parse", "HEAD")
        self.assertNotEqual(moved, tip)
        self.assertEqual(self.git(self.repo, "rev-parse", "origin/main"), moved)

    def test_rewritten_origin_main_without_the_chosen_commit_defers(self):
        green = self.advance("policy = 1", "policy = 2")
        tip = self.advance("policy = 2", "policy = 3")
        self.ci(tip, "in_progress ")
        # origin/main is force-moved off the chosen commit mid-check.
        (self.home / "hook").mkdir()
        (self.home / "hook" / tip).write_text(
            f'cd "$HOME/upstream" && git reset -q --hard {self.head} && echo y > other && '
            f'git add other && git commit -qm other\n'
            f'git -C "$HOME/primary" fetch -q -f origin refs/heads/main:refs/remotes/origin/main\n'
        )
        self.assertIn(f"origin/main no longer contains {green}", self.run_cron())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.head)
        self.assertFalse((self.home / "calls").exists())

    def test_a_hex_named_git_ref_does_not_count_as_a_binary_sha(self):
        self.git(self.repo, "tag", "deadbeef", "HEAD")
        (self.home / "live").write_text("deadbeef")
        self.assertIn("promoted and verified", self.run_cron())
        self.assertEqual((self.home / "calls").read_text(), "build\nlauncher\n")

    def test_successful_build_exit_without_promotion_cannot_pass_verification(self):
        self.advance("policy = 1", "policy = 2")
        (self.home / "no-promotion").touch()
        self.assertIn("does not match", self.run_cron(code=1))
        self.assertEqual((self.home / "calls").read_text(), "build\n")


if __name__ == "__main__":
    unittest.main()
