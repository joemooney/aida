"""Both Docker builds copy every workspace crate, so that cargo can start in the image."""
# trace:BUG-2928 | ai:claude
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DOCKERFILES = ("Dockerfile", "docker/Dockerfile.server")


def builder_copies(text):
    """source -> destination of each COPY from the build context in the Rust stage."""
    copies, in_rust = {}, False
    for line in text.splitlines():
        words = line.split()
        if words[:1] == ["FROM"]:
            in_rust = "/rust:" in "/" + words[1]
        elif in_rust and words[:1] == ["COPY"] and not words[1].startswith("--"):
            *sources, dest = (word.removeprefix("./").rstrip("/") for word in words[1:])
            copies.update(dict.fromkeys(sources, dest))
    return copies


class DockerWorkspaceTest(unittest.TestCase):
    def setUp(self):
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.members = sorted(manifest["workspace"]["members"])

    def test_every_workspace_member_and_proto_is_copied(self):
        for name in DOCKERFILES:
            with self.subTest(dockerfile=name):
                copies = builder_copies((ROOT / name).read_text(encoding="utf-8"))
                crates = [source for source in copies if (ROOT / source / "Cargo.toml").is_file()]
                self.assertEqual(sorted(crates), self.members)
                for directory in [*crates, "proto"]:
                    self.assertEqual(copies.get(directory), directory)


if __name__ == "__main__":
    unittest.main()
