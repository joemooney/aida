"""Exercise the private-detail gate in disposable Git repositories."""
# trace:BUG-3127 | ai:codex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/check-private-details.py"
TEMPLATE = "aida-core/templates/guide.md"
# Build rejected addresses at runtime so the gate can scan its own tests.
ADDRESS = b"fixture+only" + b"@" + b"outlook.com"


class PrivateDetails(unittest.TestCase):
    def setUp(self):
        repo = tempfile.TemporaryDirectory()
        self.addCleanup(repo.cleanup)
        self.root = Path(repo.name)
        self.git("init", "-q")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def write(self, path, content, tracked=True):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(content)
        if tracked:
            self.git("add", "--", path)

    def check(self, expected):
        result = subprocess.run(
            [sys.executable, SCRIPT], cwd=self.root, capture_output=True, text=True
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, expected, output)
        return output

    def test_mail_in_every_format(self):
        for path in ("guide.md", "src/lib.rs", "data.json"):
            self.write(path, b"first\n" + ADDRESS)
        output = self.check(1)
        self.assertNotIn(ADDRESS.decode(), output)
        for path in ("guide.md", "src/lib.rs", "data.json"):
            self.assertIn(f"{path}:2: mail domain outlook.com; use", output)

    def test_reserved_and_listed(self):
        self.write(TEMPLATE, b"""
            a@example.com b@sub.example.org c@example.net d@work.example
            e@host.test f@sub.invalid g@dev.localhost t@t.t a@x.org
            noreply@anthropic.com git@github.com git@ssh.github.com
            git@gitlab.com git@altssh.gitlab.com /home/u/work
        """)
        self.check(0)

    def test_exact_service_and_domain_boundaries(self):
        self.write("values", b" ".join(b"other@" + d for d in (
            b"github.com", b"anthropic.com", b"badexample.com"
        )))
        output = self.check(1)
        self.assertEqual(output.count("mail domain"), 3)
        self.assertNotIn("other@", output)

    def test_lookalikes(self):
        self.write("commands", b"user@1000.service package@1.2.3 x@admin.sh")
        self.check(0)
        # The same endings and short domains in an address of a person.
        for domain in ("team.sh", "admin.sh", "1000.service", "x.com", "x.org", "t.t"):
            for path in (TEMPLATE, "notes/guide.md"):
                self.write(path, b"first\n[Contact](mailto:reader@" + domain.encode() + b")")
            output = self.check(1)
            for path in (TEMPLATE, "notes/guide.md"):
                self.assertIn(f"{path}:2: mail domain {domain};", output)

    def test_listed_address_must_be_whole(self):
        listed = "a" + "@" + "x.org"
        lines = [f"reader{c}{listed}" for c in "!#$&*?^~{|"]
        lines += [f"reader\u00e9{listed}", f"reader\u0301{listed}", f"reader\u0661{listed}"]
        lines += [f"{listed}.team.sh", f"{listed}-team.sh", f"{listed}\u00e9", f"reader!{'user'}@1000.service"]
        for path in (TEMPLATE, "notes/guide.md"):
            self.write(path, "\n".join(["first"] + lines).encode())
        output = self.check(1)
        for path in (TEMPLATE, "notes/guide.md"):
            for number in range(2, len(lines) + 2):
                self.assertIn(f"{path}:{number}: mail domain ", output)

    def test_delimiters_before_a_listed_address(self):
        self.write("values", "\n".join(f"{c}a@x.org" for c in " <\"'`:=/}(\u201c").encode())
        self.check(0)

    def test_remote_userinfo_and_queue_filename(self):
        self.write("remotes", b"https://user:token@gitlab.com/group/project.git")
        self.check(0)
        self.write("queues", b"registry/queues/" + ADDRESS + b".yaml")
        self.assertIn("queues:1: mail domain outlook.com;", self.check(1))

    def test_untracked_and_binary(self):
        self.write("ignored.md", ADDRESS, tracked=False)
        self.write("binary", b"\0" + ADDRESS)
        self.check(0)

    def test_non_utf8(self):
        self.write("notes", b"\xff\n" + ADDRESS.upper())
        self.assertIn("notes:2: mail domain outlook.com", self.check(1))

    def test_home_paths_only_in_templates(self):
        paths = b"/home/reader/project\n/Users/reader"
        self.write("notes/guide.md", paths)
        self.check(0)
        self.write(TEMPLATE, paths)
        output = self.check(1)
        self.assertNotIn("reader", output)
        for number in (1, 2):
            self.assertIn(f"{TEMPLATE}:{number}: named home path; use", output)

    def test_empty_checkout(self):
        self.assertIn("No tracked files", self.check(2))
