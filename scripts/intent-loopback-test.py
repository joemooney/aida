#!/usr/bin/env python3
"""Loopback test of the `aida intent` channel between two isolated machines.

A bare repository stands in for the hub. Each "machine" has its own HOME, config
and writer identity, and reaches the other only through that bare repository.

Everything runs inside bubblewrap: own process namespace, no network, and a file
system with only /usr (without /usr/local) and the loader's and user's tables from /etc, all read-only.
A private /tmp holds the whole lab. No host socket, home folder or repository is
visible. Signals reach only lab processes, and the lab disappears with the
namespace. Each run first proves that a service outside cannot be reached, and stops
if a socket or named pipe is left in any folder it shows. Without
a working bubblewrap the script refuses to run.

    scripts/intent-loopback-test.py                 run everything, print the full record
    scripts/intent-loopback-test.py --report r.md   write the full record to this new file
    scripts/intent-loopback-test.py --only kill     run setup plus matching cases

The installed binary is used in place, not copied, so `aida session end` elsewhere
on this host accepts the lab's processes. With another build passed to --aida it can
refuse until the test ends. If the binary is replaced during the run, the run stops.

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
import socket
import stat
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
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
NEVER = LAB / "NEVER"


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


def decode_list(output):
    # Older binaries emit just the rows. trace:BUG-2883 | ai:codex
    view = json.loads(output)
    return {"messages": view} if isinstance(view, list) else view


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

    def enroll(self, role, writer, producer, receipt=None, umask=0o077, *, inbox=False):
        args = ["enroll", "--remote", self.lab.hub, "--reviewed", "--role", role,
                "--writer-id", writer, "--producer-id", producer, "--json"]
        if receipt:
            args += ["--receipt-writer", receipt]
        if inbox:
            args += ["--inbox"]
        return self.intent(*args, umask=umask)

    def message(self, title, body=f"Made-up text: $(touch {NEVER})\n"):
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
        return {row["checksum"]: row for row in decode_list(r.out)["messages"]}

    def state(self, checksum):
        return self.rows().get(checksum, {}).get("state", "absent")

    def spec_files(self, title):
        """The requirements in this clone's own store that carry this title."""
        return [f for f in (self.root / ".aida-store" / "objects").rglob("*.yaml")
                if f"title: {title}" in f.read_text().splitlines()]

    def specs(self, title):
        return len(self.spec_files(title))

    def drafts(self, title):
        return sum("status: Draft" in f.read_text().splitlines() for f in self.spec_files(title))

    @property
    def store_lock(self):
        return (self.root / ".aida-store/.aida/store-write.lock").resolve()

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
                 self.home.enroll("processor", self.h, self.w, inbox=True))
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
        check_binary()
        missing = [what for what, true in needs if not true]
        result = "inconclusive" if missing else "held" if held else "GAP"
        if missing:
            actual = f"not shown: {'; '.join(missing)}. {actual}"
            lost = twice = silent = "?"
        self.cases.append(dict(name=name, expected=expected, actual=actual, result=result,
                               lost=lost, twice=twice, silent=silent, commands=self.log))
        self.log = []
        print(f"{result:<12} {name}\n             {actual}", flush=True)


def check_binary():
    """Stop if the tested binary was replaced: aida can then no longer start itself."""
    mounts = [l.split() for l in Path("/proc/self/mountinfo").read_text().splitlines()]
    if any(m[4] == str(BINARY) and m[3].endswith("//deleted") for m in mounts):
        raise UnsafeLab("the tested aida binary was replaced during the run; start it again")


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
    n, drafts = home.specs("Round trip create"), home.drafts("Round trip create")
    lab.case("work to home: publish, pull, create, receipt",
             "one draft spec at home; work sees the receipt",
             f"home saw it as {seen}; {n} spec(s), {drafts} draft(s); work now sees {work.state(c)}",
             all(x.ok for x in (p, l, r, back)) and seen == "pending" and n == drafts == 1 and work.state(c) == "processed",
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

    lab.case("message text is never run", "the $(touch ...) body creates no file",
             f"file created: {NEVER.exists()}", not NEVER.exists(),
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
             f"{home.specs('Loopback finding')} spec(s), {home.drafts('Loopback finding')} draft(s); "
             f"work sees {work.state(fc)}",
             r.ok and home.specs("Loopback finding") == home.drafts("Loopback finding") == 1 and work.state(fc) == "processed",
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
    view = decode_list(listed.out) if listed.ok else {"messages": []}
    shown = {row["checksum"] for row in view["messages"]}
    missing = len(set(sums) - shown)
    told = "last_pull" in view or re.search(r"\b(ago|stale|last (pull|updated)|run .*pull)\b", listed.err)
    lab.case("stale clone: list without pull",
             "list shows the messages, or says how old its view is",
             f"exit {listed.code}, {missing} of 3 waiting messages missing, "
             f"freshness {'reported' if told else 'missing'}, stderr: {listed.err.strip() or 'empty'}",
             not missing or told, silent=yes(missing and not told), needs=[("list ran", listed.ok)])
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
    waiting, first = home.journal(c), home.spec_files("Rejected receipt")
    work.setup("pull")
    before = work.state(c)
    r2 = home.intent("process", c, "--action", "create")
    work.setup("pull")
    last = home.spec_files("Rejected receipt")
    lab.case("rejected push: receipt after the spec was written",
             "error names the retry; the retry keeps that spec and sends the receipt",
             f"first {r1.brief(130)}; {len(first)} spec(s), journal kept: {waiting}, work sees "
             f"{before}; retry exit {r2.code}; {len(last)} spec(s), same one: {first == last}",
             not r1.ok and "rerun" in r1.text() and waiting and r2.ok and first == last
             and len(last) == 1 and work.state(c) == "processed",
             lost=yes(not last), twice=yes(len(last) > 1),
             needs=[("the hub refused the receipt", "refused-by-hub" in r1.text()),
                    ("the spec was written before the refusal", first),
                    ("no receipt reached work before the retry", before == "pending")])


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


def until(check, secs):
    """Wait for a condition and say whether it came true."""
    end = time.monotonic() + secs
    while not (found := check()):
        if time.monotonic() > end:
            return found
        time.sleep(0.02)
    return found


def lab_processes():
    """Every live process in the namespace except its init and this script."""
    out = []
    for d in Path("/proc").iterdir():
        if d.name.isdigit() and int(d.name) not in (1, os.getpid()):
            try:
                state = (d / "stat").read_text().rsplit(")", 1)[1].split()[0]
            except OSError:
                continue
            if state not in "ZX":
                out.append(int(d.name))
    return out


def having_open(path):
    """The lab processes that have this file open: they hold or wait for its lock."""
    out = set()
    for pid in lab_processes():
        try:
            if any(os.readlink(fd) == str(path) for fd in Path(f"/proc/{pid}/fd").iterdir()):
                out.add(pid)
        except OSError:
            continue
    return out


def quiet(secs=90):
    """Wait until no lab process is left, so nothing can still write."""
    if not until(lambda: not lab_processes(), secs):
        raise HarnessError("a lab process is still running")


def parent_only(p):
    p.kill()
    p.wait()
    return p.returncode == -signal.SIGKILL


def power_cut(p):
    """SIGKILL every lab process in one system call; True if the command was still running.

    kill(-1) reaches only this namespace, spares its init and this script, and leaves no
    moment in which a child could be started and missed.
    """
    if Path("/proc/1/comm").read_text() != "bwrap\n" or os.getppid() != 1:
        raise UnsafeLab("no lab namespace around this script")
    try:
        os.kill(-1, signal.SIGKILL)
    except ProcessLookupError:
        pass
    p.wait()
    quiet(10)
    return p.returncode == -signal.SIGKILL


@contextmanager
def store_locked(*clones):
    """Hold the store write locks of these clones; yields a function that releases them."""
    files = [open(c.store_lock, "a") for c in clones]
    try:
        for f in files:
            fcntl.flock(f, fcntl.LOCK_EX)
        yield lambda: [fcntl.flock(f, fcntl.LOCK_UN) for f in files]
    finally:
        for f in files:
            f.close()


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
        if not until(mark.exists, 30):
            raise HarnessError(f"the {hook} hook never ran")
        running = power_cut(p)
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
                if stop(p):
                    break
                if p.returncode:
                    tally["failed before the kill"] = tally.get("failed before the kill", 0) + 1
                    errors.append(p.communicate()[1].strip()[-170:])
                missed += 1
                delay *= 0.8
            else:
                continue
            trials += 1
            quiet()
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
    quiet()
    journal = home.root / f".git/aida-intake/operation-{c}.json"
    with store_locked(home) as release:
        p = home.popen(lab.aida, "intent", "process", c, "--action", "create")
        old = until(lambda: having_open(home.store_lock) - {p.pid}, 25)
        if not (old and journal.exists()):
            raise HarnessError("no writer reached the store lock")
        first = journal.read_bytes()
        killed_running = parent_only(p)
        plain = home.intent("process", c, "--action", "create")
        lab.note(home, ["process", c, "--action", "create", "--reconcile"])
        p2 = home.popen(lab.aida, "intent", "process", c, "--action", "create", "--reconcile")

        def second_writer():
            return (journal.exists() and journal.read_bytes() not in (b"", first)
                    and having_open(home.store_lock) - old - {p2.pid})
        until(lambda: p2.poll() is not None or second_writer(), 25)
        second, ended = bool(second_writer()), p2.poll() is not None
        waiting = old & having_open(home.store_lock)
        release()
    try:
        _, err = p2.communicate(timeout=120)
    except subprocess.TimeoutExpired:
        power_cut(p2)
        raise HarnessError("--reconcile did not end within 120 s") from None
    refused = ended and p2.returncode and re.search(
        r"still (be )?(running|alive|active|writing)|\bbusy\b|holds? .*lock", err)
    quiet()
    # After a refusal a person repeats the command once the old writer has ended.
    again = home.recover("process", c, "--action", "create") if p2.returncode else None
    quiet()
    work.setup("pull")
    n = home.specs(title)
    lab.case("process killed while the store is busy, then --reconcile at once",
             "--reconcile notices that the old writer still runs; one spec and a receipt",
             f"{len(waiting)} old writer(s) at the lock; plain retry: {plain.brief(120)}; "
             f"--reconcile exit {p2.returncode} {err.strip()[-150:] if p2.returncode else ''}; "
             f"second writer at the lock: {second}; {f'recovery: {again[0]}; ' if again else ''}"
             f"{n} spec(s); work sees {work.state(c)}",
             n == 1 and work.state(c) == "processed",
             lost=yes(n == 0), twice=yes(n > 1), silent=yes(n > 1 and p2.returncode == 0),
             needs=[("the command was running when it was killed", killed_running),
                    ("the old writer waited at the lock until the release", waiting),
                    ("--reconcile brought a second writer to the lock or named the old one",
                     second or refused)])


EARLIER = re.compile(r"earlier run for this message may still be writing")
BUSY = re.compile(rf"\bbusy\b|held its lock|{EARLIER.pattern}")
DUPLICATE = re.compile(r"Orphaned duplicate spec write")


def processors(lab):
    work, home = lab.work, lab.home

    def race(title, a, b):
        """Let both process one message, and release them only when both are in the middle."""
        c = work.send(title)
        for clone in {a, b}:
            clone.setup("pull")
        quiet()
        intake = (a.root / ".git/aida-intake/aida-transport.lock").resolve()

        def both_inside():
            if a is b:  # one writes, the other waits for the clone's intake lock
                return having_open(a.store_lock) and len(having_open(intake)) >= 2
            return having_open(a.store_lock) and having_open(b.store_lock)
        with ThreadPoolExecutor(2) as pool, store_locked(*{a, b}) as release:
            calls = [pool.submit(x.intent, "process", c, "--action", "create") for x in (a, b)]
            def refused():  # one waits to write, and the other was turned away meanwhile
                done = [f for f in calls if f.done()]
                return (a is b and having_open(a.store_lock) and len(done) == 1
                        and EARLIER.search(done[0].result().text()))
            met = bool(until(lambda: refused() or both_inside(), 20))
            met = met and (bool(refused()) or not any(f.done() for f in calls))
            release()
            first = [f.result() for f in calls]
        quiet()
        failed = [x for x in first if not x.ok]
        again = [clone.intent("process", c, "--action", "create")
                 for clone, x in zip((a, b), first) if not x.ok]
        work.setup("pull")
        n = sum(clone.specs(title) for clone in {a, b})
        named = any(DUPLICATE.search(x.text()) for x in first + again)
        seen = (f"exits {first[0].code} and {first[1].code}; {n} spec(s); work sees {work.state(c)}; "
                + ("; ".join(f"{x.brief(110)}, retry {y.brief(170)}" for x, y in zip(failed, again))
                   or "no error"))
        flags = dict(lost=yes(n == 0), twice=yes(n > 1), silent=yes(n > 1 and not named),
                     needs=[("both were processing at the same time", met)])
        good = len(failed) < 2 and work.state(c) == "processed"
        return n, named, failed, good, seen, flags

    n, _, failed, good, seen, flags = race("Two in one clone", home, home)
    lab.case("two processors at once, same clone", "one spec; the other waits or says busy",
             seen, n == 1 and good and all(BUSY.search(x.text()) for x in failed), **flags)

    twin = Clone(lab, "home2", "home-twin", store=True)
    enrolled(twin.enroll("processor", lab.h, lab.w, inbox=True))
    n, named, _, good, seen, flags = race("Two clones one ID", home, twin)
    lab.case("two processors at once, two clones with the same ID and separate stores",
             "one spec in total, or the second one is reported as a duplicate",
             seen, good and (n == 1 or (n == 2 and named)), **flags)

    other = Clone(lab, "home3", "home-second-id", store=True)
    enrolled(other.enroll("processor", HOME_2, lab.w, inbox=True))
    n, named, _, good, seen, flags = race("Two processor IDs", home, other)
    lab.case("two processors at once, different IDs", "one spec in total, or somebody is told",
             seen, good and (n == 1 or (n == 2 and named)), **flags)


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
        early, kept = home.specs("Sent before the outage"), home.state(waiting)
        journal = home.journal(waiting)
    finally:
        away.rename(lab.hub)
    lab.case("hub unreachable: publish, pull and process",
             "each fails with a reason and changes nothing",
             f"publish exit {p.code}, pull exit {g.code}, process exit {d.code}; {early} spec(s); "
             f"waiting message {kept}, journal left: {journal}; {g.brief(130)}",
             not (p.ok or g.ok or d.ok) and early == 0 and kept == "pending" and not journal,
             needs=[("each command met the missing hub",
                     all("does not appear to be a git repository" in x.text() for x in (p, g, d)))])
    r = [work.publish(f), home.intent("pull"), home.intent("process", waiting, "--action", "create")]
    n = home.specs("Sent before the outage")
    lab.case("hub back again", "the same commands succeed, one spec",
             f"exits {[x.code for x in r]}; new message {home.state(c)}; {n} spec(s)",
             all(x.ok for x in r) and home.state(c) == "pending" and n == 1,
             lost=yes(home.state(c) == "absent" or n == 0), twice=yes(n > 1))

    f, c = work.message("Slow hub")
    mark = lab.root / "tmp" / "slow-hook"
    lab.hook("pre-receive", f"touch {shlex.quote(str(mark))}\nsleep 33\n")
    r = work.publish(f)
    lab.hook("pre-receive", None)
    quiet()
    landed = c in "".join(lab.files_at(lab.tip(f"aida-feedback-{lab.w}")))
    again = work.publish(f)
    home.setup("pull")
    lab.case("hub slower than the 30 s limit", "fails with a reason; the retry is safe",
             f"{r.brief(110)} after {r.secs:.0f} s; landed anyway: {landed}; retry exit {again.code}; "
             f"home sees {home.state(c)}", not r.ok and again.ok and home.state(c) == "pending",
             lost=yes(home.state(c) == "absent"), needs=[("the slow hook ran", mark.exists()),
                    ("the time limit ended it", r.ok or "deadline exceeded" in r.text())])


def local_limits(lab):
    """Conditions of the real home machine rather than of the transport."""
    work, home = lab.work, lab.home
    title, hold = "Busy store", 45
    c = work.send(title)
    home.setup("pull")
    quiet()
    with ThreadPoolExecutor(1) as pool, store_locked(home) as release:
        call = pool.submit(home.intent, "process", c, "--action", "create")
        met = bool(until(lambda: having_open(home.store_lock), 25))
        time.sleep(hold)
        early = home.specs(title)
        release()
        r = call.result()
    quiet()
    how, errors = ("not needed", []) if r.ok else home.recover("process", c, "--action", "create")
    quiet()
    work.setup("pull")
    n = home.specs(title)
    lab.case(f"home store lock busy for {hold} s", "process waits for its turn, then writes once",
             f"{r.brief(170)} after {r.secs:.0f} s; {early} spec(s) while locked; "
             f"recovery: {how}{f' after: {errors[-1]}' if errors else ''}; {n} spec(s) at the end, "
             f"work sees {work.state(c)}",
             r.ok and early == 0 and n == 1 and work.state(c) == "processed",
             lost=yes(n == 0), twice=yes(n > 1), needs=[("a writer reached the held lock", met)])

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
    ap.add_argument("--report", type=Path, help="write the full record to this new file, not to the output")
    ap.add_argument("--inside", type=int, nargs=2, help=argparse.SUPPRESS)
    a = ap.parse_args()
    if not a.aida:
        ap.error("no aida binary on PATH; pass --aida")
    if a.only is not None and not (a.only and any(a.only in name for name, _ in CASES)):
        ap.error(f"--only {a.only!r} matches no case group")
    if a.sweep < 1:
        ap.error("--sweep must be at least 1")
    return a


def sandbox(a, command, fds=(), extra=(), **kw):
    """Start a command in bubblewrap. There is no way to run the lab without it."""
    args = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
            "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "LANG", "C.UTF-8",
            "--ro-bind", "/usr", "/usr", "--tmpfs", "/usr/local", "--remount-ro", "/usr/local"]
    for name in ("bin", "sbin", "lib", "lib64"):
        if Path("/", name).is_symlink():
            args += ["--symlink", f"usr/{name}", f"/{name}"]
        elif Path("/", name).exists():
            args += ["--ro-bind", f"/{name}", f"/{name}"]
    for name in ETC:
        args += ["--ro-bind-try", f"/etc/{name}", f"/etc/{name}"]
    args += ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
             # Bound, not copied. check_binary stops the run if the file is replaced.
             "--ro-bind", Path(a.aida).resolve(strict=True), BINARY,
             "--ro-bind", Path(__file__).resolve(), SCRIPT,
             *extra, "--remount-ro", "/", "--chdir", "/tmp", "--", *command]
    return subprocess.Popen([str(x) for x in args], stdin=subprocess.DEVNULL, pass_fds=fds, **kw)


ETC = ("ld.so.cache", "passwd", "group")
CONNECT = ("import socket, sys; s = socket.socket(socket.AF_UNIX); s.settimeout(5); "
           "s.connect(sys.argv[1]); print(s.recv(5).decode())")


def prove_isolation(a):
    """A service outside must be out of reach, and reachable when shown on purpose."""
    folder = tempfile.mkdtemp(prefix="aida-loopback-", dir="/var/tmp")
    path = os.path.join(folder, "service")
    with socket.socket(socket.AF_UNIX) as service:
        try:
            service.bind(path)
            service.listen()
            service.settimeout(10)

            def reach(*extra):
                p = sandbox(a, ["/usr/bin/python3", "-I", "-c", CONNECT, path], extra=extra,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                if extra:
                    try:
                        with service.accept()[0] as peer:
                            peer.sendall(b"hello")
                    except TimeoutError:
                        pass
                return p.communicate(timeout=30)
            shown = reach("--ro-bind", folder, folder)
            if shown[0] != "hello\n":
                raise UnsafeLab(f"the isolation check does not work: {shown[1].strip()[-300:]}")
            # The search for sockets must find this one and stop a run by itself.
            p = sandbox(a, ["/usr/bin/python3", "-I", SCRIPT, "--aida", BINARY, "--inside", 1, 2],
                        extra=("--ro-bind", folder, "/tmp/shown"),
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            found = p.communicate(timeout=120)[1]
            if p.returncode != 2 or "can be reached: /tmp/shown/service" not in found:
                raise UnsafeLab(f"the search for sockets does not work: {found.strip()[-300:]}")
            hidden = reach()
            if hidden[0] or "FileNotFoundError" not in hidden[1]:
                raise UnsafeLab("the sandbox can see a service outside")
        finally:
            # Exactly the socket and the empty folder made above; nothing recursive.
            if os.path.lexists(path):
                os.unlink(path)
            os.rmdir(folder)


def refuse_services():
    """Stop at a socket or named pipe in a shown folder: a read-only mount does not block it."""
    folders = [f"/{n}" for n in sorted(os.listdir("/"), reverse=True)
               if n != "proc" and not os.path.islink(f"/{n}")]
    folders.sort(key=lambda f: f == "/tmp")
    while folders:
        folder = folders.pop()
        try:
            entries = list(os.scandir(folder))
        except PermissionError:
            if os.access(folder, os.X_OK):  # cannot be listed, but a known name in it opens
                raise UnsafeLab(f"cannot search {folder} for sockets") from None
            continue
        for e in entries:
            if e.is_dir(follow_symlinks=False):
                folders.append(e.path)
            elif not e.is_symlink() and not e.is_file(follow_symlinks=False):
                mode = e.stat(follow_symlinks=False).st_mode
                if stat.S_ISSOCK(mode) or stat.S_ISFIFO(mode):
                    raise UnsafeLab(f"a service outside can be reached: {e.path}")


def check_inside():
    """Refuse to build a lab, or to signal anything, outside the sandbox made above."""
    refuse_services()
    nets = [l.split(":")[0].strip() for l in Path("/proc/net/dev").read_text().splitlines()[2:]]
    mounts = [l.split() for l in Path("/proc/self/mountinfo").read_text().splitlines()]
    writable = {m[4] for m in mounts if "ro" not in m[5].split(",")}
    known = {"bin", "sbin", "lib", "lib64", "usr", "etc", "proc", "dev", "tmp"}
    problems = [what for what, bad in (
        ("not started by bwrap", Path("/proc/1/comm").read_text() != "bwrap\n" or os.getppid() != 1),
        ("a network is visible", nets != ["lo"]),
        ("other folders are visible", {p.name for p in Path("/").iterdir()} - known
         or {p.name for p in Path("/etc").iterdir()} - set(ETC)),
        ("the host is writable", {m for m in writable if m != "/tmp"
                                  and m.split("/")[1] not in ("proc", "dev")}),
        ("/tmp is not new", "/tmp" not in writable
         or {p.name for p in Path("/tmp").iterdir()} != {BINARY.name, SCRIPT.name}),
    ) if bad]
    if problems:
        raise UnsafeLab("not inside the sandbox this script creates: " + ", ".join(problems))


def outside(a):
    """Start this script in the sandbox and pass its exit status on."""
    try:
        prove_isolation(a)
    except (OSError, UnsafeLab, subprocess.TimeoutExpired) as e:
        print(f"refused: this test runs only in a working bubblewrap sandbox: {e}", file=sys.stderr)
        return 2
    try:
        record = (os.open(a.report, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644) if a.report
                  else os.dup(1))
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
