#!/usr/bin/env python3
"""Check tracked text for mail addresses and templates for named home paths.

People must review templates for personal names and quotations.
"""
# trace:BUG-3127 | ai:codex
import os
import re
import subprocess
import sys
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
REMOTE = re.compile(r"(?:https?|ssh)://[^/\s@]*@(?=[\w.-]+(?::\d+)?/)", re.I)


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
        # A package version or a user's service unit, not an address.
        if domain.rsplit(".", 1)[-1].isdigit() or UNIT.fullmatch(match[0]):
            continue
        if any(domain == d or domain.endswith("." + d) for d in RESERVED):
            continue
        if match[0].lower() in SERVICES | EXAMPLES:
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
