#!/usr/bin/env python3
"""The installer fails loudly on a failed download. trace:TASK-3954 | ai:claude

A stub `curl` on PATH records requests and simulates download failures.
"""
import io
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
INSTALL = ROOT / 'scripts/install.sh'
ASSET = 'https://github.com/joemooney/aida/releases/download/v1.0.0/aida-linux-x86_64.tar.gz'
GITLAB = 'https://gitlab.example.test'  # trace:BUG-3129 | ai:codex

# Prints curl's own error for a blocked proxy and exits as curl does.
FAILING_CURL = '#!/bin/sh\necho "curl: (56) CONNECT tunnel failed, response 403" >&2\nexit 56\n'


class InstallDownloadFailure(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.prefix = self.root / 'bin'
        self.stubs = self.root / 'stubs'
        self.stubs.mkdir()
        self.env = {'HOME': str(self.root), 'TMPDIR': str(self.root),
                    'PATH': str(self.stubs) + ':/usr/bin:/bin'}

    def stub_curl(self, body):
        curl = self.stubs / 'curl'
        self.calls = self.root / 'curl-called'
        curl.write_text(body.replace('#!/bin/sh\n', '#!/bin/sh\necho "$*" >> curl-called\n', 1))
        curl.chmod(0o755)

    def run_installer(self, *extra, version='v1.0.0'):
        pin = ['--version', version] if version else []
        return subprocess.run(['bash', str(INSTALL), *pin,
                               '--prefix', str(self.prefix), *extra],
                              cwd=self.root, env=self.env, capture_output=True, text=True)

    def assert_failed_loudly(self, result, url=ASSET):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(url, result.stderr)
        self.assertIn('Nothing was installed', result.stderr)
        self.assertNotIn('installed ' + str(self.prefix), result.stdout)
        self.assertEqual(list(self.prefix.glob('*')) if self.prefix.exists() else [], [])

    def test_curl_failure_names_the_url_and_the_offline_route(self):
        self.stub_curl(FAILING_CURL)
        result = self.run_installer()
        self.assert_failed_loudly(result)
        self.assertIn('the download failed', result.stderr)
        self.assertIn('--archive', result.stderr)

    # trace:BUG-3129 | ai:codex
    def test_gitlab_requires_an_address_before_any_download_or_write(self):
        self.stub_curl(FAILING_CURL)
        for host in ('flag', 'env'):
            args = ('--host', 'gitlab') if host == 'flag' else ()
            if host == 'env':
                self.env['AIDA_RELEASE_HOST'] = 'gitlab'
            for base in (None, ''):
                self.env.pop('AIDA_GITLAB_BASE_URL', None)
                if base is not None:
                    self.env['AIDA_GITLAB_BASE_URL'] = base
                for version in (None, 'v1.0.0'):
                    with self.subTest(host=host, base=base, version=version):
                        result = self.run_installer(*args, version=version)
                        self.assertEqual(result.returncode, 1)
                        self.assertEqual(result.stderr, (
                            'error: --host gitlab needs the address of your GitLab server: '
                            'set AIDA_GITLAB_BASE_URL, for example '
                            f'AIDA_GITLAB_BASE_URL={GITLAB}\n'))
                        self.assertFalse(self.calls.exists())
                        self.assertEqual(list(self.root.iterdir()), [self.stubs])

    def test_gitlab_curl_urls_with_and_without_trailing_slash(self):
        self.stub_curl(
            '#!/bin/sh\n'
            'if [ "$#" = 2 ]; then echo \'{"tag_name":"v1.0.0"}\'; exit 0; fi\n'
            'exit 1\n')
        api = GITLAB + '/api/v4/projects/ai%2Faida'
        asset = api + '/packages/generic/aida/v1.0.0/aida-linux-x86_64.tar.gz'
        for base in (GITLAB, GITLAB + '/'):
            self.env['AIDA_GITLAB_BASE_URL'] = base
            for version in (None, 'v1.0.0'):
                with self.subTest(base=base, version=version):
                    self.calls.unlink(missing_ok=True)
                    result = self.run_installer('--host', 'gitlab', version=version)
                    self.assert_failed_loudly(result, asset)
                    urls = [line.split()[-1] for line in self.calls.read_text().splitlines()]
                    lookup = [] if version else [api + '/releases/permalink/latest']
                    self.assertEqual(urls, lookup + [asset])

    # trace:STORY-3856 | ai:codex
    def test_gitlab_download_failure_names_default_and_override_projects(self):
        self.stub_curl(FAILING_CURL)
        self.env['AIDA_GITLAB_BASE_URL'] = GITLAB
        for project in ('ai%2Faida', '2'):
            with self.subTest(project=project):
                if project == '2':
                    self.env['AIDA_GITLAB_PROJECT_ID'] = project
                url = (f'{GITLAB}/api/v4/projects/{project}'
                       '/packages/generic/aida/v1.0.0/aida-linux-x86_64.tar.gz')
                self.assert_failed_loudly(self.run_installer('--host', 'gitlab'), url)

    def test_arm64_linux_is_refused_before_curl(self):
        uname = self.stubs / 'uname'
        uname.write_text('#!/bin/sh\ncase "$1" in -s) echo Linux;; -m) echo "$TEST_ARCH";; esac\n')
        uname.chmod(0o755)
        self.stub_curl('#!/bin/sh\nexit 1\n')
        self.env['AIDA_GITLAB_BASE_URL'] = GITLAB
        for arch in ('aarch64', 'arm64'):
            for host in ('github', 'gitlab'):
                with self.subTest(arch=arch, host=host):
                    self.env['TEST_ARCH'] = arch
                    result = self.run_installer('--host', host)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('No arm64 Linux binary is published', result.stderr)
                    self.assertIn('Build AIDA from source', result.stderr)
                    self.assertFalse((self.root / 'curl-called').exists())
                    self.assertFalse(self.prefix.exists())

    def test_empty_download_is_refused(self):
        self.stub_curl('#!/bin/sh\n: > "$3"\n')
        result = self.run_installer()
        self.assert_failed_loudly(result)
        self.assertIn('the download was empty', result.stderr)

    def test_cut_off_archive_is_refused_before_installing(self):
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode='w:gz') as tar:
            payload = os.urandom(64 * 1024)
            info = tarfile.TarInfo('aida')
            info.size, info.mode = len(payload), 0o755
            tar.addfile(info, io.BytesIO(payload))
        partial = self.root / 'partial.tar.gz'
        partial.write_bytes(data.getvalue()[: len(data.getvalue()) // 2])
        self.stub_curl('#!/bin/sh\ncp "$PARTIAL" "$3"\n')
        self.env['PARTIAL'] = str(partial)
        result = self.run_installer()
        self.assert_failed_loudly(result)
        self.assertIn('incomplete', result.stderr)

    def test_an_error_page_saved_as_the_archive_is_refused(self):
        self.stub_curl('#!/bin/sh\necho "<html>403 Forbidden</html>" > "$3"\n')
        self.assert_failed_loudly(self.run_installer())

    def test_offline_archive_installs_without_the_network(self):
        archive = self.root / 'aida-linux-x86_64.tar.gz'
        with tarfile.open(archive, 'w:gz') as tar:
            for name in ('aida', 'aida-porcelain'):
                body = ('#!/bin/sh\necho ' + name + '\n').encode()
                info = tarfile.TarInfo(name)
                info.size, info.mode = len(body), 0o755
                tar.addfile(info, io.BytesIO(body))
        self.stub_curl(FAILING_CURL)
        # trace:STORY-3962 | ai:codex
        self.prefix.mkdir()
        (self.prefix / 'aida-server').symlink_to('missing')
        for host in ('github', 'gitlab'):
            with self.subTest(host=host):
                result = subprocess.run(['bash', str(INSTALL), '--host', host, '--prefix',
                                         str(self.prefix), '--archive', archive.name],
                                        cwd=self.root, env=self.env, capture_output=True,
                                        text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn('CONNECT tunnel failed', result.stderr)
                self.assertFalse(self.calls.exists())
                self.assertTrue((self.prefix / 'aida-porcelain').is_file())
                self.assertEqual(os.readlink(self.prefix / 'aida-server'), 'missing')
                self.assertEqual(result.stdout.splitlines().count(
                    f"aida-server is no longer part of AIDA; the web pages and server are the separate project aida-web. The old file at {self.prefix / 'aida-server'} was left in place."), 1)

    def test_missing_offline_archive_is_refused(self):
        result = self.run_installer('--archive', 'missing.tar.gz')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('missing.tar.gz is missing or empty', result.stderr)
        self.assertFalse(self.prefix.exists())

    def test_documented_command_exits_non_zero_when_the_script_download_fails(self):
        # Run the exact command the README tells a new user to paste.
        readme = (ROOT / 'README.md').read_text()
        command = re.search(r'^curl -fsSL \S+/install\.sh .*$', readme, re.M).group(0)
        self.stub_curl(FAILING_CURL)
        result = subprocess.run(['bash', '-c', command], cwd=self.root, env=self.env,
                                capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('CONNECT tunnel failed', result.stderr)
        self.assertFalse(self.prefix.exists())

    def test_a_cut_off_installer_script_runs_nothing(self):
        lines = INSTALL.read_text().splitlines(keepends=True)
        for cut in (len(lines) // 3, len(lines) // 2, len(lines) * 3 // 4):
            with self.subTest(cut=cut):
                self.stub_curl('#!/bin/sh\necho "curl called" >&2\nexit 0\n')
                result = subprocess.run(['bash', '-s', '--', '--prefix', str(self.prefix)],
                                        input=''.join(lines[:cut]), cwd=self.root,
                                        env=self.env, capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn('Downloading', result.stdout)
                self.assertNotIn('curl called', result.stderr)
                self.assertFalse(self.prefix.exists())


if __name__ == '__main__':
    unittest.main()
