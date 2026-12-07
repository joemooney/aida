#!/usr/bin/env python3
"""Loopback test of the `aida intent` channel between two isolated machines.

A bare repository stands in for the hub. Each "machine" has its own HOME, config
and writer identity, and reaches the other only through that bare repository.

Everything runs inside bubblewrap: own process namespace, no network, the host
file system read-only, the home folder hidden, and a private /tmp that holds the
whole lab. Signals reach only lab processes, and the lab disappears with the
namespace, so nothing on the host is deleted. Without a working bubblewrap the
script refuses to run.

    scripts/intent-loopback-test.py                 run everything, print a table
    scripts/intent-loopback-test.py --report r.md   also write the full record
                                                    (r.md must not exist yet)
    scripts/intent-loopback-test.py --only kill     run setup plus matching cases

The installed binary is used in place, not copied, so `aida session end` elsewhere
on this host accepts the lab's processes. With another build passed to --aida, or
after a new build is installed during the run, it can refuse until the test ends.

A case is inconclusive when its setup failed or its fault did not happen.
Exit status: 0 every property held, 1 at least one gap, 2 the harness failed,
3 no gap but at least one inconclusive case.
"""
# trace:SPIKE-717 | ai:claude
import argparse
import fcntl
import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HOME_OUT = "c" * 32  # producer on the home machine (other direction)
WORK_IN = "d" * 32  # processor on the work machine (other direction)
ROGUE = "e" * 32
HOME_2 = "f" * 32
GIT = shutil.which("git") or "/usr/bin/git"
# Reported when a finished child's output is read more than 100 ms late.
SPURIOUS = "output incomplete"
# Paths inside the sandbox.
LAB = Path("/tmp/lab")
BINARY = Path("/tmp/aida")
SCRIPT = Path("/tmp/intent-loopback-test.py")


class HarnessError(Exception):
    """A step that a case depends on failed: the case is inconclusive."""


class UnsafeLab(Exception):
    """The isolation does not hold: stop the whole run."""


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
        try:
            out, err = p.communicate(timeout=300)
        except subprocess.TimeoutExpired:
            power_cut(p)
            raise HarnessError(f"{self.name}: no end after 300 s: {args}") from None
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

    def setup(self, *args):
        """An `aida intent` command that a case depends on: it must succeed."""
        for _ in range(4):
            r = self.intent(*args)
            if r.ok:
                return r
        raise HarnessError(f"{self.name}: setup {args[0]}: {r.brief(800)}")

    def deliver(self, title, **kw):
        """Publish as test setup and return (file, checksum)."""
        f, checksum = self.message(title, **kw)
        self.setup("publish", "--file", f.name, "--reviewed")
        return f, checksum

    def send(self, title, **kw):
        return self.deliver(title, **kw)[1]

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

    def mentions(self, spec, text):
        """How often the text stands in this one spec of the clone's own store."""
        found = [f for f in (self.root / ".aida-store" / "objects").rglob("*.yaml")
                 if spec and spec.lower() in f.name.lower()]
        return sum(f.read_text().count(text) for f in found)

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
                raise UnsafeLab(f"{c.name} is enrolled to another destination")
        found = {k: v for k, v in self.remotes.items() if v}
        if found:
            raise UnsafeLab(f"real remote configured: {found}")

    def on_hub(self, writer, checksum):
        """How many commits on the hub carry this message."""
        if not self.tip(f"aida-feedback-{writer}"):
            return 0
        return len(self.git("log", "--format=%H", f"aida-feedback-{writer}", "--",
                            f"observations/{checksum}.json").split())

    def case(self, name, expected, actual, held, lost="no", twice="no", silent="no", needs=()):
        """`needs` lists (what had to be true for the case to count, whether it was)."""
        missing = [what for what, true in needs if not true]
        result = "inconclusive" if missing else "held" if held else "GAP"
        if missing:
            actual = f"not shown: {'; '.join(missing)}. {actual}"
            lost = twice = silent = "?"
        self.cases.append(dict(name=name, expected=expected, actual=actual, result=result,
                               lost=lost, twice=twice, silent=silent, commands=self.log))
        self.log = []
        print(f"{result:<12} {name}\n             {actual}", flush=True)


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
             all(x.ok for x in (p, l, r, back)) and n == 1 and work.state(c) == "processed",
             lost=yes(n == 0), twice=yes(n > 1))

    text = "Comment text 4711"
    d = work.send("Round trip comment", body=text + "\n")
    target = json.loads(r.out).get("destination", "") if r.ok else ""
    r2 = home.intent("process", d, "--action", "comment", "--target", target, "--json")
    work.setup("pull")
    written = home.mentions(target, text)
    lab.case("work to home: comment on an existing spec",
             "comment added once, receipt returned",
             f"exit {r2.code}; text found {written} time(s) in the spec; work sees {work.state(d)}",
             r2.ok and written == 1 and work.state(d) == "processed",
             lost=yes(written == 0), twice=yes(written > 1), needs=[("a target spec", target)])

    touched = [str(p) for c_ in lab.clones for p in c_.root.rglob("NEVER")]
    lab.case("message text is never run", "the $(touch NEVER) body creates no file",
             f"{len(touched)} file(s) created", not touched,
             needs=[("a processed message with that body", n == 1)])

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
    work.setup("publish", "--file", f.name, "--reviewed")
    r = home.intent("process", fc, "--action", "create", "--json")
    work.setup("pull")
    lab.case("review finding becomes a draft spec", "one draft spec, receipt returned",
             f"{home.specs('Loopback finding')} spec(s); work sees {work.state(fc)}",
             r.ok and home.specs("Loopback finding") == 1 and work.state(fc) == "processed",
             lost=yes(home.specs("Loopback finding") == 0))

    verdict = dict(pr=7, head_sha="1" * 40, decision="request-changes",
                   blocking_findings=[fc], reviewer_node=lab.w)
    v, vc = work.review("review-verdict", verdict)
    p = work.intent("publish", "--file", v.name)
    home.setup("pull")
    arrived = home.state(vc)
    tries = [home.intent("process", vc, "--action", a) for a in ("create", "dismiss")]
    work.setup("pull")
    lab.case("review verdict round trip",
             "home can accept or dismiss the verdict and work gets a receipt",
             f"publish exit {p.code}; home lists it as {arrived}; process: {tries[0].brief(120)}; "
             f"work still sees {work.state(vc)}",
             work.state(vc) == "processed",
             needs=[("the verdict reached home", p.ok and arrived != "absent")])

    before = lab.tip(f"aida-feedback-{lab.w}")
    v, _ = work.review("review-verdict", dict(verdict, pr=8, reviewer_node=ROGUE))
    r = work.intent("publish", "--file", v.name)
    lab.case("verdict naming another machine", "refused before the push", r.brief(),
             not r.ok and "must match enrolled producer" in r.text()
             and lab.tip(f"aida-feedback-{lab.w}") == before)


# --- faults -----------------------------------------------------------------

def stale(lab):
    work, home = lab.work, lab.home
    sums = [work.send(f"Stale {i}") for i in range(3)]
    listed = home.intent("list", "--json")
    blind = not any(c in listed.out for c in sums)
    lab.case("stale clone: list without pull",
             "list shows the messages, or says how old its view is",
             f"exit {listed.code}, {'none' if blind else 'some'} of 3 waiting messages shown, "
             f"stderr: {listed.err.strip() or 'empty'}",
             not blind or re.search(r"\b(pull|ago|stale|last updated)\b", listed.err),
             silent=yes(blind), needs=[("list ran", listed.ok)])
    r = home.intent("process", sums[2], "--action", "dismiss")
    home.setup("pull")
    got = [home.state(c) for c in sums]
    lab.case("stale clone: process without pull",
             "process fetches first; earlier messages stay pending", f"{r.brief(90)}; states {got}",
             r.ok and got == ["pending", "pending", "processed"])
    for c in sums[:2]:
        home.setup("process", c, "--action", "dismiss")

    twin = Clone(lab, "work", "work-restored")
    enrolled(twin.enroll("producer", lab.w, lab.w, lab.h))
    twin.setup("pull")
    c = work.send("Before the stale producer")
    f, d = twin.message("From the stale producer")
    r = twin.publish(f)
    home.setup("pull")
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
    home.setup("pull")
    arrived = home.state(c)
    told = not again.ok and re.search(r"nothing|not retained|no retained|--file", again.text())
    lab.case("rejected push: `publish` without --file, after the hub recovers",
             "sends the retained message, or says nothing was retained",
             f"{again.brief(120)}; home sees {arrived}",
             arrived == "pending" or told, lost=yes(arrived == "absent"),
             silent=yes(arrived == "absent" and not told),
             needs=[("the hub refused the first push", "refused-by-hub" in r.text())])

    c = work.send("Rejected receipt")
    lab.hook("pre-receive", "echo refused-by-hub >&2\nexit 1\n")
    r1 = home.intent("process", c, "--action", "create")
    lab.hook("pre-receive", None)
    waiting = home.journal(c)
    r2 = home.intent("process", c, "--action", "create")
    work.setup("pull")
    n = home.specs("Rejected receipt")
    lab.case("rejected push: receipt after the spec was written",
             "error names the retry; the retry writes no second spec",
             f"first {r1.brief(130)}; journal kept: {waiting}; retry exit {r2.code}; {n} spec(s)",
             not r1.ok and waiting and r2.ok and n == 1 and work.state(c) == "processed",
             lost=yes(n == 0), twice=yes(n > 1),
             needs=[("the hub refused the receipt", "refused-by-hub" in r1.text())])


def duplicate(lab):
    work, home = lab.work, lab.home
    branch = f"aida-feedback-{lab.w}"
    f, c = work.deliver("Duplicate")
    tip = lab.tip(branch)
    r = work.publish(f)
    home.intent("process", c, "--action", "create")
    r2 = home.intent("process", c, "--action", "create")
    n = home.specs("Duplicate")
    lab.case("duplicate message, then processed twice", "one commit, one spec",
             f"second publish exit {r.code}, branch moved: {lab.tip(branch) != tip}; "
             f"second process exit {r2.code}; {n} spec(s)",
             r.ok and lab.tip(branch) == tip and r2.ok and n == 1,
             lost=yes(n == 0), twice=yes(n > 1))


def changed(lab):
    """Uses its own hub branches so the damage stays inside this case."""
    prod, proc = "1" * 32, "2" * 32
    work = Clone(lab, "work", "work-tamper")
    home = Clone(lab, "home", "home-tamper")
    enrolled(work.enroll("producer", prod, prod, proc), home.enroll("processor", proc, prod))
    branch = f"aida-feedback-{prod}"
    c = work.send("Original")
    home.setup("pull")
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
    enrolled(fresh.enroll("processor", proc, prod))
    r = fresh.intent("pull")
    lost = fresh.state(c) == "absent"
    noticed = not r.ok and re.search(r"rewritten|diverged|replaced", r.text())
    lab.case("history replaced, then read by a newly enrolled home clone",
             "the replacement is noticed", f"pull exit {r.code}; original {fresh.state(c)}, "
             f"forgery {fresh.state(oc)}", noticed, lost=yes(lost), silent=yes(not noticed),
             needs=[("pull worked or named the rewrite", r.ok or noticed)])


def unenrolled(lab):
    home, work = lab.home, lab.work
    bare = Clone(lab, "rogue", "rogue-unenrolled")
    f, _ = bare.message("Not enrolled")
    r = bare.publish(f)
    lab.case("clone that is not enrolled publishes", "refused", r.brief(),
             not r.ok and "not enrolled" in r.text())

    own = Clone(lab, "rogue", "rogue-own-id")
    enrolled(own.enroll("producer", ROGUE, ROGUE, lab.h))
    f, c = own.message("Unknown writer")
    r = own.publish(f)
    home.setup("pull")
    lab.case("unknown machine with its own ID", "home never takes it in",
             f"publish exit {r.code}; home sees {home.state(c)}", home.state(c) == "absent",
             needs=[("the message is on the hub", r.ok and lab.on_hub(ROGUE, c) == 1)])

    spoof = Clone(lab, "rogue", "rogue-as-work")
    enrolled(spoof.enroll("producer", lab.w, lab.w, lab.h))
    f, c = spoof.message("Spoofed writer")
    r = spoof.publish(f)
    p = home.intent("pull")
    w = work.intent("pull")
    taken = home.state(c)
    lab.case("unknown machine that uses the work machine's ID",
             "home or work notices the foreign write",
             f"publish exit {r.code}; home pull exit {p.code}, sees {taken}; "
             f"work pull exit {w.code}, sees {work.state(c)}",
             taken == "absent" or not w.ok, silent=yes(taken != "absent" and w.ok),
             needs=[("the message is on the hub", r.ok and lab.on_hub(lab.w, c) == 1)])

    fake = Clone(lab, "rogue", "rogue-as-home")
    enrolled(fake.enroll("processor", lab.h, lab.w))
    c = work.send("Suppressed by a forged receipt")
    r = fake.intent("process", c, "--action", "dismiss")
    home.setup("pull")
    hidden = c not in home.rows(all_=False)
    mine = home.intent("process", c, "--action", "create")
    n = home.specs("Suppressed by a forged receipt")
    lab.case("unknown machine that forges a home receipt",
             "home still shows and processes the message",
             f"forged receipt exit {r.code}; hidden from home's pending list: {hidden}; "
             f"home process: {mine.brief(110)}; {n} spec(s)",
             not hidden and mine.ok and n == 1, lost=yes(n == 0), twice=yes(n > 1),
             silent=yes(hidden), needs=[("the forged receipt was published", r.ok)])


def wait_for(path, secs=30):
    end = time.monotonic() + secs
    while not path.exists():
        if time.monotonic() > end:
            raise HarnessError(f"{path.name} never appeared")
        time.sleep(0.02)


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


def alive(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] not in "ZX"
    except OSError:
        return False


def power_cut(p):
    """SIGKILL the command and everything it started; return once all of it is gone.

    Process numbers belong to the lab's own namespace: a reused one is still ours.
    """
    doomed = []
    if p.poll() is None:
        os.kill(p.pid, signal.SIGSTOP)
        doomed = descendants(p.pid)
        for pid in doomed:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        p.kill()
    p.wait()
    end = time.monotonic() + 10
    while any(alive(pid) for pid in doomed):
        if time.monotonic() > end:
            raise HarnessError("a killed command is still running")
        time.sleep(0.02)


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
        running = p.poll() is None
        power_cut(p)
        lab.hook(hook, None)
        landed = lab.on_hub(lab.w, c)
        r = work.publish(f)
        home.setup("pull")
        commits = lab.on_hub(lab.w, c)
        lab.case(f"publish killed {when}", "the same command finishes the job, one commit",
                 f"retry exit {r.code}; home sees {home.state(c)}; {commits} commit(s)",
                 r.ok and home.state(c) == "pending" and commits == 1,
                 lost=yes(home.state(c) == "absent"), twice=yes(commits > 1),
                 needs=[("publish was running when it was killed", running),
                        (f"the kill came {when}", landed == (hook == "post-receive"))])

    c = work.send("Kill timing probe")
    full = home.setup("process", c, "--action", "create").secs
    f, c = work.message("Publish timing probe")
    full_pub = work.setup("publish", "--file", f.name, "--reviewed").secs

    def sweep_over(label, args_for, stop, sender, secs, count, confirmed):
        """Kill at `sweep` points. A command that ended before its kill is no trial."""
        tally, errors, trials, missed = {}, [], 0, 0
        for i in range(sweep):
            delay = secs * (i + 0.5) / sweep
            for attempt in range(4):
                title = f"{label} {i:02d}.{attempt}"
                args = args_for(title)
                p = sender.popen(lab.aida, "intent", *args)
                time.sleep(delay)
                stop(p)
                if p.returncode == -signal.SIGKILL:
                    break
                missed += 1
                delay *= 0.8
            else:
                continue
            trials += 1
            time.sleep(1.5)
            how, seen = sender.recover(*args)
            errors += seen
            n = count(title, args)
            for key in ([how] + ["lost"] * (n == 0) + ["twice"] * (n > 1)
                        + ["not confirmed"] * (not confirmed(args))):
                tally[key] = tally.get(key, 0) + 1
        lab.log = [f"[{sender.name}] {label}: killed at {trials} points across `aida intent "
                   f"{args[0]}` ({secs:.1f} s), then the same command until it succeeds"]
        bad = set(tally) - {"plain retry"}
        lab.case(label, "one result each, seen by the other side; the plain command recovers",
                 f"{trials} kills ({missed} came too late and do not count): {tally}; "
                 f"{' | '.join(sorted(set(errors))) or 'no errors'}",
                 not bad, lost=yes("lost" in tally), twice=yes("twice" in tally),
                 needs=[(f"{sweep} kills that hit a running command", bad or trials == sweep)])

    def publish_args(title):
        return "publish", "--file", work.message(title)[0].name, "--reviewed"

    def checksum_of(args):
        return json.loads((work.root / args[2]).read_text())["checksum"]

    def home_has(args):
        home.setup("pull")
        return home.state(checksum_of(args)) == "pending"

    def work_has_receipt(args):
        lab.work.setup("pull")
        return lab.work.state(args[1]) == "processed"

    sweep_over("publish, power cut", publish_args, power_cut, work, full_pub,
               lambda _, args: lab.on_hub(lab.w, checksum_of(args)), home_has)
    for label, stop in (("process, only the parent killed", parent_only),
                        ("process, power cut", power_cut)):
        lab.fresh_pair(stop.__name__.replace("_", "-"), 100 + (stop is power_cut))
        work, home = lab.work, lab.home
        sweep_over(label, lambda t: ("process", lab.work.send(t), "--action", "create"),
                   stop, home, full, lambda t, _: lab.home.specs(t), work_has_receipt)


def orphan(lab):
    """The orphaned writer still waits for the store lock while a person retries."""
    work, home = lab.work, lab.home
    title = "Orphaned writer"
    c = work.send(title)
    home.setup("pull")
    with open(home.root / ".aida-store/.aida/store-write.lock", "a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        p = home.popen(lab.aida, "intent", "process", c, "--action", "create")
        journal = home.root / f".git/aida-intake/operation-{c}.json"
        wait_for(journal, 90)
        first = journal.read_bytes()
        time.sleep(2)
        writers = descendants(p.pid)
        parent_only(p)
        plain = home.intent("process", c, "--action", "create")
        lab.note(home, ["process", c, "--action", "create", "--reconcile"])
        p2 = home.popen(lab.aida, "intent", "process", c, "--action", "create", "--reconcile")
        # Release the lock only when the second operation has its own journal.
        end, second = time.monotonic() + 25, False
        while p2.poll() is None and time.monotonic() < end and not second:
            second = journal.exists() and journal.read_bytes() not in (b"", first)
            time.sleep(0.05)
        time.sleep(1)
        refused = not second and p2.poll() not in (None, 0)
        left = sum(alive(pid) for pid in writers)
    try:
        _, err = p2.communicate(timeout=120)
    except subprocess.TimeoutExpired:
        power_cut(p2)
        raise HarnessError("--reconcile did not end within 120 s") from None
    time.sleep(5)
    n = home.specs(title)
    lab.case("process killed while the store is busy, then --reconcile at once",
             "--reconcile notices that the old writer still runs; one spec",
             f"{left} old writer(s) still waiting; plain retry: {plain.brief(120)}; "
             f"--reconcile exit {p2.returncode} {err.strip()[-150:] if p2.returncode else ''}; "
             f"{n} spec(s)",
             n == 1, lost=yes(n == 0), twice=yes(n > 1), silent=yes(n > 1 and p2.returncode == 0),
             needs=[("the old writer outlived its parent", left),
                    ("--reconcile started a second write or refused", second or refused)])


def both(*calls):
    """Run the calls at the same time. An exception in one is raised here."""
    with ThreadPoolExecutor(len(calls)) as pool:
        return [f.result() for f in [pool.submit(fn) for fn in calls]]


BUSY = re.compile(r"\bbusy\b|held its lock")
DUPLICATE = re.compile(r"Orphaned duplicate spec write")


def processors(lab):
    work, home = lab.work, lab.home

    def race(title, a, b):
        """Both process one new message at once; a command that failed is repeated once."""
        c = work.send(title)
        for clone in {a, b}:
            clone.setup("pull")
        x, y = both(lambda: a.intent("process", c, "--action", "create"),
                    lambda: b.intent("process", c, "--action", "create"))
        again = [clone.intent("process", c, "--action", "create")
                 for clone, r in ((a, x), (b, y)) if not r.ok]
        work.setup("pull")
        n = sum(clone.specs(title) for clone in {a, b})
        named = any(DUPLICATE.search(r.text()) for r in (x, y, *again))
        failed = next((r for r in (x, y) if not r.ok), None)
        seen = (f"exits {x.code} and {y.code}; {n} spec(s); work sees {work.state(c)}; "
                + (f"{failed.brief(110)}; retry {again[0].brief(170)}" if failed else "no error"))
        flags = dict(lost=yes(n == 0), twice=yes(n > 1), silent=yes(n > 1 and not named))
        return n, named, failed, work.state(c) == "processed", seen, flags

    n, _, failed, receipt, seen, flags = race("Two in one clone", home, home)
    lab.case("two processors at once, same clone", "one spec; the other waits or says busy",
             seen, n == 1 and receipt and (not failed or BUSY.search(failed.text())), **flags)

    twin = Clone(lab, "home2", "home-twin", store=True)
    enrolled(twin.enroll("processor", lab.h, lab.w))
    n, named, _, receipt, seen, flags = race("Two clones one ID", home, twin)
    lab.case("two processors at once, two clones with the same ID and separate stores",
             "one spec in total, or the second one is reported as a duplicate",
             seen, receipt and (n == 1 or (n == 2 and named)), **flags)

    other = Clone(lab, "home3", "home-second-id", store=True)
    enrolled(other.enroll("processor", HOME_2, lab.w))
    n, named, _, receipt, seen, flags = race("Two processor IDs", home, other)
    lab.case("two processors at once, different IDs", "one spec in total, or somebody is told",
             seen, receipt and (n == 1 or (n == 2 and named)), **flags)


def unreachable(lab):
    work, home = lab.work, lab.home
    waiting = work.send("Sent before the outage")
    home.setup("pull")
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
             lost=yes(home.state(c) == "absent" or n == 0), twice=yes(n > 1))

    f, c = work.message("Slow hub")
    lab.hook("pre-receive", "sleep 33\n")
    r = work.publish(f)
    lab.hook("pre-receive", None)
    time.sleep(5)
    landed = c in "".join(lab.files_at(lab.tip(f"aida-feedback-{lab.w}")))
    again = work.publish(f)
    home.setup("pull")
    lab.case("hub slower than the 30 s limit", "fails with a reason; the retry is safe",
             f"{r.brief(110)} after {r.secs:.0f} s; landed anyway: {landed}; retry exit {again.code}; "
             f"home sees {home.state(c)}", not r.ok and again.ok and home.state(c) == "pending",
             lost=yes(home.state(c) == "absent"), needs=[("publish met the slow hub", r.secs > 25)])


def local_limits(lab):
    """Conditions of the real home machine rather than of the transport."""
    work, home = lab.work, lab.home
    title, hold = "Busy store", 45
    c = work.send(title)
    home.setup("pull")
    early = []
    with open(home.root / ".aida-store/.aida/store-write.lock", "a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)

        def release():
            early.append(home.specs(title))
            fcntl.flock(held, fcntl.LOCK_UN)
        timer = threading.Timer(hold, release)
        timer.start()
        r = home.intent("process", c, "--action", "create")
        timer.join()
    again = None if r.ok else home.intent("process", c, "--action", "create")
    time.sleep(2)
    work.setup("pull")
    n = home.specs(title)
    lab.case(f"home store lock busy for {hold} s", "process waits for its turn, then writes once",
             f"{r.brief(170)} after {r.secs:.0f} s; {early[0]} spec(s) while locked; "
             f"retry {f'exit {again.code}' if again else 'not needed'}; {n} spec(s) at the end, "
             f"work sees {work.state(c)}",
             r.ok and early == [0] and n == 1 and work.state(c) == "processed",
             lost=yes(n == 0), twice=yes(n > 1),
             needs=[("process met the held lock", early[0] or r.secs > 5)])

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
        try:
            lab.fresh_pair(name, i)
            lab.log = []
            fn(lab, sweep) if fn is killed else fn(lab)
        except HarnessError as e:
            lab.case(f"rest of the group '{name}'", "every case of the group runs", str(e)[:600],
                     False, needs=[("a setup step that worked", False)])
            for hook in ("pre-receive", "post-receive"):
                lab.hook(hook, None)
        lab.assert_no_real_remote()
    lab.log = ["(all commands of this run)"]
    lab.case("no false alarms on a busy machine", "no command fails without a fault",
             f"{lab.spurious} of {lab.calls} commands failed with '{SPURIOUS}'", not lab.spurious)


def report(lab, version):
    out = ["# Intent loopback test", "", f"Binary: `{version}`", "",
           "`git remote -v` in each repository, last read after its case group:", ""]
    out += [f"- {k}: {v or '(empty)'}" for k, v in lab.remotes.items()]
    out += ["",
           "| # | Case | Result | Lost | Twice | Silent |", "|---|---|---|---|---|---|"]
    for i, c in enumerate(lab.cases, 1):
        out.append(f"| {i} | {c['name']} | {c['result']} | {c['lost']} "
                   f"| {c['twice']} | {c['silent']} |")
    for i, c in enumerate(lab.cases, 1):
        out += ["", f"## {i}. {c['name']}", "", f"- Expected: {c['expected']}",
                f"- Actual: {c['actual'].replace(str(lab.root), '$LAB')}", "- Commands:"]
        out += [f"  - `{x}`" for x in c["commands"]] or ["  - (same commands as the case above)"]
    return "\n".join(out) + "\n"


def parse():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--aida", default=shutil.which("aida"), help="binary to test")
    ap.add_argument("--only", help="run only case groups whose name contains this: "
                    + ", ".join(name for name, _ in CASES))
    ap.add_argument("--sweep", type=int, default=20, help="kill points in each kill sweep")
    ap.add_argument("--report", type=Path, help="write the full record to this new file")
    ap.add_argument("--inside", type=int, nargs=2, help=argparse.SUPPRESS)
    a = ap.parse_args()
    if not a.aida:
        ap.error("no aida binary on PATH; pass --aida")
    if a.only is not None and not (a.only and any(a.only in name for name, _ in CASES)):
        ap.error(f"--only {a.only!r} matches no case group")
    if a.sweep < 1:
        ap.error("--sweep must be at least 1")
    return a


def sandbox(a, command, fds=()):
    """Start a command in bubblewrap. There is no way to run the lab without it."""
    home = Path.home().resolve()
    if home == Path("/"):
        raise UnsafeLab("the home folder is /, so it cannot be hidden")
    args = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
            "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "LANG", "C.UTF-8",
            "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev",
            "--tmpfs", "/run", "--tmpfs", home, "--tmpfs", "/tmp",
            # A bound file keeps its inode: a rebuild of the live binary cannot change the run.
            "--ro-bind", Path(a.aida).resolve(strict=True), BINARY,
            "--ro-bind", Path(__file__).resolve(), SCRIPT,
            "--chdir", "/tmp", "--", *command]
    return subprocess.Popen([str(x) for x in args], stdin=subprocess.DEVNULL, pass_fds=fds)


def check_inside():
    """Refuse to build a lab, or to signal anything, outside the sandbox made above."""
    mounts = [l.split() for l in Path("/proc/self/mounts").read_text().splitlines()]
    nets = [l.split(":")[0].strip() for l in Path("/proc/net/dev").read_text().splitlines()[2:]]
    if (Path("/proc/1/comm").read_text().strip() != "bwrap" or os.getppid() != 1
            or not os.statvfs("/").f_flag & os.ST_RDONLY or nets != ["lo"]
            or not any(m[1] == "/tmp" and m[2] == "tmpfs" for m in mounts)
            or {p.name for p in Path("/tmp").iterdir()} != {BINARY.name, SCRIPT.name}):
        raise UnsafeLab("not inside the sandbox this script creates")


def outside(a):
    """Start this script in the sandbox and pass its exit status on."""
    try:
        if sandbox(a, ["/usr/bin/true"]).wait(30):
            raise OSError("bwrap could not create the sandbox")
    except (OSError, UnsafeLab, subprocess.TimeoutExpired) as e:
        print(f"refused: this test runs only in a working bubblewrap sandbox: {e}", file=sys.stderr)
        return 2
    try:
        record = (os.open(a.report, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644) if a.report
                  else os.open(os.devnull, os.O_WRONLY))
    except OSError as e:
        print(f"refused: --report needs a new file: {e}", file=sys.stderr)
        return 2
    ready, done = os.pipe()
    command = ["/usr/bin/python3", "-I", SCRIPT, "--aida", BINARY, "--sweep", a.sweep,
               *(["--only", a.only] if a.only else []), "--inside", record, done]
    p = sandbox(a, command, fds=(record, done))
    os.close(done)
    finished = os.read(ready, 1)
    status = p.wait()
    # A crash of bwrap or of the script also exits 1; only a finished run writes the byte.
    return status if finished and status in (0, 1, 3) else 2


def main():
    a = parse()
    if not a.inside:
        return outside(a)
    record, done = a.inside
    os.umask(0o077)
    try:
        check_inside()
        LAB.mkdir()
        version = subprocess.run([BINARY, "--version"], capture_output=True, text=True,
                                 env={"PATH": "/usr/bin:/bin", "HOME": str(LAB)}).stdout.strip()
        print(f"{version}\n", flush=True)
        lab = Lab(LAB, BINARY)
        try:
            run(lab, a.only, a.sweep)
        finally:
            with open(record, "w") as f:
                f.write(report(lab, version))
    except (HarnessError, UnsafeLab) as e:
        print(f"harness failed: {e}", file=sys.stderr)
        return 2
    count = {k: sum(c["result"] == k for c in lab.cases) for k in ("held", "GAP", "inconclusive")}
    print(f"\n{len(lab.cases)} cases: {count['held']} held, {count['GAP']} gaps, "
          f"{count['inconclusive']} inconclusive; "
          + ", ".join(f"{k} {sum(c[k] == 'YES' for c in lab.cases)}"
                      for k in ("lost", "twice", "silent")), flush=True)
    os.write(done, b"1")
    return 1 if count["GAP"] else 3 if count["inconclusive"] else 0


if __name__ == "__main__":
    sys.exit(main())
