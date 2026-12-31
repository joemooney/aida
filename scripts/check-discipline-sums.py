"""Check or extend the installed discipline inventory. trace:BUG-3124 | ai:codex"""
import argparse
import hashlib
from pathlib import Path
import subprocess

templates = Path("aida-core/templates")
pack = templates / ".aida/discipline"
inventory = templates / "discipline-known-sums.txt"


def installed(data):
    # Rust str::trim_end uses Unicode White_Space, excluding Python's U+001C..U+001F.
    return (data.decode().rstrip(" \t\n\r\v\f\x85\xa0\u1680\u2000\u2001\u2002"
                                 "\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a"
                                 "\u2028\u2029\u202f\u205f\u3000") + "\n").encode()


def history():
    folders = [pack, templates / "docs/aida/discipline", Path("docs/aida/discipline")]

    def git(*args):
        return subprocess.check_output(["git", *args])

    if git("rev-parse", "--is-shallow-repository").strip() != b"false":
        raise SystemExit("--from-history requires a full clone")
    blobs = set()
    for commit in git("log", "--full-history", "--format=%H", "main", "--", *folders).split():
        for row in git("ls-tree", "-r", "-z", commit, "--", *folders).split(b"\0"):
            if row:
                info, path = row.split(b"\t", 1)
                blobs.add((info.split()[2], path.decode().split("/discipline/", 1)[1]))
    for blob, name in blobs:
        yield git("cat-file", "blob", blob), name


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--add", action="store_true")
parser.add_argument("--from-history", action="store_true")
args = parser.parse_args()
known = set(inventory.read_text().splitlines()) if inventory.exists() and not args.from_history else set()
masters = [(p.read_bytes(), p.relative_to(pack)) for p in pack.rglob("*") if p.is_file()]
if args.from_history:
    masters.extend(history())
current = {f"{hashlib.sha256(installed(data)).hexdigest()} {name}" for data, name in masters}
if args.add or args.from_history:
    inventory.write_text("".join(line + "\n" for line in sorted(known | current)))
elif current - known:
    print(*sorted(current - known), sep="\n")
    raise SystemExit("Run python3 scripts/check-discipline-sums.py --add")
