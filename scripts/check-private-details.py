#!/usr/bin/env python3
"""Check tracked text for mail addresses and templates for named home paths.

People must review templates for personal names and quotations.
"""
# trace:BUG-3127 | ai:codex
import os
import re
import subprocess
import sys
import unicodedata
from pathlib import Path


RESERVED = ("example.com", "example.org", "example.net", "example", "test", "invalid", "localhost")
SERVICES = {
    "noreply@anthropic.com",
    "git@github.com", "git@ssh.github.com",
    "git@gitlab.com", "git@altssh.gitlab.com",
    "git@gitlab.joemooney.com",
}
EXAMPLES = {
    "git@corp.github.com", "git@gitlab.corp",
    "test@aida.dev", "test@test.com", "smoke@test.local", "bench@aida.local",
    "alice@corp.io", "anyone@anywhere.com",
    "a@b.com", "a@e.com", "b@e.com", "t@e.com", "a@x.org", "b@x.org", "c@x.org", "d@x.org", "ok@x.org",
    "solo@x.org", "b@y.org", "s@x.com", "b@t.l", "t@e.st", "t@t.t", "trailing.dot@x.y",
    # A shell variable or name before a script's file name.
    "_@admin.sh", "extra_0_@admin.sh", "x@admin.sh",
}
MAIL = re.compile(r"[a-z0-9._%+-]+@([a-z0-9-]+(?:\.[a-z0-9-]+)+)", re.I | re.ASCII)
UNIT = re.compile(r"user@(?:\d+|UID)\.service")
HOME = re.compile(r"/(?:home|Users)/([\w.-]+)")
# Further characters of a local part. Before a listed address they mean that
# only its end is listed. The rest also stand in local parts, but they delimit
# listed addresses in the tree today: "=" and "'" in Git arguments, "`" in
# prose, "}" in Rust escapes and "/" in unit paths. A quoted, encoded or split
# address is not found: the check stops mistakes, not somebody who hides one.
PART = frozenset("!#$&*?^~{|")
REMOTE = re.compile(r"(?:https?|ssh)://[^/\s@]*@(?=[\w.-]+(?::\d+)?/)", re.I)


def foreign_letter(char):
    return not char.isascii() and unicodedata.category(char)[0] in "LMN"


def whole(match):
    """Whether the match is the complete address, so that an exception holds."""
    before = match.string[match.start() - 1:match.start()]
    after = match.string[match.end():match.end() + 1]
    return not (before in PART or foreign_letter(before) or foreign_letter(after))


def findings(path, line):
    if path.startswith("aida-core/templates/"):
        for match in HOME.finditer(line):
            if match[1] != "u":
                yield "named home path; use a placeholder or the user's home variable"

    if "@" not in line:
        return
    # URL userinfo, including passwords in remote fixtures, is distinct from mail.
    for match in MAIL.finditer(REMOTE.sub("", line)):
        domain = match[1].lower()
        if domain.endswith(".yaml"):
            domain = domain.removesuffix(".yaml")
        # A package version, not an address.
        if domain.rsplit(".", 1)[-1].isdigit():
            continue
        if any(domain == d or domain.endswith("." + d) for d in RESERVED):
            continue
        listed = match[0].lower() in SERVICES | EXAMPLES or UNIT.fullmatch(match[0])
        if listed and whole(match):
            continue
        yield f"mail domain {domain}; use an example address or check the service allowlist"


def main():
    entries = subprocess.check_output(["git", "ls-files", "--stage", "-z"]).split(b"\0")[:-1]
    if not entries:
        print("No tracked files; check the Git checkout", file=sys.stderr)
        return 2
    failed = False
    for entry in entries:
        metadata, name = entry.split(b"\t", 1)
        if not metadata.startswith(b"100"):
            continue  # Git links and symlinks have no tracked file contents.
        path = os.fsdecode(name)
        data = Path(path).read_bytes()
        if b"\0" in data:
            continue
        for number, line in enumerate(data.decode("utf-8", "replace").splitlines(), 1):
            for finding in findings(path, line):
                print(f"{path}:{number}: {finding}", file=sys.stderr)
                failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
