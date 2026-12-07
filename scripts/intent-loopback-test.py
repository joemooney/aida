#!/usr/bin/env python3
"""Loopback test of the `aida intent` channel between two isolated machines.

A temporary bare repository stands in for the hub. Each "machine" has its own
HOME, config and writer identity, and reaches the other only through that bare
repository. Nothing here touches a real remote, the real HOME or a real store.

    scripts/intent-loopback-test.py                 run everything, print a table
    scripts/intent-loopback-test.py --report r.md   also write the full record
    scripts/intent-loopback-test.py --only kill     run setup plus matching cases
    scripts/intent-loopback-test.py --keep          keep the temporary folder

Exit status: 0 every property held, 1 at least one gap, 2 the harness failed.
Only the temporary folder this run created is deleted.
"""
# trace:SPIKE-717 | ai:claude
import argparse
import fcntl
import hashlib
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HOME_OUT = "c" * 32  # producer on the home machine (other direction)
WORK_IN = "d" * 32  # processor on the work machine (other direction)
ROGUE = "e" * 32
HOME_2 = "f" * 32
GIT = shutil.which("git") or "/usr/bin/git"
# Reported when a finished child's output is read more than 100 ms late.
SPURIOUS = "output incomplete"
PREFIX = "aida-intent-loopback."


class HarnessError(Exception):
    pass


class Result:
    def __init__(self, code, out, err, secs):
        self.code, self.out, self.err, self.secs = code, out, err, secs

    @property
    def ok(self):
        return self.code == 0

    def text(self):
        lines = [l for l in (self.out + "\n" + self.err).splitlines() if l.strip()]
        return " / ".join(lines)

    def brief(self, limit=230):
        return f"exit {self.code}: {self.text()[:limit]}"


class Clone:
    """One clone on one machine. `machine` selects HOME and identity."""

    def __init__(self, lab, machine, name, store=False):
        self.lab, self.machine, self.name = lab, machine, name
        self.home = lab.root / "machines" / machine
        self.root = lab.root / "clones" / name
        if not self.home.exists():
            self.home.mkdir(parents=True)
            (self.home / ".gitconfig").write_text(
                f"[user]\n\tname = {machine}\n\temail = {machine}@example.invalid\n"
                "[init]\n\tdefaultBranch = main\n"
            )
        self.root.mkdir(parents=True)
        self.must(GIT, "init", "-q", "-b", "main")
        self.must(GIT, "commit", "-q", "--allow-empty", "-m", "seed")
        if store:
            self.must(lab.aida, "init", "--no-skills", "--no-hooks",
                      "--no-agent-config", "--no-roles")
        lab.clones.append(self)

    def env(self):
        return {
            "PATH": "/usr/bin:/bin",
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            "XDG_CACHE_HOME": str(self.home / ".cache"),
            "TMPDIR": str(self.lab.root / "tmp"),
            "LANG": "C.UTF-8",
            "AIDA_TELEMETRY": "0",
            "AIDA_USER": f"{self.machine}-test",
            "AIDA_STORE_GC_AUTO": "off",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
        }

    def popen(self, *args, umask=0o077):
        return subprocess.Popen(
            [str(a) for a in args], cwd=self.root, env=self.env(), text=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True, umask=umask)

    def raw(self, *args, umask=0o077):
        t = time.monotonic()
        p = self.popen(*args, umask=umask)
        out, err = p.communicate(timeout=300)
        if args[0] == self.lab.aida:
            self.lab.calls += 1
            self.lab.spurious += p.returncode != 0 and SPURIOUS in err
        return Result(p.returncode, out, err, time.monotonic() - t)

    def must(self, *args):
        r = self.raw(*args)
        if not r.ok:
            raise HarnessError(f"{self.name}: {args}: {r.brief(800)}")
        return r.out.strip()

    def intent(self, *args, umask=0o077):
        self.lab.note(self, args)
        return self.raw(self.lab.aida, "intent", *args, umask=umask)

    def enroll(self, role, writer, producer, receipt=None, umask=0o077):
        args = ["enroll", "--remote", self.lab.hub, "--reviewed", "--role", role,
                "--writer-id", writer, "--producer-id", producer, "--json"]
        if receipt:
            args += ["--receipt-writer", receipt]
        return self.intent(*args, umask=umask)

    def message(self, title, body="Made-up text: $(touch NEVER)\n"):
        """Write an observation envelope and return (file, checksum)."""
        src = self.root / "body.md"
        src.write_text(body)
        r = self.raw(self.lab.aida, "intent", "note", "--category", "observation",
                     f"--title={title}", "--file", "body.md")
        if not r.ok:
            raise HarnessError(r.brief(800))
        checksum = json.loads(r.out)["checksum"]
        f = self.root / f"msg-{checksum[:8]}.json"
        f.write_text(r.out)
        return f, checksum

    def review(self, kind, payload):
        src = self.root / "review.json"
        src.write_text(json.dumps(
            {"version": 1, "kind": kind, "payload": payload, "checksum": ""}))
        r = self.raw(self.lab.aida, "intent", "review-return", "--file", "review.json")
        if not r.ok:
            raise HarnessError(r.brief(800))
        checksum = json.loads(r.out)["checksum"]
        f = self.root / f"review-{checksum[:8]}.json"
        f.write_text(r.out)
        return f, checksum

    def publish(self, f):
        return self.intent("publish", "--file", f.name, "--reviewed")

    def send(self, title):
        """Publish as test setup: the message must be on the hub afterwards."""
        f, checksum = self.message(title)
        for _ in range(4):
            r = self.publish(f)
            if r.ok:
                return checksum
        raise HarnessError("setup publish: " + r.brief(800))

    def recover(self, *args):
        """Repeat a command after a crash; say what it took to succeed."""
        errors = []
        for how in ("plain retry", "plain retry", "--reconcile", "lock file removed by hand"):
            extra = ["--reconcile"] if args[0] == "process" and "retry" not in how else []
            if how.startswith("lock"):
                clear_git_locks(self)
            r = self.intent(*args, *extra)
            if r.ok:
                return how, errors
            errors.append(r.text()[-170:])
        return "stuck", errors

    def rows(self, all_=True):
        for _ in range(4):
            r = self.raw(self.lab.aida, "intent", "list", "--json", *(["--all"] if all_ else []))
            if r.ok:
                break
        if not r.ok:
            raise HarnessError(r.brief(800))
        return {row["checksum"]: row for row in json.loads(r.out)}

    def state(self, checksum):
        return self.rows().get(checksum, {}).get("state", "absent")

    def specs(self, title):
        """How many requirements in this clone's own store carry this title."""
        n = 0
        for f in (self.root / ".aida-store" / "objects").rglob("*.yaml"):
            n += f"title: {title}" in f.read_text().splitlines()
        return n

    def journal(self, checksum):
        return (self.root / f".git/aida-intake/operation-{checksum}.json").exists()


class Lab:
    def __init__(self, root, aida):
        self.root, self.aida = root, aida
        self.hub = root / "hub.git"
        self.clones, self.cases, self.log = [], [], []
        self.calls, self.spurious = 0, 0
        self.remotes = {}
        (root / "tmp").mkdir()
        self.git("init", "-q", "--bare", "-b", "main", self.hub, cwd=root)

    def fresh_pair(self, name, i):
        """A producer and a processor with new identities and empty branches."""
        self.w, self.h = f"a{i:031x}", f"b{i:031x}"
        self.work = Clone(self, "work", f"work-{name}")
        self.home = Clone(self, "home", f"home-{name}", store=True)
        self.assert_no_real_remote()
        enrolled(self.work.enroll("producer", self.w, self.w, self.h),
                 self.home.enroll("processor", self.h, self.w))
        self.assert_no_real_remote()

    def note(self, clone, args):
        self.log.append(f"[{clone.name}] aida intent " + " ".join(
            shlex.quote(str(a)).replace(str(self.root), "$LAB") for a in args))

    def git(self, *args, cwd=None, data=None):
        env = {"PATH": "/usr/bin:/bin", "HOME": str(self.root / "tmp"),
               "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
               "GIT_AUTHOR_NAME": "AIDA Intake", "GIT_AUTHOR_EMAIL": "intake@invalid",
               "GIT_COMMITTER_NAME": "AIDA Intake", "GIT_COMMITTER_EMAIL": "intake@invalid"}
        p = subprocess.run([GIT, *map(str, args)], cwd=cwd or self.hub, env=env,
                           input=data, capture_output=True, text=True)
        if p.returncode:
            raise HarnessError(f"git {args}: {p.stderr}")
        return p.stdout.strip()

    def tip(self, branch):
        out = self.git("for-each-ref", "--format=%(objectname)", f"refs/heads/{branch}")
        return out or None

    def commit_files(self, files, parent=None):
        """Build a commit on the hub from {path: bytes}, as an outside writer would."""
        tree_dirs = {}
        for path, body in files.items():
            folder, name = path.split("/")
            blob = self.git("hash-object", "-w", "--stdin", data=body)
            tree_dirs.setdefault(folder, []).append(f"100644 blob {blob}\t{name}\n")
        top = "".join(
            f"040000 tree {self.git('mktree', data=''.join(e))}\t{d}\n"
            for d, e in tree_dirs.items())
        args = ["commit-tree", self.git("mktree", data=top)]
        if parent:
            args += ["-p", parent]
        return self.git(*args, data="Record reviewed intake data\n")

    def files_at(self, commit):
        return {p: self.git("cat-file", "blob", f"{commit}:{p}")
                for p in self.git("ls-tree", "-r", "--name-only", commit).splitlines()}

    def hook(self, name, body):
        f = self.hub / "hooks" / name
        if body is None:
            f.unlink(missing_ok=True)
        else:
            f.write_text("#!/bin/sh\n" + body)
            f.chmod(0o755)

    def assert_no_real_remote(self):
        """Record `git remote -v` everywhere; go on only if every one is empty."""
        self.remotes["hub.git"] = self.git("remote", "-v")
        for c in self.clones:
            repos = {c.name: c.root}
            if (c.root / ".aida-store").exists():
                repos[f"{c.name}/.aida-store"] = c.root / ".aida-store"
            if (c.root / ".git/aida-intake/worktree").exists():
                repos[f"{c.name}/.git/aida-intake/worktree"] = c.root / ".git/aida-intake/worktree"
            for name, path in repos.items():
                self.remotes[name] = c.must(GIT, "-C", path, "remote", "-v")
            profile = c.root / ".git/aida-intake/profile.json"
            if profile.exists() and json.loads(profile.read_text())["remote"] != str(self.hub):
                raise HarnessError(f"{c.name} is enrolled to another destination")
        found = {k: v for k, v in self.remotes.items() if v}
        if found:
            raise HarnessError(f"real remote configured: {found}")

    def case(self, name, expected, actual, held, lost="no", twice="no", silent="no"):
        self.cases.append(dict(name=name, expected=expected, actual=actual, held=bool(held),
                               lost=lost, twice=twice, silent=silent, commands=self.log))
        self.log = []
        print(f"{'ok ' if held else 'GAP'}  {name}\n       {actual}", flush=True)


def enrolled(*results):
    for r in results:
        if not r.ok:
            raise HarnessError("enroll: " + r.brief(800))


def yes(flag):
    return "YES" if flag else "no"


# --- round trips ------------------------------------------------------------

def round_trips(lab):
    work, home = lab.work, lab.home
    f, c = work.message("Round trip create")
    p, l, r = work.publish(f), home.intent("pull", "--json"), None
    seen = home.state(c)
    r = home.intent("process", c, "--action", "create", "--json")
    back = work.intent("pull", "--json")
    n = home.specs("Round trip create")
    lab.case("work to home: publish, pull, create, receipt",
             "one draft spec at home; work sees the receipt",
             f"home saw it as {seen}; {n} spec(s); work now sees {work.state(c)}",
             all(x.ok for x in (p, l, r, back)) and n == 1 and work.state(c) == "processed")

    f, d = work.message("Round trip comment")
    target = json.loads(r.out).get("destination", "") if r.ok else ""
    work.publish(f)
    r2 = home.intent("process", d, "--action", "comment", "--target", target, "--json")
    work.intent("pull")
    lab.case("work to home: comment on an existing spec",
             "comment added, receipt returned", f"{r2.brief()}; work sees {work.state(d)}",
             r2.ok and work.state(d) == "processed")

    touched = [str(p) for c_ in lab.clones for p in c_.root.rglob("NEVER")]
    lab.case("message text is never run", "the $(touch NEVER) body creates no file",
             f"{len(touched)} file(s) created", not touched)

    second = home.enroll("producer", HOME_OUT, HOME_OUT, WORK_IN)
    lab.case("both directions from one clone",
             "a machine can send and receive from the clone it works in",
             second.brief(), second.ok)

    out, inn = lab.home_out, lab.work_in
    f, e = out.message("Home to work")
    p = out.publish(f)
    g = inn.intent("pull")
    r = inn.intent("process", e, "--action", "dismiss", "--json")
    b = out.intent("pull")
    lab.case("home to work, with a second clone per machine",
             "work processes it; home sees the receipt",
             f"home now sees {out.state(e)}",
             all(x.ok for x in (p, g, r, b)) and out.state(e) == "processed")


def review(lab):
    work, home = lab.work, lab.home
    finding = dict(severity="minor", blocking=True, title="Loopback finding",
                   body="Made-up finding", file="src/lib.rs", line=1)
    f, fc = work.review("finding", finding)
    work.publish(f)
    r = home.intent("process", fc, "--action", "create", "--json")
    work.intent("pull")
    lab.case("review finding becomes a draft spec", "one draft spec, receipt returned",
             f"{home.specs('Loopback finding')} spec(s); work sees {work.state(fc)}",
             r.ok and home.specs("Loopback finding") == 1 and work.state(fc) == "processed")

    verdict = dict(pr=7, head_sha="1" * 40, decision="request-changes",
                   blocking_findings=[fc], reviewer_node=lab.w)
    v, vc = work.review("review-verdict", verdict)
    p = work.intent("publish", "--file", v.name)
    home.intent("pull")
    arrived = home.state(vc)
    tries = [home.intent("process", vc, "--action", a) for a in ("create", "dismiss")]
    work.intent("pull")
    lab.case("review verdict round trip",
             "home can accept or dismiss the verdict and work gets a receipt",
             f"publish exit {p.code}; home lists it as {arrived}; process: {tries[0].brief(120)}; "
             f"work still sees {work.state(vc)}",
             work.state(vc) == "processed")

    before = lab.tip(f"aida-feedback-{lab.w}")
    v, _ = work.review("review-verdict", dict(verdict, pr=8, reviewer_node=ROGUE))
    r = work.intent("publish", "--file", v.name)
    lab.case("verdict naming another machine", "refused before the push", r.brief(),
             not r.ok and lab.tip(f"aida-feedback-{lab.w}") == before)


# --- faults -----------------------------------------------------------------

def stale(lab):
    work, home = lab.work, lab.home
    sums = []
    for i in range(3):
        f, c = work.message(f"Stale {i}")
        work.publish(f)
        sums.append(c)
    listed = home.intent("list", "--json")
    blind = not any(c in listed.out for c in sums)
    lab.case("stale clone: list without pull",
             "list shows the messages, or says how old its view is",
             f"exit {listed.code}, {'none' if blind else 'some'} of 3 waiting messages shown, "
             f"stderr: {listed.err.strip() or 'empty'}",
             not blind or "pull" in listed.err or "age" in listed.err, silent=yes(blind))
    r = home.intent("process", sums[2], "--action", "dismiss")
    home.intent("pull")
    got = [home.state(c) for c in sums]
    lab.case("stale clone: process without pull",
             "process fetches first; earlier messages stay pending", f"{r.brief(90)}; states {got}",
             r.ok and got == ["pending", "pending", "processed"])
    for c in sums[:2]:
        home.intent("process", c, "--action", "dismiss")

    twin = Clone(lab, "work", "work-restored")
    twin.enroll("producer", lab.w, lab.w, lab.h)
    f, c = work.message("Before the stale producer")
    work.publish(f)
    f, d = twin.message("From the stale producer")
    r = twin.publish(f)
    home.intent("pull")
    lab.case("stale producer clone publishes", "fast-forwards first, both messages arrive",
             f"{r.brief(90)}; home sees {home.state(c)}, {home.state(d)}",
             r.ok and home.state(c) == home.state(d) == "pending")


def rejected(lab):
    work, home = lab.work, lab.home
    lab.hook("pre-receive", "echo refused-by-hub >&2\nexit 1\n")
    f, c = work.message("Rejected push")
    r = work.publish(f)
    lab.case("rejected push: publish", "non-zero exit with the hub's reason", r.brief(),
             not r.ok and "refused-by-hub" in r.text())
    f.unlink()
    lab.hook("pre-receive", None)
    again = work.intent("publish", "--json")
    home.intent("pull")
    arrived = home.state(c)
    lab.case("rejected push: `publish` without --file, after the hub recovers",
             "sends the retained message, or says nothing was retained",
             f"{again.brief(120)}; home sees {arrived}",
             arrived == "pending" or not again.ok,
             lost=yes(arrived == "absent"), silent=yes(again.ok and arrived == "absent"))

    f, c = work.message("Rejected receipt")
    work.publish(f)
    lab.hook("pre-receive", "echo refused-by-hub >&2\nexit 1\n")
    r1 = home.intent("process", c, "--action", "create")
    lab.hook("pre-receive", None)
    waiting = home.journal(c)
    r2 = home.intent("process", c, "--action", "create")
    work.intent("pull")
    n = home.specs("Rejected receipt")
    lab.case("rejected push: receipt after the spec was written",
             "error names the retry; the retry writes no second spec",
             f"first {r1.brief(130)}; journal kept: {waiting}; retry exit {r2.code}; {n} spec(s)",
             not r1.ok and waiting and r2.ok and n == 1 and work.state(c) == "processed",
             twice=yes(n > 1))


def duplicate(lab):
    work, home = lab.work, lab.home
    branch = f"aida-feedback-{lab.w}"
    f, c = work.message("Duplicate")
    work.publish(f)
    tip = lab.tip(branch)
    r = work.publish(f)
    home.intent("process", c, "--action", "create")
    r2 = home.intent("process", c, "--action", "create")
    n = home.specs("Duplicate")
    lab.case("duplicate message, then processed twice", "one commit, one spec",
             f"second publish exit {r.code}, branch moved: {lab.tip(branch) != tip}; "
             f"second process exit {r2.code}; {n} spec(s)",
             r.ok and lab.tip(branch) == tip and r2.ok and n == 1, twice=yes(n != 1))


def changed(lab):
    """Uses its own hub branches so the damage stays inside this case."""
    prod, proc = "1" * 32, "2" * 32
    work = Clone(lab, "work", "work-tamper")
    home = Clone(lab, "home", "home-tamper")
    work.enroll("producer", prod, prod, proc)
    home.enroll("processor", proc, prod)
    branch = f"aida-feedback-{prod}"
    f, c = work.message("Original")
    work.publish(f)
    home.intent("pull")
    good = lab.tip(branch)
    path = f"observations/{c}.json"
    files = lab.files_at(good)

    edited = dict(files, **{path: files[path].replace("Original", "Tampered")})
    lab.git("update-ref", f"refs/heads/{branch}", lab.commit_files(edited, good))
    r = home.intent("pull")
    title = home.rows()[c]["title"]
    lab.case("changed after publishing: edited in a new commit",
             "refused, home keeps the original", f"{r.brief(150)}; home still has '{title}'",
             not r.ok and title == "Original")

    other, oc = work.message("Replacement")
    swapped = {f"observations/{oc}.json": other.read_text()}
    forged = lab.commit_files(swapped)
    lab.git("update-ref", f"refs/heads/{branch}", forged)
    r = home.intent("pull")
    blocked = home.intent("process", c, "--action", "dismiss")
    lab.case("changed after publishing: history replaced by a force push",
             "refused, nothing accepted", f"{r.brief(130)}; home sees {home.state(oc)} for the forgery",
             not r.ok and home.state(oc) == "absent")
    lab.case("after a force push: messages home already holds",
             "can still be processed", f"process: {blocked.brief(150)}", blocked.ok)

    fresh = Clone(lab, "home", "home-fresh")
    fresh.enroll("processor", proc, prod)
    r = fresh.intent("pull")
    lost = fresh.state(c) == "absent"
    lab.case("history replaced, then read by a newly enrolled home clone",
             "the replacement is noticed", f"pull exit {r.code}; original {fresh.state(c)}, "
             f"forgery {fresh.state(oc)}", not r.ok, lost=yes(lost), silent=yes(r.ok))


def unenrolled(lab):
    home, work = lab.home, lab.work
    bare = Clone(lab, "rogue", "rogue-unenrolled")
    f, _ = bare.message("Not enrolled")
    r = bare.publish(f)
    lab.case("clone that is not enrolled publishes", "refused", r.brief(), not r.ok)

    own = Clone(lab, "rogue", "rogue-own-id")
    own.enroll("producer", ROGUE, ROGUE, lab.h)
    f, c = own.message("Unknown writer")
    r = own.publish(f)
    home.intent("pull")
    lab.case("unknown machine with its own ID", "home never takes it in",
             f"publish exit {r.code}; home sees {home.state(c)}", home.state(c) == "absent")

    spoof = Clone(lab, "rogue", "rogue-as-work")
    spoof.enroll("producer", lab.w, lab.w, lab.h)
    f, c = spoof.message("Spoofed writer")
    r = spoof.publish(f)
    p = home.intent("pull")
    w = work.intent("pull")
    taken = home.state(c)
    lab.case("unknown machine that uses the work machine's ID",
             "home or work notices the foreign write",
             f"publish exit {r.code}; home pull exit {p.code}, sees {taken}; "
             f"work pull exit {w.code}, sees {work.state(c)}",
             taken == "absent" or not w.ok, silent=yes(taken != "absent" and w.ok))

    fake = Clone(lab, "rogue", "rogue-as-home")
    fake.enroll("processor", lab.h, lab.w)
    f, c = work.message("Suppressed by a forged receipt")
    work.publish(f)
    r = fake.intent("process", c, "--action", "dismiss")
    home.intent("pull")
    hidden = c not in home.rows(all_=False)
    mine = home.intent("process", c, "--action", "create")
    n = home.specs("Suppressed by a forged receipt")
    lab.case("unknown machine that forges a home receipt",
             "home still shows and processes the message",
             f"forged receipt exit {r.code}; hidden from home's pending list: {hidden}; "
             f"home process: {mine.brief(110)}; {n} spec(s)",
             not hidden and mine.ok, lost=yes(hidden and n == 0), silent=yes(hidden))


def wait_for(path, secs=30):
    end = time.monotonic() + secs
    while not path.exists():
        if time.monotonic() > end:
            raise HarnessError(f"{path.name} never appeared")
        time.sleep(0.02)


def kill_group(p):
    try:
        os.killpg(p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    p.communicate()


def descendants(pid):
    kids = {}
    for d in Path("/proc").iterdir():
        if d.name.isdigit():
            try:
                stat = (d / "stat").read_text()
            except OSError:
                continue
            kids.setdefault(int(stat.rsplit(")", 1)[1].split()[1]), []).append(int(d.name))
    out, todo = [], [pid]
    while todo:
        new = kids.get(todo.pop(), [])
        out += new
        todo += new
    return out


def parent_only(p):
    p.kill()
    p.wait()


def power_cut(p):
    """SIGKILL the command and everything it started, at one moment."""
    if p.poll() is None:
        os.kill(p.pid, signal.SIGSTOP)
        for pid in descendants(p.pid):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        p.kill()
    p.wait()


def clear_git_locks(clone):
    """What a person would do by hand after a crash, inside this lab only."""
    for f in list((clone.root / ".git").rglob("*.lock")):
        if f.name in ("index.lock", "HEAD.lock", "config.lock") or "refs" in f.parts:
            f.unlink()


def killed(lab, sweep):
    work, home = lab.work, lab.home
    mark = lab.root / "tmp" / "in-hook"
    for hook, when in (("pre-receive", "before the hub took the push"),
                       ("post-receive", "after the hub took the push")):
        mark.unlink(missing_ok=True)
        f, c = work.message(f"Killed {hook}")
        lab.hook(hook, f"touch {shlex.quote(str(mark))}\nsleep 3\n")
        p = work.popen(lab.aida, "intent", "publish", "--file", f.name, "--reviewed")
        wait_for(mark)
        kill_group(p)
        lab.hook(hook, None)
        time.sleep(3.5)
        r = work.publish(f)
        home.intent("pull")
        commits = lab.git("log", "--format=%H", f"aida-feedback-{lab.w}", "--",
                          f"observations/{c}.json").split()
        lab.case(f"publish killed {when}", "the same command finishes the job, one commit",
                 f"retry exit {r.code}; home sees {home.state(c)}; {len(commits)} commit(s)",
                 r.ok and home.state(c) == "pending" and len(commits) == 1,
                 lost=yes(home.state(c) == "absent"), twice=yes(len(commits) > 1))

    c = work.send("Kill timing probe")
    full = home.intent("process", c, "--action", "create").secs
    f, c = work.message("Publish timing probe")
    full_pub = work.publish(f).secs

    def sweep_over(label, args_for, stop, sender, secs, count):
        tally, errors = {}, []
        for i in range(sweep):
            title = f"{label} {i:02d}"
            args = args_for(title)
            p = sender.popen(lab.aida, "intent", *args)
            time.sleep(secs * (i + 0.5) / sweep)
            stop(p)
            time.sleep(1.5)
            how, seen = sender.recover(*args)
            errors += seen
            n = count(title, args)
            for key in [how] + ["lost"] * (n == 0) + ["twice"] * (n > 1):
                tally[key] = tally.get(key, 0) + 1
        lab.log = [f"[{sender.name}] {label}: killed at {sweep} points across `aida intent "
                   f"{args[0]}` ({secs:.1f} s), then the same command until it succeeds"]
        lab.case(label, "one result each; the plain command recovers",
                 f"{tally}; {' | '.join(sorted(set(errors))) or 'no errors'}",
                 set(tally) == {"plain retry"}, lost=yes("lost" in tally),
                 twice=yes("twice" in tally))

    def publish_args(title):
        return "publish", "--file", work.message(title)[0].name, "--reviewed"

    def on_hub(title, args):
        checksum = json.loads((work.root / args[2]).read_text())["checksum"]
        return len(lab.git("log", "--format=%H", f"aida-feedback-{lab.w}", "--",
                           f"observations/{checksum}.json").split())

    sweep_over("publish, power cut", publish_args, power_cut, work, full_pub, on_hub)
    for label, stop in (("process, only the parent killed", parent_only),
                        ("process, power cut", power_cut)):
        lab.fresh_pair(stop.__name__.replace("_", "-"), 100 + (stop is power_cut))
        work, home = lab.work, lab.home
        sweep_over(label, lambda t: ("process", lab.work.send(t), "--action", "create"),
                   stop, home, full, lambda t, _: lab.home.specs(t))


def orphan(lab):
    """The orphaned writer still waits for the store lock while a person retries."""
    work, home = lab.work, lab.home
    title = "Orphaned writer"
    f, c = work.message(title)
    work.publish(f)
    home.intent("pull")
    with open(home.root / ".aida-store/.aida/store-write.lock", "a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        p = home.popen(lab.aida, "intent", "process", c, "--action", "create")
        journal = home.root / f".git/aida-intake/operation-{c}.json"
        wait_for(journal, 90)
        first = journal.read_bytes()
        time.sleep(2)
        writers = len(descendants(p.pid))
        parent_only(p)
        plain = home.intent("process", c, "--action", "create")
        lab.note(home, ["process", c, "--action", "create", "--reconcile"])
        p2 = home.popen(lab.aida, "intent", "process", c, "--action", "create", "--reconcile")
        # Release the lock only when the second operation has its own journal.
        end = time.monotonic() + 25
        while p2.poll() is None and time.monotonic() < end:
            if journal.exists() and journal.read_bytes() not in (b"", first):
                break
            time.sleep(0.05)
        time.sleep(1)
    out, err = p2.communicate(timeout=120)
    time.sleep(5)
    n = home.specs(title)
    lab.case("process killed while the store is busy, then --reconcile at once",
             "--reconcile notices that the old writer still runs; one spec",
             f"{writers} writer(s) left behind; plain retry: {plain.brief(120)}; "
             f"--reconcile exit {p2.returncode}; {n} spec(s)",
             n == 1, lost=yes(n == 0), twice=yes(n > 1), silent=yes(n > 1 and p2.returncode == 0))


def both(procs):
    out = [None] * len(procs)

    def go(i, fn):
        out[i] = fn()
    ts = [threading.Thread(target=go, args=x) for x in enumerate(procs)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    return out


def processors(lab):
    work, home = lab.work, lab.home
    f, c = work.message("Two in one clone")
    work.publish(f)
    home.intent("pull")
    a, b = both([lambda: home.intent("process", c, "--action", "create")] * 2)
    n = home.specs("Two in one clone")
    lab.case("two processors at once, same clone", "one spec; the other waits or says busy",
             f"exits {a.code} and {b.code}; {n} spec(s); "
             f"{next((x.brief(110) for x in (a, b) if not x.ok), 'both succeeded')}",
             n == 1 and (a.ok or b.ok), lost=yes(n == 0), twice=yes(n > 1))

    twin = Clone(lab, "home2", "home-twin", store=True)
    twin.enroll("processor", lab.h, lab.w)
    f, c = work.message("Two clones one ID")
    work.publish(f)
    a, b = both([lambda: home.intent("process", c, "--action", "create"),
                 lambda: twin.intent("process", c, "--action", "create")])
    n = home.specs("Two clones one ID") + twin.specs("Two clones one ID")
    loser = next((x for x in (a, b) if not x.ok), None)
    lab.case("two processors at once, two clones with the same ID and separate stores",
             "one spec in total, or the second one is reported",
             f"exits {a.code} and {b.code}; {n} spec(s) in total; "
             f"{loser.brief(200) if loser else 'no error'}",
             n == 1 or loser is not None, twice=yes(n > 1), silent=yes(n > 1 and not loser))

    other = Clone(lab, "home3", "home-second-id", store=True)
    other.enroll("processor", HOME_2, lab.w)
    f, c = work.message("Two processor IDs")
    work.publish(f)
    a, b = both([lambda: home.intent("process", c, "--action", "create"),
                 lambda: other.intent("process", c, "--action", "create")])
    work.intent("pull")
    n = home.specs("Two processor IDs") + other.specs("Two processor IDs")
    lab.case("two processors at once, different IDs",
             "one spec in total, or somebody is told",
             f"exits {a.code} and {b.code}; {n} spec(s) in total; work sees {work.state(c)} once",
             n == 1 or not (a.ok and b.ok), twice=yes(n > 1), silent=yes(n > 1 and a.ok and b.ok))


def unreachable(lab):
    work, home = lab.work, lab.home
    f, waiting = work.message("Sent before the outage")
    work.publish(f)
    home.intent("pull")
    f, c = work.message("Sent during the outage")
    away = lab.root / "hub.away"
    lab.hub.rename(away)
    try:
        p, g = work.publish(f), home.intent("pull")
        d = home.intent("process", waiting, "--action", "create")
        early = home.specs("Sent before the outage")
    finally:
        away.rename(lab.hub)
    lab.case("hub unreachable: publish, pull and process",
             "each fails with a reason and changes nothing",
             f"publish exit {p.code}, pull exit {g.code}, process exit {d.code}; {early} spec(s); "
             f"{g.brief(130)}", not (p.ok or g.ok or d.ok) and early == 0)
    r = [work.publish(f), home.intent("pull"), home.intent("process", waiting, "--action", "create")]
    n = home.specs("Sent before the outage")
    lab.case("hub back again", "the same commands succeed, one spec",
             f"exits {[x.code for x in r]}; new message {home.state(c)}; {n} spec(s)",
             all(x.ok for x in r) and home.state(c) == "pending" and n == 1,
             lost=yes(home.state(c) == "absent"), twice=yes(n > 1))

    f, c = work.message("Slow hub")
    lab.hook("pre-receive", "sleep 33\n")
    r = work.publish(f)
    lab.hook("pre-receive", None)
    time.sleep(5)
    landed = c in "".join(lab.files_at(lab.tip(f"aida-feedback-{lab.w}")))
    again = work.publish(f)
    home.intent("pull")
    lab.case("hub slower than the 30 s limit", "fails with a reason; the retry is safe",
             f"{r.brief(110)} after {r.secs:.0f} s; landed anyway: {landed}; retry exit {again.code}; "
             f"home sees {home.state(c)}", not r.ok and again.ok and home.state(c) == "pending")


def local_limits(lab):
    """Conditions of the real home machine rather than of the transport."""
    work, home = lab.work, lab.home
    f, c = work.message("Busy store")
    work.publish(f)
    home.intent("pull")
    lock = home.root / ".aida-store/.aida/store-write.lock"
    with open(lock, "a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        r = home.intent("process", c, "--action", "create")
    n = home.specs("Busy store")
    r2 = home.intent("process", c, "--action", "create")
    n2 = home.specs("Busy store")
    lab.case("home store lock busy for longer than 30 s", "process waits for its turn",
             f"{r.brief(170)} after {r.secs:.0f} s, {n} spec(s); retry exit {r2.code}, {n2} spec(s)",
             r.ok and n2 == 1, lost=yes(n2 == 0), twice=yes(n2 > 1))

    loose = Clone(lab, "home", "home-umask")
    r = loose.enroll("processor", "3" * 32, lab.w, umask=0o002)
    lab.case("enroll with umask 0002 (the default on many desktops)", "enrolls", r.brief(), r.ok)


def growth(lab):
    """Put a long, valid history on the hub in one step, then use it."""
    seen = []
    stream = []
    branch = f"refs/heads/aida-feedback-{lab.w}"
    for n in range(1, 1601):
        msg = dict(version=1, kind="observation", category="observation",
                   title=f"Growth {n}", body="Made-up text")
        raw = json.dumps(msg, separators=(",", ":"))
        msg["checksum"] = hashlib.sha256(raw.encode()).hexdigest()
        body = json.dumps(msg, separators=(",", ":"))
        stream.append(f"commit {branch}\ncommitter AIDA Intake <intake@invalid> {1700000000 + n} "
                      f"+0000\ndata 28\nRecord reviewed intake data\n\n"
                      f"M 100644 inline observations/{msg['checksum']}.json\n"
                      f"data {len(body)}\n{body}\n")
        if n in (50, 200, 800, 1600):
            lab.git("fast-import", "--quiet", data="".join(
                ([f"reset {branch}\nfrom {lab.tip(branch[11:])}\n\n"] if seen else []) + stream))
            stream = []
            r = lab.home.intent("pull")
            seen.append((n, r))
    lab.case("long history: pull with 50, 200, 800 and 1,600 messages",
             "every pull works and stays under 10 s",
             "; ".join(f"{n}: {r.secs:.0f} s, exit {r.code}"
                       + ("" if r.ok else f" ({r.text()[:80]})") for n, r in seen),
             all(r.ok and r.secs < 10 for _, r in seen))


CASES = [("round", round_trips), ("review", review), ("stale", stale), ("rejected", rejected),
         ("duplicate", duplicate), ("changed", changed), ("unenrolled", unenrolled),
         ("kill", killed), ("orphan", orphan),
         ("processors", processors), ("unreachable", unreachable),
         ("local", local_limits), ("growth", growth)]


def run(lab, only, sweep):
    lab.home_out = Clone(lab, "home", "home-out")
    lab.work_in = Clone(lab, "work", "work-in")
    lab.assert_no_real_remote()
    enrolled(lab.home_out.enroll("producer", HOME_OUT, HOME_OUT, WORK_IN),
             lab.work_in.enroll("processor", WORK_IN, HOME_OUT))
    for i, (name, fn) in enumerate(CASES):
        if only and only not in name:
            continue
        lab.fresh_pair(name, i)
        lab.log = []
        fn(lab, sweep) if fn is killed else fn(lab)
        lab.assert_no_real_remote()
    lab.log = ["(all commands of this run)"]
    lab.case("no false alarms on a busy machine", "no command fails without a fault",
             f"{lab.spurious} of {lab.calls} commands failed with '{SPURIOUS}'", not lab.spurious)


def report(lab, version):
    out = ["# Intent loopback test", "", f"Binary: `{version}`", "",
           "`git remote -v`, read in each repository before its first push:", ""]
    out += [f"- {k}: {v or '(empty)'}" for k, v in lab.remotes.items()]
    out += ["",
           "| # | Case | Held | Lost | Twice | Silent |", "|---|---|---|---|---|---|"]
    for i, c in enumerate(lab.cases, 1):
        out.append(f"| {i} | {c['name']} | {'yes' if c['held'] else 'GAP'} | {c['lost']} "
                   f"| {c['twice']} | {c['silent']} |")
    for i, c in enumerate(lab.cases, 1):
        out += ["", f"## {i}. {c['name']}", "", f"- Expected: {c['expected']}",
                f"- Actual: {c['actual'].replace(str(lab.root), '$LAB')}", "- Commands:"]
        out += [f"  - `{x}`" for x in c["commands"]] or ["  - (same commands as the case above)"]
    return "\n".join(out) + "\n"


def make_lab_dir():
    root = Path(tempfile.mkdtemp(prefix=PREFIX))
    check_lab_dir(root)
    return root, root.lstat().st_ino


def check_lab_dir(root, inode=None):
    """Refuse a path that is a symlink, outside the temporary directory, or not ours."""
    st = root.lstat()
    if (root.is_symlink() or not root.is_dir() or st.st_uid != os.getuid()
            or root.resolve() != root
            or root.parent != Path(tempfile.gettempdir()).resolve()
            or not root.name.startswith(PREFIX)
            or (inode is not None and st.st_ino != inode)):
        raise HarnessError(f"unsafe lab folder, left alone: {root}")


def main():
    # A plain kill must still reach the cleanup below.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(2))
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--aida", default=shutil.which("aida"), help="binary to test")
    ap.add_argument("--only", help="run only case groups whose name contains this")
    ap.add_argument("--sweep", type=int, default=20, help="kill points in the process sweep")
    ap.add_argument("--report", type=Path, help="write the full record as Markdown")
    ap.add_argument("--keep", action="store_true", help="keep the temporary folder")
    a = ap.parse_args()
    if not a.aida:
        ap.error("no aida binary on PATH; pass --aida")
    os.umask(0o077)
    try:
        root, inode = make_lab_dir()
    except HarnessError as e:
        print(e, file=sys.stderr)
        return 2
    status = 2
    try:
        # A pinned copy: a rebuild of the live binary cannot change the run.
        pinned = root / "aida"
        shutil.copy2(Path(a.aida).resolve(), pinned)
        version = subprocess.run([pinned, "--version"], capture_output=True, text=True,
                                 env={"PATH": "/usr/bin:/bin", "HOME": str(root)}).stdout.strip()
        print(f"{version}\nlab: {root}\n")
        lab = Lab(root, pinned)
        try:
            run(lab, a.only, a.sweep)
            gaps = [c for c in lab.cases if not c["held"]]
            print(f"\n{len(lab.cases)} cases, {len(gaps)} gaps, "
                  + ", ".join(f"{k} {sum(c[k] == 'YES' for c in lab.cases)}"
                              for k in ("lost", "twice", "silent")))
            status = 1 if gaps else 0
        finally:
            if a.report:
                a.report.write_text(report(lab, version))
    except (HarnessError, subprocess.TimeoutExpired) as e:
        print(f"harness failed: {e}", file=sys.stderr)
    finally:
        if a.keep:
            print(f"kept {root}")
        else:
            check_lab_dir(root, inode)
            shutil.rmtree(root)
    return status


if __name__ == "__main__":
    sys.exit(main())
