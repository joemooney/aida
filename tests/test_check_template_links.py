import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from hashlib import sha256
from pathlib import Path
from runpy import run_path

REPO = Path(__file__).resolve().parents[1]
SCRIPT = REPO / "scripts/check-template-links.py"
checker = run_path(str(SCRIPT))
check = checker["check"]
GUIDE = Path(".aida/discipline/git-sync-and-review.md")


class TemplateLinks(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name) / "templates"
        self.page = self.root / ".hidden" / "notes.md"
        self.page.parent.mkdir(parents=True)
        (self.root / "good.md").touch()
        (self.root.parent / "outside.md").touch()

    # trace:TASK-4433.ac4e9168 | ai:codex
    def test_relative_links(self):
        self.page.write_text(
            "[good](../good.md#section) [local](#here) [web](https://example.org)\n"
            "[dead](missing.md) [outside](../../outside.md)\n"
            "```md\n[example](absent.md)\n```\n"
            "~~~\n[example](absent.md)\n~~~\n"
            "\n    [example](absent.md)\n\n"
            "[reference]: ../good.md\n"
        )
        self.assertEqual(check(self.root), [
            ".hidden/notes.md:2: undelivered link missing.md",
            ".hidden/notes.md:2: undelivered link ../../outside.md",
        ])

    def test_rendered_links(self):
        self.page.write_text(
            "[note](\nfeedback_missing.md)\n\n"
            "- parent\n  - item\n    [nested](reference_missing.md)\n\n"
            "- parent\n  - item\n    ```md\n    [code](ignored.md)\n    ```\n"
            "Inline `[code](ignored.md)` and [good](../good.md).\n"
            "\n[ref]: project_missing.md\n"
        )
        self.assertEqual(check(self.root), [
            ".hidden/notes.md:1: undelivered link feedback_missing.md",
            ".hidden/notes.md:6: undelivered link reference_missing.md",
            ".hidden/notes.md:15: undelivered link project_missing.md",
        ])

    def test_link_texts(self):
        for text, expected in (
            ("[read the\nnote](missing.md)", ["2: undelivered link missing.md"]),
            ("[see [note]](missing.md)", ["1: undelivered link missing.md"]),
            ("[![a](none.png)](missing.md)", ["1: undelivered link none.png", "1: undelivered link missing.md"]),
            ("[a [b [c]]](missing.md)", ["1: undelivered link missing.md"]),
            ("`[see\nnote](missing.md)`", []),
            ("\\[see\nnote](missing.md)", []),
            ("[see [the\nnote]](../good.md)", []),
        ):
            with self.subTest(text=text):
                self.page.write_text(text)
                self.assertEqual(check(self.root), [f".hidden/notes.md:{line}" for line in expected])

    def test_indented_code_outside_list(self):
        self.page.write_text("Example\n\n    [code](ignored.md)\n")
        self.assertEqual(check(self.root), [])

    def test_markdown_literals(self):
        self.page.write_text(
            "\\[literal](ignored.md) and ``[code](ignored.md)``\n"
            "    [continuation](missing.md)\n"
        )
        self.assertEqual(check(self.root), [".hidden/notes.md:2: undelivered link missing.md"])

    def test_outside_targets(self):
        (self.root / "alias.md").symlink_to(self.root.parent / "outside.md")
        self.page.write_text("[alias](../alias.md) [escape](..%2F..%2Foutside.md)")
        self.assertEqual(check(self.root), [
            ".hidden/notes.md:1: undelivered link ../alias.md",
            ".hidden/notes.md:1: undelivered link ..%2F..%2Foutside.md",
        ])

    # trace:TASK-4433.ac3f62f0 | ai:codex
    def test_machine_details(self):
        hosts = {sha256(b"test-machine").hexdigest(), sha256(b"example").hexdigest()}
        home = "/" + "home" + "/"
        mount = "/" + "mnt"
        for neutral in ("u", "user", "you", "me"):
            self.page.write_text(f"{home}{neutral} {home}{neutral}/a {home}{neutral}.")
            self.assertEqual(check(self.root, hosts), [])
        for detail in (home + "sample/x", "/" + "Users/example/x", mount + "/share",
                       "Test-Machine", "Example-2", "prefix-example"):
            with self.subTest(detail=detail):
                self.page.write_text(f"```\n{detail}\n```")
                self.assertEqual(check(self.root, hosts), [".hidden/notes.md: machine detail"])

    def test_machine_details_in_every_text_file(self):
        detail = "/" + "home" + "/sample/x"
        for name in ("agents.toml", "hooks/check.sh", "hooks/aida-commit-msg"):
            with self.subTest(name=name):
                page = self.root / name
                page.parent.mkdir(exist_ok=True)
                page.write_text(f"# {detail}\n[code](missing.md)\n")
                self.assertEqual(check(self.root), [f"{name}: machine detail"])
                page.write_text("/" + "home" + "/user/x")
                self.assertEqual(check(self.root), [])
                page.unlink()
        (self.root / "picture.png").write_bytes(b"\xff\xfe\x00")
        (self.root / "__pycache__").mkdir()
        (self.root / "__pycache__" / "x.pyc").write_bytes(b"\xff")
        unread = []
        self.assertEqual(check(self.root, unread=unread), [])
        self.assertEqual(unread, ["picture.png"])

    def test_bare_paths(self):
        for path in ("/" + "home" + "/sample", "/" + "mnt"):
            for suffix in ("", "\n", "`", "'", '"', "]", ")", "."):
                with self.subTest(path=path, suffix=suffix):
                    self.page.write_text(path + suffix)
                    self.assertEqual(check(self.root), [".hidden/notes.md: machine detail"])

    def test_replacement_and_removal(self):
        for detail in ("/" + "mnt" + "/share", "/" + "home" + "/sample/file", ""):
            self.page.write_text(detail)
            self.assertEqual(bool(check(self.root)), bool(detail))

    def test_script_on_delivered_tree(self):
        with tempfile.NamedTemporaryFile(dir=checker["ROOT"], suffix=".md") as page:
            page.write(("/" + "mnt" + "/sample").encode())
            page.flush()
            result = subprocess.run([sys.executable, str(SCRIPT)], cwd=REPO,
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout.strip(), f"{Path(page.name).name}: machine detail")

    # trace:TASK-4433.acba8c6b | ai:codex
    def test_delivered_guide(self):
        guide = checker["ROOT"] / GUIDE
        self.assertLess(guide.stat().st_size, 20_000)
        self.assertNotIn("Migrated Lessons", guide.read_text())

    def test_oversized_guide(self):
        guide = self.root / GUIDE
        guide.parent.mkdir(parents=True, exist_ok=True)
        guide.write_text("é" * 10_001)
        self.assertEqual(check(self.root), [f"{GUIDE}: guide must be below 20 KB"])

    # trace:TASK-4433.acc65a2e | ai:codex
    def test_sync_then_parity(self):
        start = time.monotonic()
        root = self.root.parent / "checkout"
        for name in ("aida-core/templates", ".claude/hooks"):
            shutil.copytree(REPO / name, root / name, symlinks=True)
        for name in ("Makefile", "scripts/check-template-hooks.py", "docs/plans/_TEMPLATE.md"):
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(REPO / name, root / name, follow_symlinks=False)

        def run(*args):
            result = subprocess.run(args, cwd=root, capture_output=True, text=True,
                                    timeout=20 - (time.monotonic() - start))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        run("git", "init", "-q")
        run("git", "add", "-f", ".claude/hooks")
        # The portable pack has its own Rust sync_then_check_is_clean test.
        # Exercise the build-free Make recipes and compare every discipline copy.
        run("make", "sync-templates", "MAKE=make -o sync-agent-skills")
        run("make", "check-templates", "MAKE=make -o check-agent-skills")
        masters = root / "aida-core/templates"
        for master in (masters / ".aida/discipline").rglob("*.md"):
            self.assertEqual((root / master.relative_to(masters)).read_bytes(), master.read_bytes())
        self.assertLess(time.monotonic() - start, 20)


if __name__ == "__main__":
    unittest.main()
