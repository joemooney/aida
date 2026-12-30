import tempfile
import unittest
from hashlib import sha256
from pathlib import Path
from runpy import run_path

checker = run_path(str(Path(__file__).resolve().parents[1] / "scripts/check-template-links.py"))
check = checker["check"]


class TemplateLinks(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name) / "templates"
        self.page = self.root / ".hidden" / "notes.md"
        self.page.parent.mkdir(parents=True)
        (self.root / "good.md").touch()
        (self.root.parent / "outside.md").touch()

    def test_relative_links(self):
        self.page.write_text(
            "[good](../good.md#section) [local](#here) [web](https://example.org)\n"
            "[dead](missing.md) [outside](../../outside.md)\n"
            "```md\n[example](absent.md)\n```\n"
            "~~~\n[example](absent.md)\n~~~\n"
            "    [example](absent.md)\n"
            "[reference]: ../good.md\n"
        )
        self.assertEqual(check(self.root, {}), [
            ".hidden/notes.md:2: undelivered link missing.md",
            ".hidden/notes.md:2: undelivered link ../../outside.md",
        ])

    def test_machine_details(self):
        hosts = {sha256(b"test-machine").hexdigest()}
        self.page.write_text("/home/u/a /home/user/b /home/you/c /home/me/d")
        self.assertEqual(check(self.root, {}, hosts), [])
        for detail in ("/home/sample/x", "/Users/example/x", "/mnt/share", "Test-Machine"):
            with self.subTest(detail=detail):
                self.page.write_text(f"```\n{detail}\n```")
                self.assertEqual(check(self.root, {}, hosts), [
                    ".hidden/notes.md: machine details 1, expected 0",
                ])

    def test_exact_exception(self):
        self.page.write_text("/mnt/a /mnt/b")
        for count in (1, 2, 3):
            with self.subTest(count=count):
                errors = check(self.root, {".hidden/notes.md": count})
                self.assertEqual(bool(errors), count != 2)


if __name__ == "__main__":
    unittest.main()
