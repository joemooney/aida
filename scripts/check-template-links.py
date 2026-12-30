"""Check delivered Markdown links and reject local machine details.

Links are looked for in .md files, machine details in every delivered text
file. This reads the usual inline and reference links and is no full Markdown
reader: an inline link counts from its "](" on, whatever its text looks like.
NOT seen: HTML links, a destination made by a template variable, a heading
that is not there, a host name that is not among the hashes.
"""
import re
from hashlib import sha256
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1] / "aida-core/templates"
GUIDE = Path(".aida/discipline/git-sync-and-review.md")
HOSTS = {
    "a87b769cb74b422d040f515ac7fc8e6692d1f6669814414d733c5df41a470168",
}
PATHS = re.compile(r"/home/(?!(?:u|user|you|me)(?![\w-]|\.\w))[\w.-]+|/Users/[\w.-]+|/mnt(?![\w-])")
ITEM = re.compile(r"^( *)(?:[-+*]|\d{1,9}[.)]) +")
FENCE = re.compile(r" {0,3}(`{3,}|~{3,})")
LITERAL = re.compile(r"\\\[[^\[\]]*\](?=\()")
DESTINATION = re.compile(
    r"(?:(?<!\\)\]\(|^ {0,3}\[[^\]\n]+\]:)[ \t]*(?:\n[ \t]*)?"
    r"(?:<([^>\n]+)>|((?:\\.|[^\s()\\]|\([^()]*\))+))",
    re.MULTILINE,
)


def prose(lines):
    """Keep line numbers and list-relative indentation when excluding code."""
    fence = ""
    indents = [0]
    paragraph = False
    for line in lines:
        line = line.expandtabs(4)
        if fence:
            marker = FENCE.fullmatch(line[indents[-1]:].rstrip())
            if marker and marker[1].startswith(fence):
                fence = ""
            yield ""
            continue
        if not line.strip():
            paragraph = False
            yield ""
            continue
        width = len(line) - len(line.lstrip())
        while width < indents[-1]:
            indents.pop()
        line = line[indents[-1]:]
        item = ITEM.match(line)
        if item and len(item[1]) < 4:
            indents.append(indents[-1] + item.end())
            line = line[item.end():]
            paragraph = False
        marker = FENCE.match(line)
        if marker:
            fence = marker[1]
            paragraph = False
            yield ""
        elif not paragraph and line.startswith("    "):
            yield ""
        else:
            paragraph = not re.match(r" {0,3}#{1,6}(?:\s|$)", line)
            yield line


def links(lines):
    text = "\n".join(prose(lines))
    text = re.sub(r"(?<!`)(`+)(?!`)(?:(?!\n\n).)+?(?<!`)\1(?!`)",
                  lambda m: re.sub(r"[^\n]", " ", m[0]), text, flags=re.DOTALL)
    text = LITERAL.sub(lambda m: re.sub(r"[^\n]", " ", m[0]), text)
    for match in DESTINATION.finditer(text):
        target = (match[1] or match[2]).split("#")[0].split("?")[0]
        if target and not re.match(r"(?i)^(?:[a-z][a-z0-9+.-]*:|/)", target):
            yield text.count("\n", 0, match.start()) + 1, target


def machine_detail(content, hosts):
    if PATHS.search(content):
        return True
    for word in re.findall(r"[\w-]+", content.lower()):
        for part in {word, *word.split("-")}:
            if sha256(part.encode()).hexdigest() in hosts:
                return True
    return False


def check(root, hosts=HOSTS, unread=None):
    root = root.resolve()
    errors = []
    files = (p for p in root.rglob("*") if p.is_file() and "__pycache__" not in p.parts)
    for path in sorted(files):
        name = path.relative_to(root).as_posix()
        try:
            content = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            if unread is not None:
                unread.append(name)
            continue
        if path == root / GUIDE and path.stat().st_size >= 20_000:
            errors.append(f"{name}: guide must be below 20 KB")
        if machine_detail(content, hosts):
            errors.append(f"{name}: machine detail")
        if path.suffix != ".md":
            continue
        for number, target in links(content.splitlines()):
            dest = (path.parent / unquote(re.sub(r"\\(.)", r"\1", target))).resolve()
            if not dest.is_relative_to(root) or not dest.is_file():
                errors.append(f"{name}:{number}: undelivered link {target}")
    return errors


if __name__ == "__main__":
    skipped = []
    failures = check(ROOT, unread=skipped)
    print("\n".join(failures) if failures else "Template links and machine details OK")
    if skipped:
        print(f"{len(skipped)} files are not text and were not read: {', '.join(skipped)}")
    raise SystemExit(bool(failures))
