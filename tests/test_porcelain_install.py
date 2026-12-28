#!/usr/bin/env python3
"""Release install and replacement fixtures. trace:STORY-2704 | ai:codex"""
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]

# `cargo install --path <pkg> --force --root <root>` copying the fixture bundle.
CARGO_STUB = ('#!/bin/sh\n[ "$1 $2" = "install --path" ] || exit 2\n'
              'case $3 in aida-cli) name=aida;; *) name=$3;; esac\n'
              'mkdir -p "$6/bin"\ninstall -m 755 "$FIXTURE_BUNDLE/$name" "$6/bin/$name"\n')


def snapshot(directory):
    return {str(p.relative_to(directory)):
            ('link', os.readlink(p)) if p.is_symlink() else
            ('dir',) if p.is_dir() else ('file', p.read_bytes(), p.stat().st_mode)
            for p in directory.rglob('*')}


class ReleaseInstall(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        # Explicit child inputs keep host configuration out of install fixtures.
        # trace:STORY-2704 | ai:codex
        self.env = {'HOME': str(self.root), 'PATH': '/usr/bin:/bin'}
        self.src = self.root / 'bundle'
        self.dest = self.root / 'installed'
        self.src.mkdir()
        self.dest.mkdir()
        for name in ('aida', 'aida-porcelain', 'aida-tui'):
            path = self.src / name
            path.write_text('#!/bin/sh\necho new-' + name + '\n')
            path.chmod(0o755)
        (self.src / 'aida-flow').symlink_to('aida-porcelain')

    def run_upgrade(self, env=None):
        return subprocess.run(['sh', str(ROOT / 'scripts/upgrade-release-bundle.sh'),
                               str(self.src), str(self.dest), 'linux-x86_64'],
                              env=self.env if env is None else env, capture_output=True)

    def assert_bundle(self):
        for name in ('aida', 'aida-porcelain', 'aida-flow'):
            want = 'aida-porcelain' if name == 'aida-flow' else name
            self.assertEqual(subprocess.check_output([str(self.dest / name)], env=self.env),
                             ('new-' + want + '\n').encode())
        self.assertEqual(os.readlink(self.dest / 'aida-flow'), 'aida-porcelain')

    def test_upgrade_replaces_running_cli_and_companion(self):
        for name in ('aida', 'aida-porcelain'):
            (self.dest / name).write_text('old-' + name)
        (self.dest / 'aida-flow').symlink_to('aida-porcelain')
        # An open executable handle must keep the old inode, never truncation.
        with (self.dest / 'aida').open() as old:
            result = self.run_upgrade()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(old.read(), 'old-aida')
        self.assert_bundle()

    def test_missing_member_refuses_before_replacement(self):
        (self.dest / 'aida').write_text('old-aida')
        (self.src / 'aida').unlink()
        self.assertNotEqual(self.run_upgrade().returncode, 0)
        self.assertEqual((self.dest / 'aida').read_text(), 'old-aida')

    def test_historical_cli_remains_installable(self):
        (self.src / 'aida-flow').unlink()
        (self.src / 'aida-porcelain').unlink()
        # A bundle of only `aida` leaves a foreign `aida-tui` alone.
        # trace:STORY-3962 | ai:claude
        (self.src / 'aida-tui').unlink()
        self.dest.mkdir(exist_ok=True)
        foreign = self.dest / 'aida-tui'
        foreign.write_bytes(b'#!/bin/sh\necho foreign\n')
        result = self.run_upgrade()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(subprocess.check_output([str(self.dest / 'aida')], env=self.env), b'new-aida\n')
        self.assertEqual(foreign.read_bytes(), b'#!/bin/sh\necho foreign\n')


    def test_replacement_failure_rolls_back(self):
        # Exercise every publication boundary, including the link replacement
        # after both binaries have moved. trace:STORY-2704 | ai:codex
        # trace:STORY-3962 | ai:claude
        old_tui = b'\x7fELF\x00old aida-tui\x00'
        for failed_member in ('aida', 'aida-porcelain', 'aida-flow', 'aida-tui'):
            with self.subTest(failed_member=failed_member):
                for name in ('aida', 'aida-porcelain'):
                    (self.dest / name).write_text('old-' + name)
                (self.dest / 'aida-tui').write_bytes(old_tui)
                link = self.dest / 'aida-flow'
                link.unlink(missing_ok=True)
                link.symlink_to('aida-porcelain')
                bin_dir = self.root / ('bin-' + failed_member)
                bin_dir.mkdir()
                # Fail only publication; rollback uses the old/ paths.
                stub = bin_dir / 'mv'
                stub.write_text('#!/bin/sh\ncase "$2" in */new/' + failed_member
                                + ') exit 1;; esac\nexec /usr/bin/mv "$@"\n')
                stub.chmod(0o755)
                env = dict(self.env, PATH=str(bin_dir) + ':' + self.env['PATH'])
                self.assertNotEqual(self.run_upgrade(env).returncode, 0)
                for name in ('aida', 'aida-porcelain'):
                    self.assertEqual((self.dest / name).read_text(), 'old-' + name)
                self.assertEqual(os.readlink(link), 'aida-porcelain')
                self.assertEqual((self.dest / 'aida-tui').read_bytes(), old_tui)
                self.assertEqual(list(self.dest.glob('.aida-upgrade-*')), [])

    def test_alias_ownership_preflights_every_install_path(self):
        # Every refusal preserves all old members, the alias and its target.
        # trace:STORY-2704 | ai:codex
        archive = self.root / 'release.tar.gz'
        with tarfile.open(archive, 'w:gz') as tar:
            for path in self.src.iterdir():
                tar.add(path, arcname=path.name)
        stubs = self.root / 'stubs'
        stubs.mkdir()
        (stubs / 'curl').write_text(
            '#!/bin/sh\n[ "$1 $2" = "-fSL -o" ] || exit 2\ncp "$FIXTURE_ARCHIVE" "$3"\n')
        (stubs / 'cargo').write_text(CARGO_STUB)
        for stub in stubs.iterdir():
            stub.chmod(0o755)

        for runner in ('upgrade', 'install.sh', 'install', 'install-cli'):
            for alias in ('absent', 'owned', 'owned-dangling', 'directory', 'file', 'foreign-link', 'dangling-link'):
                with self.subTest(runner=runner, alias=alias):
                    case = self.root / (runner + '-' + alias)
                    case.mkdir()
                    self.dest = case / 'bin'
                    self.dest.mkdir()
                    for name in ('aida', 'aida-porcelain'):
                        (self.dest / name).write_text('old-' + name)
                    foreign = case / 'foreign'
                    foreign.write_text('unrelated')
                    link = self.dest / 'aida-flow'
                    if alias in ('owned', 'owned-dangling'):
                        link.symlink_to('aida-porcelain')
                        if alias == 'owned-dangling':
                            (self.dest / 'aida-porcelain').unlink()
                    elif alias == 'directory':
                        link.mkdir()
                        (link / 'keep').write_text('keep')
                    elif alias == 'file':
                        link.write_text('foreign file')
                    elif alias == 'foreign-link':
                        link.symlink_to(foreign)
                    elif alias == 'dangling-link':
                        link.symlink_to('missing-foreign')
                    before = snapshot(case)
                    env = dict(self.env, PATH=str(stubs) + ':' + self.env['PATH'],
                               FIXTURE_ARCHIVE=str(archive), FIXTURE_BUNDLE=str(self.src),
                               CARGO_INSTALL_ROOT=str(case))
                    if runner == 'upgrade':
                        result = self.run_upgrade(env)
                    else:
                        argv = (['bash', str(ROOT / 'scripts/install.sh'), '--version', 'v1.0.0',
                                 '--prefix', str(self.dest)] if runner == 'install.sh' else
                                ['make', '-o', 'build-release', runner])
                        result = subprocess.run(argv, cwd=ROOT, env=env, capture_output=True)
                    if alias in ('absent', 'owned', 'owned-dangling'):
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(os.readlink(link), 'aida-porcelain')
                        self.assertEqual(subprocess.check_output([str(link)], env=self.env),
                                         b'new-aida-porcelain\n')
                    else:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn(b'refusing to replace unrelated', result.stderr)
                        self.assertEqual(snapshot(case), before)

    def build_release_archive(self):
        """The bundle as the real packaging step of release.yml builds it."""
        workflow = (ROOT / '.github/workflows/release.yml').read_text()
        step = workflow.split('- name: Package Unix release tarball', 1)[1]
        script = step.split('run: |\n', 1)[1].split('\n      - name:', 1)[0]
        script = '\n'.join(line[10:] for line in script.splitlines())
        script = script.replace('${{ matrix.name }}', 'fixture').replace(
            '${{ matrix.target }}', 'fixture-target')
        release = self.root / 'target/fixture-target/release'
        release.mkdir(parents=True)
        for name in ('aida', 'aida-porcelain', 'aida-tui'):
            (release / name).write_bytes((self.src / name).read_bytes())
        subprocess.run(['bash', '-eu', '-c', script], cwd=self.root, env=self.env, check=True)
        return self.root / 'fixture.tar.gz'

    def unpack_release(self, archive=None):
        unpacked = self.root / 'unpacked'
        with tarfile.open(archive or self.build_release_archive()) as tar:
            tar.extractall(unpacked, filter='tar')
        return unpacked

    # trace:BUG-3058 | ai:claude
    def test_published_017_upgrader_accepts_the_release_bundle(self):
        script = ROOT / 'tests/fixtures/upgrade-release-bundle-v0.17.0.sh'
        result = subprocess.run(['sh', str(script), str(self.unpack_release()), str(self.dest),
                                 'linux-x86_64'], env=self.env, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_bundle()

    def test_current_installers_leave_the_server_placeholder_out(self):
        archive = self.build_release_archive()
        self.src = self.unpack_release(archive)
        for runner in ('upgrade', 'install.sh'):
            for old_server in (False, True):
                with self.subTest(runner=runner, old_server=old_server):
                    self.dest = self.root / f'{runner}-{old_server}'
                    self.dest.mkdir()
                    if old_server:
                        (self.dest / 'aida-server').write_bytes(b'old server\n')
                    if runner == 'upgrade':
                        result = self.run_upgrade()
                    else:
                        result = subprocess.run(
                            ['bash', str(ROOT / 'scripts/install.sh'), '--archive', str(archive),
                             '--prefix', str(self.dest)], env=self.env, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assert_bundle()
                    self.assertTrue((self.dest / 'aida-tui').is_file())
                    server = self.dest / 'aida-server'
                    if old_server:
                        self.assertEqual(server.read_bytes(), b'old server\n')
                    else:
                        self.assertFalse(server.exists() or server.is_symlink())

    def test_story_3962_tui_ownership_before_replacement(self):
        archive = self.build_release_archive()
        self.src = self.unpack_release(archive)
        stubs = self.root / 'stubs'
        stubs.mkdir()
        (stubs / 'cargo').write_text(CARGO_STUB)
        (stubs / 'cargo').chmod(0o755)
        # trace:STORY-3962 | ai:claude
        for runner in ('upgrade', 'install.sh', 'install', 'install-cli'):
            for existing in ('script', 'dangling', 'foreign-elf', 'owned', 'owned-link'):
                with self.subTest(runner=runner, existing=existing):
                    case = self.root / f'{runner}-{existing}'
                    self.dest = case / 'bin' if runner in ('install', 'install-cli') else case
                    self.dest.mkdir(parents=True)
                    for name in ('aida', 'aida-porcelain'):
                        (self.dest / name).write_bytes(b'old-' + name.encode())
                    (self.dest / 'aida-flow').symlink_to('aida-porcelain')
                    tui = self.dest / 'aida-tui'
                    if existing == 'dangling':
                        tui.symlink_to('missing')
                    elif existing == 'script':
                        tui.write_bytes(b'#!/bin/sh\ntouch "$HOME/ran-aida-tui"\n')
                        tui.chmod(0o755)
                    elif existing == 'foreign-elf':
                        tui.write_bytes(b'\x7fELF\x00unrelated')
                    else:
                        if existing == 'owned-link':
                            tui.symlink_to('previous')
                        tui.write_bytes(b'\x7fELF\x00old aida-tui\x00')
                    before = snapshot(self.dest)
                    if runner == 'upgrade':
                        result = self.run_upgrade()
                    elif runner == 'install.sh':
                        result = subprocess.run(
                            ['bash', str(ROOT / 'scripts/install.sh'), '--archive', str(archive),
                             '--prefix', str(self.dest)], env=self.env, capture_output=True)
                    else:
                        env = dict(self.env, PATH=str(stubs) + ':' + self.env['PATH'],
                                   FIXTURE_BUNDLE=str(self.src), CARGO_INSTALL_ROOT=str(case))
                        result = subprocess.run(['make', '-o', 'build-release', runner],
                                                cwd=ROOT, env=env, capture_output=True)
                    self.assertFalse((self.root / 'ran-aida-tui').exists())
                    if existing in ('owned', 'owned-link'):
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assert_bundle()
                        self.assertEqual(tui.read_bytes(), (self.src / 'aida-tui').read_bytes())
                    else:
                        # make reports a failed recipe with exit status 2.
                        self.assertEqual(result.returncode, 1 if runner in ('upgrade', 'install.sh') else 2,
                                         result.stderr)
                        self.assertIn(f'refusing to replace unrelated {tui}'.encode(), result.stderr)
                        self.assertEqual(snapshot(self.dest), before)

    def test_release_members_match_the_gitlab_mirror(self):
        ci = (ROOT / '.gitlab-ci.yml').read_text()
        line = next(l for l in ci.splitlines() if l.strip().endswith('> expected-members'))
        expected = line.split("printf '%s\\n'", 1)[1].split('>', 1)[0].split()
        self.assertEqual(expected, sorted(expected))
        with tarfile.open(self.build_release_archive()) as tar:
            self.assertEqual(sorted(tar.getnames()), expected)

    def test_release_archive_contains_multicall_link(self):
        with tarfile.open(self.build_release_archive()) as tar:
            self.assertEqual(set(tar.getnames()),
                             {'aida', 'aida-porcelain', 'aida-flow', 'aida-server', 'aida-tui'})
            self.assertTrue(tar.getmember('aida-flow').issym())
            self.assertEqual(tar.getmember('aida-flow').linkname, 'aida-porcelain')

    def test_make_install_roots(self):
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        cargo = bin_dir / 'cargo'
        cargo.write_text('#!/bin/sh\n[ "$1 $2" = "install --path" ] || exit 2\n'
                         '[ "$4 $5" = "--force --root" ] || exit 3\n'
                         'case $3 in aida-cli) name=aida;; *) name=$3;; esac\n'
                         'mkdir -p "$6/bin"\n'
                         'install -m 755 "$FIXTURE_BUNDLE/$name" "$6/bin/$name"\n')
        cargo.chmod(0o755)
        for target in ('install', 'install-cli'):
            for custom_root in (False, True):
                with self.subTest(target=target, custom_root=custom_root):
                    home = self.root / (target + str(custom_root)) / 'cargo home'
                    root = home.parent / 'custom root' if custom_root else home
                    env = dict(self.env, PATH=str(bin_dir) + ':' + self.env['PATH'],
                               CARGO_HOME=str(home), FIXTURE_BUNDLE=str(self.src))
                    if custom_root:
                        env['CARGO_INSTALL_ROOT'] = str(root)
                    result = subprocess.run(['make', '-o', 'build-release', target],
                                            cwd=ROOT, env=env, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.dest = root / 'bin'
                    self.assertEqual(os.readlink(self.dest / 'aida-flow'), 'aida-porcelain')
                    for name in ('aida', 'aida-porcelain', 'aida-flow', 'aida-tui'):
                        self.assertTrue((self.dest / name).is_file())
                    if target == 'install':
                        self.assert_bundle()
                    if custom_root:
                        self.assertFalse(home.exists())

    def test_install_script_temp_prefix(self):
        (self.src / 'aida-tui').unlink()
        (self.src / 'aida-server').touch()
        archive = self.root / 'release.tar.gz'
        with tarfile.open(archive, 'w:gz') as tar:
            for path in self.src.iterdir():
                tar.add(path, arcname=path.name)
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        curl = bin_dir / 'curl'
        curl.write_text('#!/bin/sh\n[ "$1 $2" = "-fSL -o" ] || exit 2\ncp "$FIXTURE_ARCHIVE" "$3"\n')
        curl.chmod(0o755)
        env = dict(self.env, PATH=str(bin_dir) + ':' + self.env['PATH'],
                   FIXTURE_ARCHIVE=str(archive))
        result = subprocess.run(['bash', str(ROOT / 'scripts/install.sh'), '--version',
                                 'v1.0.0', '--prefix', str(self.dest)], env=env,
                                capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_bundle()


if __name__ == '__main__':
    unittest.main()
