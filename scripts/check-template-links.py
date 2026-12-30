"""Check delivered Markdown links and count local machine details."""
import re
from hashlib import sha256
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1] / "aida-core/templates"
HOSTS = {
    "a87b769cb74b422d040f515ac7fc8e6692d1f6669814414d733c5df41a470168",
}
COUNTS = {
    ".aida/discipline/workflow-patterns.md": 9,
    ".aida/discipline/implementer-discipline.md": 2,
    "docs/agents/antigravity-mcp-setup.md": 6,
}
LINKS = {
    (".aida/discipline/product-glossary.md", "../../../../docs/cli/04-git-lifecycle.md"): "Git lifecycle references",
    (".aida/discipline/product-glossary.md", "../../../../docs/cli/06-roles-sessions.md"): "Role and session references",
    (".aida/discipline/product-glossary.md", "../../../../docs/advanced/air-gapped-development.md"): "Offline workflow references",
    (".aida/discipline/product-glossary.md", "../../../../docs/internal/testing/ci-test-shards.md"): "Repository CI tiers",
    (".aida/discipline/product-glossary.md", "../../../../docs/advanced/landing.md"): "Landing policy",
    (".aida/discipline/product-glossary.md", "../../../../docs/commit-trailer-convention.md"): "Commit convention",
    (".aida/discipline/product-glossary.md", "../../../../docs/advanced/deputies.md"): "Deputy policy",
    (".aida/discipline/product-glossary.md", "../../../../docs/advanced/mailbox.md"): "Mailbox guide",
    (".aida/discipline/product-glossary.md", "../../../../docs/what-is-aida.md"): "Product overview",
    (".aida/discipline/product-glossary.md", "../../../../docs/review-process.md"): "Review policy",
}
PATHS = re.compile(r"/home/(?!u/|user/|you/|me/)[^/\s]+/|/Users/[^/\s]+/|/mnt/")
DESTINATION = re.compile(
    r"(?:\]\(\s*|^ {0,3}\[[^]]+\]:\s*)(?:<([^>]+)>|((?:\\.|[^\s()\\]|\([^()]*\))+))"
)


def links(lines):
    fence = ""
    for number, line in enumerate(lines, 1):
        marker = re.match(r" {0,3}(`{3,}|~{3,})", line)
        if fence:
            if marker and marker[1].startswith(fence) and not line[marker.end():].strip():
                fence = ""
            continue
        if marker:
            fence = marker[1]
            continue
        if line.startswith(("    ", "\t")):
            continue
        line = re.sub(r"(`+).*?\1", "", line)
        for match in DESTINATION.finditer(line):
            target = (match[1] or match[2]).split("#")[0].split("?")[0]
            if target and not re.match(r"(?i)^(?:[a-z][a-z0-9+.-]*:|/)", target):
                yield number, target


def check(root, counts=COUNTS, hosts=HOSTS):
    root = root.resolve()
    errors = []
    pending = set(counts)
    for path in sorted(root.rglob("*.md")):
        name = path.relative_to(root).as_posix()
        content = path.read_text(encoding="utf-8")
        for number, target in links(content.splitlines()):
            dest = (path.parent / unquote(re.sub(r"\\(.)", r"\1", target))).resolve()
            if (name, target) not in LINKS and (not dest.is_relative_to(root) or not dest.is_file()):
                errors.append(f"{name}:{number}: undelivered link {target}")
        places = len(PATHS.findall(content))
        for word in re.findall(r"[\w-]+", content):
            places += sha256(word.lower().encode()).hexdigest() in hosts
        pending.discard(name)
        if places != counts.get(name, 0):
            errors.append(f"{name}: machine details {places}, expected {counts.get(name, 0)}")
    errors.extend(f"{name}: missing exception file" for name in sorted(pending))
    return errors


if __name__ == "__main__":
    failures = check(ROOT)
    print("\n".join(failures) if failures else "Template links and machine details OK")
    raise SystemExit(bool(failures))
