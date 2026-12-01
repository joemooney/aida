"""S1 protocol, kernel-credential transport and lifecycle refusal fixtures.
No vendor, real grant, mutable canonical store or production mutation handler.
trace:TASK-3225 | ai:codex
"""
import array
import ast
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / 'aida-cli-lib/src'
ns = {}
for name in ('containment/egress_probe.py', 'containment/contained_lane.py',
             'store_mutation/service.py', 'store_mutation/client.py', 'containment/contained_host.py'):
    exec(compile((SOURCE / name).read_text(), name, 'exec'), ns)
Service, Refusal = ns['StoreMutationSession'], ns['MutationRefusal']
parse = ns['mutation_request']


def require_live_fixtures():
    return os.environ.get('AIDA_REQUIRE_STORE_MUTATION_LIVE') == '1'


class Identity:
    def __init__(self):
        self.allowed = {os.getpid()}
        self.calls = []
        self.closed = False

    def check(self, pid, uid, gid, sender_fd=None):
        self.calls.append((pid, uid, gid))
        return not self.closed and pid in self.allowed and uid == os.getuid() and gid == os.getgid()

    def close(self):
        self.closed = True


def charged_quota_cycles(fixture_uid, invoking_uid):
    # Executed with the production helper globals under the fixture uid.
    assert os.getuid() == os.geteuid() == fixture_uid
    with open('/proc/self/uid_map') as mapping:
        host_uid, = [outer + fixture_uid - inner
                     for inner, outer, count in (map(int, line.split()) for line in mapping)
                     if inner <= fixture_uid < inner + count]
    assert host_uid not in (0, invoking_uid), host_uid

    def charged():
        with open('/proc/key-users') as rows:
            row, = [line.split() for line in rows if line.split()[0] == f'{os.getuid()}:']
        return int(row[3].split('/')[0])  # qnkeys, not nkeys or qnbytes

    seed = keyctl(KEYCTL_JOIN, C.c_char_p(None))
    assert seed >= 0, C.get_errno()
    desc = C.c_char_p(b'aida-grant:fixture')
    original = LIBC.syscall(248, C.c_char_p(b'user'), desc, C.c_char_p(b'x'), C.c_size_t(1),
                            C.c_long(SESSION))
    assert original >= 0, C.get_errno()
    # Keep the witness links in a distinct ring: linking a copied key into
    # seed itself would replace the original key with the same description.
    anchor = LIBC.syscall(248, C.c_char_p(b'keyring'), C.c_char_p(b'witness'),
                          C.c_void_p(None), C.c_size_t(0), C.c_long(seed))
    assert anchor >= 0, C.get_errno()
    baseline = charged()
    for mode in ('startup-refusal', 'cancellation', 'launcher-death'):
        cancel_r, cancel_w = os.pipe()
        ready_r, ready_w = os.pipe()
        accept_r, accept_w = os.pipe()
        owner = os.fork()
        if owner == 0:
            try:
                for fd in (cancel_w, ready_r, accept_w):
                    os.close(fd)
                # Hold the original session across the join so the owner can
                # link both allocations into the test parent's witness.
                thread = keyctl(0, -1, 1)
                assert thread >= 0
                assert keyctl(8, seed, thread) == 0
                before_launch = charged()
                with isolate_keyring('fixture', 60):
                    ring = keyctl(0, SESSION, 0)
                    key = keyctl(KEYCTL_SEARCH, ring, C.c_char_p(b'user'), desc)
                    assert ring > 0 and key > 0 and key != original
                    for serial in (ring, key):
                        assert keyctl(8, serial, anchor) == 0
                    assert charged() == before_launch + 2

                    def worker():
                        os.write(ready_w, b'R')
                        assert os.read(accept_r, 1) == b'R'
                        os.set_inheritable(ready_w, True)
                        os.execv('/usr/bin/python3', ['python3', '-I', '-c',
                                 f'import os, signal; os.write({ready_w}, b"X"); signal.pause()'])

                    status = supervise_keyring_worker(worker, cancel_r, lambda: False)
                    assert status == 128 + signal.SIGTERM, status  # graceful stop, no escalation
            except BaseException:
                import traceback
                traceback.print_exc()
                os._exit(1)
            os._exit(0)
        for fd in (cancel_r, ready_w, accept_r):
            os.close(fd)
        launcher = None
        if mode == 'launcher-death':
            launcher = os.fork()
            if launcher == 0:
                os.close(ready_r)
                os.close(accept_w)
                signal.pause()
                os._exit(1)
            os.close(cancel_w)
        try:
            assert select.select([ready_r], [], [], 2)[0] and os.read(ready_r, 1) == b'R'
            if mode != 'startup-refusal':
                os.write(accept_w, b'R')
                assert select.select([ready_r], [], [], 2)[0] and os.read(ready_r, 1) == b'X'
            assert charged() >= baseline + 2
        finally:
            # Same EOF signal as ContainedChild::drop. In the startup case
            # the exec barrier still has a writer, so it cannot trigger exit.
            if launcher is None:
                os.close(cancel_w)
            else:
                os.kill(launcher, signal.SIGKILL)
                assert os.waitpid(launcher, 0)[1] == signal.SIGKILL
            _, status = os.waitpid(owner, 0)
            os.close(accept_w)
            os.close(ready_r)
        assert status == 0, status
        deadline = time.monotonic() + 5
        while charged() != baseline and time.monotonic() < deadline:
            time.sleep(.02)
        recovered = charged()
        assert recovered == baseline, (mode, baseline, recovered)
        assert keyctl(KEYCTL_SEARCH, seed, C.c_char_p(b'user'), desc) == original
        print(f'{mode}: post-stop qnkeys={recovered}, baseline={baseline}', flush=True)


class ContainedKeyringTests(unittest.TestCase):
    def test_kernel_unlinks_lane_keys_even_when_another_ring_retains_them(self):
        # Use a dedicated thread so changing its session keyring cannot
        # replace the test runner's credentials. Count links in its private
        # thread keyring: other jobs under this uid can change /proc/key-users.
        from concurrent.futures import ThreadPoolExecutor
        import ctypes as C
        import errno
        import platform
        if platform.machine() != 'x86_64':
            self.skipTest('host supervisor requires x86_64')

        def cycles():
            ctl = ns['keyctl']
            anchor = ctl(0, -1, 1)  # Create the private thread keyring.
            if anchor < 0 and C.get_errno() in (errno.EACCES, errno.EPERM, errno.ENOSYS):
                self.skipTest('kernel keyrings unavailable')
            self.assertGreaterEqual(anchor, 0)
            baseline = ctl(11, anchor, 0, 0)
            self.assertGreaterEqual(baseline, 0)
            desc = C.c_char_p(b'aida-grant:fixture')
            for grant in ('fixture', 'fixture', 'fixture', ''):
                seed = ctl(1, C.c_char_p(None))
                self.assertGreaterEqual(seed, 0)
                original = ns['LIBC'].syscall(248, C.c_char_p(b'user'), desc,
                                              C.c_char_p(b'x'), C.c_size_t(1), C.c_long(-3))
                self.assertGreaterEqual(original, 0)
                with ns['isolate_keyring'](grant, 60):
                    ring = ctl(0, -3, 0)
                    owned = [ring]
                    if grant:
                        copied = ctl(10, ring, C.c_char_p(b'user'), desc)
                        self.assertNotEqual(copied, original)
                        owned.append(copied)
                    for serial in owned:
                        self.assertEqual(ctl(8, serial, anchor), 0)
                    self.assertEqual(ctl(11, anchor, 0, 0), baseline + 4 * len(owned))
                deadline = time.monotonic() + 5
                while ctl(11, anchor, 0, 0) != baseline and time.monotonic() < deadline:
                    time.sleep(.01)
                self.assertEqual(ctl(11, anchor, 0, 0), baseline)
        with ThreadPoolExecutor(max_workers=1) as worker:
            worker.submit(cycles).result()

    def test_charged_quota_recovers_after_forced_supervisor_stop(self):
        # Use a subordinate host uid so other sessions cannot perturb the
        # denominator. Pass source on stdin since this uid may not traverse
        # the checkout. Refuse to measure against the invoking uid.
        import secrets
        uid = 1 + secrets.randbelow(60000)
        prefix = ['unshare', '--user', '--map-root-user', '--map-auto',
                  '--setuid', str(uid), '--setgid', str(uid)]
        try:
            subprocess.run(prefix + ['true'], capture_output=True, text=True, timeout=5, check=True)
        except (OSError, subprocess.CalledProcessError) as error:
            detail = (getattr(error, 'stderr', None) or str(error)).strip()
            reason = 'subordinate uid fixture unavailable: ' + detail
            if require_live_fixtures():
                self.fail(reason)
            self.skipTest(reason)
        source = '\n'.join((SOURCE / name).read_text() for name in
                           ('containment/egress_probe.py', 'containment/contained_host.py'))
        import inspect
        source += '\n' + inspect.getsource(charged_quota_cycles)
        source += f'\ncharged_quota_cycles({uid}, {os.getuid()})'
        result = subprocess.run(prefix + [sys.executable, '-I', '-'], input=source,
                                capture_output=True, text=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        print(result.stdout, end='', flush=True)

    # trace:BUG-2794 | ai:codex
    def test_private_key_count_returns_to_baseline_across_launch_cycles(self):
        import ctypes
        import errno
        parent, ring, copied = 100, 101, 102
        restrictions = {
            'ring_permissions': (ns['KEYCTL_SETPERM'], ring, 'cannot restrict lane keyring'),
            'key_permissions': (ns['KEYCTL_SETPERM'], copied, 'cannot restrict the child grant key'),
            'key_timeout': (ns['KEYCTL_TIMEOUT'], copied, 'cannot set child grant key timeout'),
        }
        live = set()
        invalidated = []

        def keyctl(op, *args):
            if op == ns['KEYCTL_SEARCH']:
                return parent
            if op == ns['KEYCTL_READ']:
                return 1
            if op == ns['KEYCTL_JOIN']:
                live.add(ring)
                return ring
            restriction = restrictions.get(failure)
            if restriction and (op, args[0]) == restriction[:2]:
                self.assertIn(args[0], live)
                ctypes.set_errno(errno.EPERM)
                return -1
            if op == ns['KEYCTL_INVALIDATE']:
                invalidated.append(args[0])
                if failure == 'both':
                    ctypes.set_errno(errno.EPERM)
                    return -1
                live.remove(args[0])
            return 0

        def syscall(number, *args):
            if number == 444:
                return 1
            if number == 317:
                args[-1]._obj[:] = [ctypes.sizeof(ns[t]) for t in ('Notification', 'Response', 'Data')]
                return 0
            self.assertEqual(number, 248)
            if failure in ('quota', 'both'):
                ctypes.set_errno(errno.EDQUOT)
                return -1
            live.add(copied)
            return copied

        def worker(cfg, receipt, acceptance):
            self.assertEqual(live, {parent, ring, copied} if cfg['grant'] else {parent, ring})
            if failure == 'worker':
                raise RuntimeError('worker failed')
            return 17 if failure == 'nonzero' else 0

        libc = Mock(syscall=syscall, prctl=Mock(return_value=0))
        run_worker = Mock(side_effect=worker)
        with patch.dict(ns, keyctl=keyctl, LIBC=libc, run_isolated_host=run_worker,
                        supervise_keyring_worker=lambda run, *_: run()), \
                patch.object(ns['platform'], 'machine', return_value='x86_64'):
            def launch():
                return ns['host_contained'](dict(grant='' if failure == 'grantless' else 'child', ttl=120), 4, 5, 6)

            for failure in ('', 'nonzero', 'worker', 'grantless', 'quota', 'both', *restrictions):
                with self.subTest(failure=failure):
                    live.clear()
                    live.add(parent)
                    invalidated.clear()
                    run_worker.reset_mock()
                    if failure == 'both':
                        with self.assertRaisesRegex(RuntimeError, 'kernel key quota.*cannot invalidate'):
                            launch()
                    elif failure in restrictions:
                        with self.assertRaisesRegex(RuntimeError, restrictions[failure][2]):
                            launch()
                    elif failure in ('worker', 'quota'):
                        with self.assertRaisesRegex(RuntimeError, 'kernel key quota' if failure == 'quota' else 'worker'):
                            launch()
                    else:
                        self.assertEqual(launch(), 17 if failure == 'nonzero' else 0)
                    if failure in ('quota', 'both', *restrictions):
                        run_worker.assert_not_called()
                    else:
                        run_worker.assert_called_once()
                    ring_only = failure in ('grantless', 'quota', 'both', 'ring_permissions')
                    self.assertEqual(invalidated, [ring] if ring_only else [copied, ring])
                    self.assertEqual(live, {parent, ring} if failure == 'both' else {parent})


class ContainedHostShutdownTests(unittest.TestCase):
    # trace:BUG-2480 | ai:codex
    def test_notification_peer_hangup_does_not_block_lane_shutdown(self):
        for mode in ('hangup', 'notification', 'cancelled'):
            with self.subTest(mode=mode):
                result = subprocess.run(
                    [sys.executable, '-m', 'tests.test_store_mutation', '--shutdown-helper', mode],
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=3)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn('notification-shutdown-ok', result.stdout)


class SeatPreflightDiagnosticTests(unittest.TestCase):
    # trace:TASK-3927 | ai:claude
    def probe(self, code, *lines):
        script = 'import sys\nfor l in sys.argv[2:]: print(l, file=sys.stderr if "err" in l else sys.stdout)\n' \
                 'sys.exit(int(sys.argv[1]))'
        return [sys.executable, '-I', '-u', '-c', script, str(code), *lines]

    def test_failing_probe_names_exit_code_redacted_tail(self):
        secret = 'abcd' * 10
        hexrun = '0123456789abcdef' * 3
        lines = ['early-%02d' % i for i in range(30)] + [
            'stderr err: grant file unreadable', 'token=' + secret,
            'Authorization: Bearer sk-live-xyz', 'header bearer opaque-1', 'digest ' + hexrun, 'has `tick`']
        with self.assertRaises(RuntimeError) as raised:
            ns['seat_preflight'](self.probe(3, *lines))
        message = str(raised.exception)
        self.assertIn('preflight refused (exit 3)', message)
        self.assertIn('last 20 probe output lines', message)
        self.assertIn('  `stderr err: grant file unreadable`', message)
        self.assertIn('`token=[REDACTED]`', message)
        self.assertIn('`header bearer [REDACTED]`', message)
        self.assertIn('`digest [REDACTED]`', message)
        self.assertIn("`has 'tick'`", message)
        for leaked in (secret, 'sk-live-xyz', 'opaque-1', hexrun, 'early-15'):
            self.assertNotIn(leaked, message)
        self.assertIn('early-16', message)
        self.assertLessEqual(len(message.encode()), 4096)

    def test_truncated_first_line_and_control_characters_are_not_shown(self):
        with self.assertRaises(RuntimeError) as raised:
            ns['seat_preflight'](self.probe(2, 'pw' + ' q' * 2500, 'bell\x1b[31m'))
        message = str(raised.exception)
        self.assertNotIn(' q q', message)
        self.assertIn('`bell?[31m`', message)

    def test_passing_probe_unchanged_and_grantless_success_still_refuses(self):
        self.assertIsNone(ns['seat_preflight'](
            self.probe(0, 'noise', 'seat_grant_valid=true expected_seat=true')))
        with self.assertRaises(RuntimeError) as raised:
            ns['seat_preflight'](self.probe(0))
        self.assertIn('(exit 0); probe printed no output', str(raised.exception))


class ContainedHostPreflightTests(unittest.TestCase):
    # trace:BUG-2717 | ai:codex
    def test_notification_listener_before_exec(self):
        for mode in ('open', 'hangup', 'exit-hangup', 'withdrawn'):
            with self.subTest(mode=mode):
                result = subprocess.run(
                    [sys.executable, '-m', 'tests.test_store_mutation', '--preflight-helper', mode],
                    capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 0, result.stderr)


class StoreMutationTests(unittest.TestCase):
    def setUp(self):
        self.identity = Identity()
        self.error = None
        self.auth_calls = 0
        self.epoch = str(uuid.uuid4())
        self.binding = dict(epoch=self.epoch, specs=[str(uuid.uuid4())], role='implementer')
        self.service = Service(self.binding, self.identity, self.authorize)
        self.addCleanup(self.service.close)
        self.credentials = (os.getpid(), os.getuid(), os.getgid())

    def authorize(self):
        self.auth_calls += 1
        return self.error

    def request(self, op='session_probe', data=None, **kwargs):
        return dict(version=1, launch_epoch=self.epoch, request_id=str(uuid.uuid4()),
                    op=op, data={'challenge': 'probe'} if data is None else data, **kwargs)

    def wire(self, request):
        return json.dumps(request).encode()

    def dispatch(self, request):
        return json.loads(self.service.dispatch(self.wire(request), self.credentials))

    def refuses(self, error, request):
        with self.assertRaisesRegex(Refusal, '^' + error + '$'):
            self.dispatch(request)

    def test_authority_timeout_is_fatal_for_future_checks_and_rust_duplicate(self):
        helper, host = socket.socketpair()
        duplicate = socket.socket(fileno=os.dup(helper.fileno()))
        self.addCleanup(duplicate.close)
        self.addCleanup(host.close)
        authority = ns['MutationAuthority'](helper)
        helper.settimeout(.05)
        release, revoked, computed = threading.Event(), threading.Event(), threading.Event()
        replies, requests, errors = [], [], []
        def responder():
            try:
                host.settimeout(2)
                requests.append(host.recv(1))
                reply = b'R' if revoked.is_set() else b'Y'
                computed.set()
                if not release.wait(2):
                    raise RuntimeError('responder watchdog')
                try:
                    host.sendall(reply)
                    replies.append(reply)
                except OSError:
                    replies.append(b'closed')
                requests.append(host.recv(1))
            except BaseException as error:
                errors.append(error)
        thread = threading.Thread(target=responder)
        thread.start()
        results = []
        caller = threading.Thread(target=lambda: results.append(authority()))
        caller.start()
        try:
            self.assertTrue(computed.wait(2))
            caller.join(timeout=3)
            self.assertFalse(caller.is_alive())
            self.assertEqual(results, ['Unavailable'])
            revoked.set()
            release.set()  # result computed before revocation arrives late
            thread.join(timeout=3)
            self.assertFalse(thread.is_alive())
            self.assertFalse(errors, errors)
            self.assertEqual(replies, [b'closed'])
            self.assertEqual(requests, [b'?', b''])
            self.assertEqual(authority(), 'Unavailable')
            # shutdown, unlike close, also poisons the Rust owner's duplicate.
            self.assertEqual(duplicate.recv(1), b'')
            with self.assertRaises(OSError):
                duplicate.sendall(b'?')
            self.assertTrue(authority.failed)
        finally:
            release.set()
            thread.join(timeout=3)
            caller.join(timeout=3)

    def test_closed_operations_and_schemas(self):
        for op in ('own_claim', 'queue_done', 'exec', 'unknown'):
            self.refuses('UnsupportedOperation', self.request(op))
        for field in ('path', 'cwd', 'store', 'program', 'argv', 'git_config', 'replacement', 'role', 'grant', 'pid'):
            req = self.request()
            req['data'][field] = '/host/canary'
            self.refuses('InvalidRequest', req)
            req = self.request()
            req[field] = '/host/canary'
            self.refuses('InvalidRequest', req)
        self.assertFalse(self.service.accepted)

    # trace:TASK-3223 | ai:codex
    def test_canonical_schemas_are_closed_and_cannot_select_authority(self):
        for op, extra in [('comment_add', {'content': 'hello'}),
                          ('spec_edit', {'fields': {'title': 'updated'}}),
                          ('spec_edit', {'fields': {'priority': 'HIGH'}}),
                          ('spec_edit', {'fields': {'priority': 'med'}}),
                          ('spec_edit', {'fields': {'weight': 0.75}}),
                          ('spec_edit', {'fields': {'weight': None}}),
                          ('spec_edit', {'fields': {'tags': []}}),
                          ('spec_edit', {'fields': {'tags': ['alpha', ' beta ', 'alpha']}})]:
            data = dict(spec_id='TASK-1', expected_revision='a' * 64, **extra)
            self.assertEqual(parse(self.wire(self.request(op, data)))['data'], data)
            for field in ('author', 'path', 'status', 'grant', 'replacement'):
                self.refuses('InvalidRequest', self.request(op, dict(data, **{field: 'x'})))
        for fields in ({'tags': None}, {'tags': 'one,two'}, {'tags': [1]}, {'tags': ['one two']}, {'tags': ['x' * 513]}, {'tags': ['x'] * 257}, {'tags': ['x\x7f']}, {'weight': True}, {'weight': '42'}, {'weight': 1e100}, {'weight': float('inf')}, {'priority': 'urgent'}, {'priority': None}, {'priority': 1},
                       {'status': 'Completed'}, {}, {'title': None}, {'title': ''},
                       {'title': None, 'description': 'text'},
                       {'title': 'title', 'description': None}):
            self.refuses('InvalidRequest', self.request('spec_edit', dict(spec_id='TASK-1', expected_revision='a' * 64, fields=fields)))
        self.refuses('InvalidRequest', self.request('comment_add', dict(spec_id='TASK-1', expected_revision='stale', content='hi')))
        self.refuses('InvalidRequest', self.request('comment_add', dict(spec_id='TASK-1', expected_revision='A' * 64, content='hi')))
        for op in ('comment_edit', 'comment_delete'):
            self.refuses('UnsupportedOperation', self.request(op, dict(
                spec_id='TASK-1', expected_revision='a' * 64,
                comment_id=str(uuid.uuid4()), content='replacement')))

    def test_staged_canonical_verbs_refuse_without_calling_host(self):
        for op, extra in [('comment_add', {'content': 'hello'}),
                          ('spec_edit', {'fields': {'description': 'text'}}),
                          ('own_claim', {}), ('queue_done', {})]:
            self.refuses('UnsupportedOperation', self.request(op, dict(spec_id='TASK-1', expected_revision='a' * 64, **extra)))
        probe = self.dispatch(self.request())
        self.assertEqual(probe['result']['permitted_verbs'], ['session_probe', 'request_status'])
        self.assertEqual(len(self.service.accepted), 1)

    def test_profile_is_private_session_configuration_not_mutation_data(self):
        for invalid in ('', 'unknown', True, None, ['mediated']):
            with self.subTest(profile=invalid), self.assertRaisesRegex(Refusal, 'InvalidRequest'):
                Service(dict(self.binding, store_profile=invalid), self.identity, self.authorize)
        # Selecting mediation in one session cannot widen a sibling S1 session.
        mediated = Service(dict(self.binding, store_profile='mediated'), self.identity, self.authorize)
        self.addCleanup(mediated.close)
        probe = self.request()
        response = json.loads(mediated.dispatch(self.wire(probe), self.credentials))
        self.assertEqual(response['result']['permitted_verbs'],
                         ['session_probe', 'request_status', 'comment_add', 'spec_edit'])
        self.assertEqual(self.dispatch(self.request())['result']['permitted_verbs'],
                         ['session_probe', 'request_status'])
        # Neither S2b verb acquires a route through this profile.
        for op in ('own_claim', 'queue_done'):
            with self.assertRaisesRegex(Refusal, 'UnsupportedOperation'):
                mediated.dispatch(self.wire(self.request(op)), self.credentials)
        data = dict(spec_id='TASK-1', expected_revision='a' * 64, content='hello',
                    store_profile='mediated')
        self.refuses('InvalidRequest', self.request('comment_add', data))

    def test_multiline_canonical_schemas_reject_only_other_controls(self):
        for text in ('first\n\tsecond', 'bad\r', 'bad\x00', 'bad\x7f', 'bad\x85'):
            for op, extra in [('comment_add', {'content': text}),
                              ('spec_edit', {'fields': {'description': text}})]:
                request = self.request(op, dict(spec_id='TASK-1', expected_revision='a' * 64, **extra))
                if text.startswith('first'):
                    self.assertEqual(parse(self.wire(request))['data'], request['data'])
                else:
                    with self.assertRaisesRegex(Refusal, 'InvalidRequest'):
                        parse(self.wire(request))

    # trace:TASK-3223 | ai:codex
    def test_oversized_post_operation_reply_is_unknown_not_unavailable(self):
        class Authority:
            def __init__(self):
                self.operations = []

            def __call__(self):
                return None

            def operation(self, request):
                self.operations.append(request)
                return {'committed': 'x' * 65536}

        authority = Authority()
        self.service = Service(dict(self.binding, store_profile='mediated'), self.identity, authority)
        self.addCleanup(self.service.close)
        request = self.request('comment_add', dict(
            spec_id='TASK-1', expected_revision='a' * 64, content='one comment'))
        self.refuses('OutcomeUnknown', request)
        self.assertEqual(authority.operations, [request])
        self.assertNotIn(request['request_id'], self.service.accepted)

    # trace:TASK-3223 | ai:codex
    def test_mutations_use_correlated_framed_host_rpc_and_do_not_replay_locally(self):
        helper, host = socket.socketpair()
        authority = ns['MutationAuthority'](helper)
        self.addCleanup(helper.close)
        self.addCleanup(host.close)
        self.service = Service(dict(self.binding, store_profile='mediated'), self.identity, authority)
        self.addCleanup(self.service.close)
        request = self.request('comment_add', dict(spec_id='TASK-1', expected_revision='a' * 64, content='one comment'))
        seen, errors = [], []
        def exact(n):
            value = b''
            while len(value) < n:
                chunk = host.recv(n - len(value))
                if not chunk:
                    raise OSError('closed')
                value += chunk
            return value
        def responder():
            try:
                host.settimeout(3)
                for _ in range(2):
                    self.assertEqual(exact(1), b'?'); host.sendall(b'Y')
                    self.assertEqual(exact(1), b'?'); host.sendall(b'Y')
                    self.assertEqual(exact(1), b'M')
                    size = struct.unpack('!I', exact(4))[0]
                    received = json.loads(exact(size)); seen.append(received)
                    reply = json.dumps(dict(launch_epoch=received['launch_epoch'], request_id=received['request_id'], result={'comment_id': 'fixed'})).encode()
                    host.sendall(struct.pack('!I', len(reply)) + reply)
            except BaseException as error:
                errors.append(error)
        thread = threading.Thread(target=responder); thread.start()
        try:
            # Private host selection, without changing protocol globals.
            # Production launcher admission remains gated.
            first = self.dispatch(request)
            self.assertEqual(self.dispatch(request), first)
        finally:
            thread.join(4)
        self.assertFalse(thread.is_alive())
        self.assertFalse(errors, errors)
        self.assertEqual(seen, [request, request])

    def test_malformed_duplicate_trailing_and_non_utf8(self):
        raw = self.wire(self.request())
        for packet in (b'', b'[]', b'null', b'\xff', raw + b'{}', raw[:-1] + b',"op":"session_probe"}',
                       raw.replace(b'"probe"', b'NaN'), raw.replace(b'"probe"', b'"\\u0000"')):
            with self.assertRaises(Refusal):
                parse(packet)

    def test_version_ids_bounds_depth_and_types(self):
        for key, value, error in [('version', 2, 'UnsupportedVersion'), ('version', True, 'InvalidRequest'),
                                  ('launch_epoch', 'x', 'InvalidRequest'), ('request_id', '../x', 'InvalidRequest'),
                                  ('data', [], 'InvalidRequest')]:
            req = self.request()
            req[key] = value
            self.refuses(error, req)
        for challenge in ('x' * 129, 'x' * 16385, '\x00', {'path': '/x'}):
            self.refuses('InvalidRequest', self.request(data={'challenge': challenge}))
        with self.assertRaises(Refusal):
            parse(b'x' * 65537)
        req = self.request()
        req['data'] = {str(i): i for i in range(33)}
        self.refuses('InvalidRequest', req)
        req['data'] = {'challenge': [[[[['deep']]]]]}
        for _ in range(20):
            req['data'] = {'x': req['data']}
        self.refuses('InvalidRequest', req)

    def test_replay_conflict_canonical_digest_and_epoch_scope(self):
        req = self.request()
        first = self.dispatch(req)
        replay = json.loads(self.service.dispatch(json.dumps(req, sort_keys=True).encode(), self.credentials))
        self.assertEqual(first, replay)
        self.assertEqual(len(self.service.accepted), 1)
        req['data']['challenge'] = 'different'
        self.refuses('Conflict', req)
        req = self.request()
        req['launch_epoch'] = str(uuid.uuid4())
        self.refuses('Unauthorized', req)
        self.assertEqual(len(self.service.accepted), 1)

    def test_status_unknown_is_not_success_of_target(self):
        probe = self.request()
        self.dispatch(probe)
        for target, state in ((probe['request_id'], 'completed'), (str(uuid.uuid4()), 'unknown')):
            result = self.dispatch(self.request('request_status', {'request_id': target}))
            self.assertEqual(result['result'], {'state': state})

    def test_authorization_before_replay_and_immediately_before_acceptance(self):
        req = self.request()
        self.dispatch(req)
        for error in ('Expired', 'Revoked', 'Unauthorized', 'Unavailable', 'OutcomeUnknown'):
            self.error = error
            self.refuses(error, req)
        self.error = None
        calls = self.auth_calls
        def revoke_between_checks():
            return 'Revoked' if self.auth_calls > calls else None
        def authorize():
            value = revoke_between_checks()
            self.auth_calls += 1
            return value
        self.service.authorize = authorize
        self.refuses('Revoked', self.request())
        self.assertEqual(len(self.service.accepted), 1)

    def test_sender_identity_rechecked_before_acceptance(self):
        calls = self.auth_calls
        def authorize():
            self.auth_calls += 1
            if self.auth_calls == calls + 2:
                self.identity.closed = True
        self.service.authorize = authorize
        self.refuses('Unauthorized', self.request())
        self.assertFalse(self.service.accepted)

    def test_capacity_no_eviction_and_connection_bounds(self):
        # A bounded fixture pre-fills dedupe without thousands of pointless parses.
        self.service.accepted = {str(uuid.uuid4()): (b'hash', b'response') for _ in range(4096)}
        self.refuses('Busy', self.request())
        self.assertEqual(len(self.service.accepted), 4096)
        clients = [self.service.connect(os.getpid()) for _ in range(8)]
        try:
            with self.assertRaisesRegex(Refusal, 'Busy'):
                self.service.connect(os.getpid())
        finally:
            for client in clients:
                client.close()

    def test_poll_correlates_validated_refusals_and_leaves_bad_packets_unbound(self):
        client = self.service.connect(os.getpid())
        self.addCleanup(client.close)
        client.settimeout(2)
        request = self.request()
        for error in ('Revoked', 'Unauthorized', 'Busy', 'Conflict'):
            self.error = error
            os.write(client.fileno(), self.wire(request))
            self.service.poll()
            reply = json.loads(client.recv(65536))
            self.assertEqual(reply, dict(version=1, launch_epoch=self.epoch,
                request_id=request['request_id'], outcome='error', error=error))
        self.error = None
        for raw in (b'bad-json', self.wire(dict(request, launch_epoch=str(uuid.uuid4())))):
            os.write(client.fileno(), raw)
            self.service.poll()
            reply = json.loads(client.recv(65536))
            self.assertIsNone(reply['request_id'])
            self.assertEqual(reply['outcome'], 'error')
        self.assertFalse(self.service.accepted)

    def test_comment_schema_refuses_blank_text(self):
        for text in ('', ' ', '\n\t', '\u2003'):
            self.refuses('InvalidRequest', self.request('comment_add', dict(
                spec_id='TASK-1', expected_revision='a' * 64, content=text)))

    def test_kernel_credentials_write_is_actual_sender_not_socketpair_creator(self):
        client = self.service.connect(os.getpid())
        self.addCleanup(client.close)
        client.settimeout(2)
        os.write(client.fileno(), self.wire(self.request()))
        self.service.poll()
        self.assertEqual(json.loads(client.recv(65536))['outcome'], 'success')
        self.assertEqual(self.identity.calls[-1], self.credentials)
        # A separate process inherits the SAME client fd: SO_PEERCRED would
        # still name this parent. SCM_CREDENTIALS must name the actual child.
        packet = self.wire(self.request())
        code = 'import os,sys;os.write(int(sys.argv[1]),bytes.fromhex(sys.argv[2]))'
        child = subprocess.run([sys.executable, '-c', code, str(client.fileno()), packet.hex()],
                               pass_fds=(client.fileno(),), timeout=5)
        self.assertEqual(child.returncode, 0)
        self.service.poll()
        self.assertEqual(json.loads(client.recv(65536))['error'], 'Unauthorized')
        self.assertEqual(len(self.service.accepted), 1)

    def test_ancillary_rights_and_truncated_payload_refuse_without_fd_leak(self):
        client = self.service.connect(os.getpid())
        self.addCleanup(client.close)
        client.settimeout(2)
        with tempfile.TemporaryFile() as canary:
            before = len(os.listdir('/proc/self/fd'))
            client.sendmsg([self.wire(self.request())], [(socket.SOL_SOCKET, socket.SCM_RIGHTS,
                                                        array.array('i', [canary.fileno()]))])
            self.service.poll()
            self.assertEqual(json.loads(client.recv(65536))['error'], 'InvalidRequest')
            self.assertEqual(len(os.listdir('/proc/self/fd')), before)
        os.write(client.fileno(), b'x' * 65537)
        self.service.poll()
        self.assertEqual(json.loads(client.recv(65536))['error'], 'InvalidRequest')
        self.assertFalse(self.service.accepted)

    def test_channel_close_revocation_idle_deadline_and_fresh_epoch(self):
        client = self.service.connect(os.getpid())
        self.addCleanup(client.close)
        self.service.close()
        self.assertEqual(client.recv(1), b'')
        with self.assertRaisesRegex(Refusal, 'Unavailable'):
            self.service.connect(os.getpid())
        other = Service(dict(self.binding, epoch=str(uuid.uuid4())), Identity(), lambda: None)
        self.addCleanup(other.close)
        self.assertNotEqual(self.service.address, other.address)
        client2 = other.connect(os.getpid())
        self.addCleanup(client2.close)
        for fd, (channel, _) in list(other.channels.items()):
            other.channels[fd] = (channel, time.monotonic() - 1)
        other.poll()
        self.assertEqual(client2.recv(1), b'')

    def test_real_sibling_namespace_connect_transfer_and_proc_fd_refuse(self):
        # Two real lane namespaces. Transfer the exact authorized client FD
        # with SCM_RIGHTS, then use os.write: only per-packet kernel identity
        # can distinguish that writer from the original lane.
        code = r"""import array,json,os,socket,sys
control=socket.socket(fileno=int(sys.argv[1]))
control.send(b'ready')
while True:
    raw,ancillary,_,_=control.recvmsg(65536,socket.CMSG_SPACE(4))
    if not raw: break
    command=json.loads(raw)
    if command['op']=='write':
        rights=array.array('i')
        rights.frombytes(ancillary[0][2])
        client=socket.socket(fileno=rights[0])
        client.settimeout(3)
        os.write(client.fileno(),bytes.fromhex(command['packet']))
        control.send(b'written')
        control.send(client.recv(65536))
        client.close()
    elif command['op']=='connect':
        with socket.socket(socket.AF_UNIX,socket.SOCK_SEQPACKET) as client:
            try: client.connect(command['address'])
            except OSError: control.send(b'connect-refused')
            else: control.send(b'UNEXPECTED-CONNECT')
    elif command['op']=='proc':
        try: fd=os.open(command['path'],os.O_RDWR)
        except OSError: control.send(b'proc-refused')
        else:
            os.close(fd)
            control.send(b'UNEXPECTED-PROC-FD')
"""
        processes, controls = [], []
        try:
            for _ in range(2):
                host, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                controls.append(host)
                host.settimeout(3)
                process = subprocess.Popen(['unshare', '--user', '--map-current-user', '--mount',
                                            '--', sys.executable, '-c', code, str(child.fileno())],
                                           pass_fds=(child.fileno(),), stderr=subprocess.PIPE)
                processes.append(process)
                child.close()
                ready = host.recv(65536)
                if ready != b'ready':
                    diagnostic = process.communicate(timeout=3)[1].decode()
                    if not require_live_fixtures():
                        self.skipTest('sibling namespace prerequisite: ' + diagnostic)
                    self.fail(diagnostic)
            owner, sibling = processes
            identity = ns['MutationIdentity'](owner.pid)
            service = Service(self.binding, identity, lambda: None)
            self.addCleanup(service.close)
            self.assertTrue(identity.check(owner.pid, os.getuid(), os.getgid()))
            self.assertFalse(identity.check(sibling.pid, os.getuid(), os.getgid()))
            with self.assertRaisesRegex(Refusal, '^Unauthorized$'):
                service.connect(sibling.pid)
            controls[1].send(json.dumps(dict(op='connect', address=service.address.decode())).encode())
            self.assertEqual(controls[1].recv(65536), b'connect-refused')
            client = service.connect(owner.pid)
            self.addCleanup(client.close)
            for control, expected in [(controls[0], 'success'), (controls[1], 'Unauthorized')]:
                control.sendmsg([json.dumps(dict(op='write', packet=self.wire(self.request()).hex())).encode()],
                                [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [client.fileno()]))])
                self.assertEqual(control.recv(65536), b'written')
                service.poll()
                reply = json.loads(control.recv(65536))
                self.assertEqual(reply.get('error', reply['outcome']), expected)
            self.assertEqual(len(service.accepted), 1)
            # Linux refuses reopening a socket through procfs even when the
            # sibling can name the host PID and descriptor.
            controls[1].send(json.dumps(dict(op='proc', path='/proc/%d/fd/%d' %
                                             (os.getpid(), client.fileno()))).encode())
            self.assertEqual(controls[1].recv(65536), b'proc-refused')
        finally:
            for control in controls:
                control.close()
            for process in processes:
                if process.poll() is None:
                    process.kill()
                process.communicate(timeout=3)

    def test_namespace_and_process_handles_are_pinned_and_dead_worker_refuses(self):
        identity = ns['MutationIdentity'](os.getpid())
        self.addCleanup(identity.close)
        self.assertEqual(len(identity.ns), 3)
        self.assertTrue(all(not os.get_inheritable(fd) for fd in identity.ns.values()))
        self.assertFalse(identity.check(os.getpid(), os.getuid() + 1, os.getgid()))
        self.assertFalse(identity.check(2**30, os.getuid(), os.getgid()))
        with patch.object(type(identity), 'process_start', return_value='changed'):
            self.assertFalse(identity.check(*self.credentials))
        child = subprocess.Popen([sys.executable, '-c', 'import time;time.sleep(5)'])
        try:
            dead = ns['MutationIdentity'](child.pid)
            self.addCleanup(dead.close)
            child.kill()
            child.wait(timeout=2)
            self.assertFalse(dead.check(*self.credentials))
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=2)

    def test_synthetic_endpoint_has_no_listener_and_cannot_be_replaced(self):
        self.assertFalse(os.path.exists(self.service.address))
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as client:
            with self.assertRaises(OSError):
                client.connect(self.service.address)
        host = (SOURCE / 'containment/contained_host.py').read_text()
        self.assertIn('path == mutation.address', host)
        self.assertIn("address[2:] in (path, path + b'\\0')", host)
        self.assertIn('original.family == socket.AF_UNIX', host)
        self.assertIn('== socket.SOCK_SEQPACKET', host)
        self.assertLess(host.index('path == mutation.address'), host.index('elif path.startswith(prefix)'))

    def test_live_broker_preflight_receipt_and_post_exec_probe(self):
        # Independent child watchdog: a broker regression cannot hang the suite.
        result = subprocess.run([sys.executable, '-m', 'tests.test_store_mutation', '--live-helper'],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=30)
        if result.returncode == 77 and not require_live_fixtures():
            self.skipTest(result.stderr.strip())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('live-store-channel-ok', result.stdout)

    def test_live_required_launch_refuses_absence_stale_epoch_empty_grant_and_revocation(self):
        endpoint_refusal = 'live store endpoint refused with EACCES'
        for fault, diagnostic in (
            ('absent', endpoint_refusal),
            ('wrong_epoch', endpoint_refusal),
            ('empty_grant', 'contained launch refused: store service requires nonempty grant binding'),
            ('revoked', 'contained launch refused: Revoked'),
        ):
            with self.subTest(fault=fault):
                result = subprocess.run([sys.executable, '-m', 'tests.test_store_mutation', '--live-helper', fault],
                                        capture_output=True, text=True, timeout=30)
                if result.returncode == 77 and not require_live_fixtures():
                    self.skipTest(result.stderr.strip())
                details = result.stdout + result.stderr
                self.assertEqual(result.returncode, 1, details)
                self.assertIn('live fixture grant seeded', result.stdout, details)
                self.assertIn(diagnostic, result.stderr.splitlines(), details)
                self.assertEqual('live authority checked' in result.stdout,
                                 fault in ('wrong_epoch', 'revoked'), details)
                if fault == 'revoked':
                    self.assertIn('vendor-exec-ready', result.stdout, details)
                    self.assertIn('post-exec-store-probe-ready', result.stdout, details)
                    self.assertIn('post-exec-revocation-sent', result.stdout, details)
                    self.assertLess(result.stdout.index('post-exec-store-probe-ready'),
                                    result.stdout.index('post-exec-revocation-sent'), details)
                else:
                    self.assertNotIn('vendor-exec-ready', result.stdout, details)
                self.assertNotIn('live-store-channel-ok', result.stdout, details)

    def test_live_post_exec_authority_stall_within_five_seconds_keeps_lane_alive(self):
        result = subprocess.run([sys.executable, '-m', 'tests.test_store_mutation',
                                 '--live-helper', 'slow_authority'],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=30)
        if result.returncode == 77 and not require_live_fixtures():
            self.skipTest(result.stderr.strip())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('post-exec-authority-delay-ok', result.stdout)
        self.assertIn('live-store-channel-ok', result.stdout)

    def broker_connect(self, path, kind=socket.SOCK_SEQPACKET, service=True, pid=None):
        # Exercise the actual broker branch with kernel notifications replaced
        # at the ioctl boundary. sockaddr is read from real process memory;
        # socket type, FD flags and injected socketpair are real kernel objects.
        import ctypes as C
        original = socket.socket(socket.AF_UNIX, kind)
        self.addCleanup(original.close)
        address = struct.pack('H', socket.AF_UNIX) + path
        memory = C.create_string_buffer(address)
        notification = ns['Notification']()
        notification.id = 41
        notification.pid = os.getpid() if pid is None else pid
        notification.data.arch = 0xc000003e
        notification.data.nr = 42
        notification.data.args[0] = original.fileno()
        notification.data.args[1] = C.addressof(memory)
        notification.data.args[2] = len(address)
        replies, injected = [], []
        def libc_ioctl(fd, operation, pointer):
            self.assertEqual(operation.value, ns['RECV'])
            C.memmove(pointer, C.byref(notification), C.sizeof(notification))
            return 0
        def ioctl(fd, operation, value):
            if operation == ns['ADDFD']:
                self.assertEqual(value.flags, 1)
                self.assertEqual(value.newfd, original.fileno())
                injected.append(socket.socket(fileno=os.dup(value.srcfd)))
                self.addCleanup(injected[-1].close)
            elif operation == ns['SEND']:
                replies.append(value.error)
            else:
                self.assertEqual(operation, ns['VALID'])
        with patch.object(ns['LIBC'], 'ioctl', libc_ioctl), patch.dict(ns,
                ioctl=ioctl, target_socket=lambda pid, fd: os.dup(fd)):
            ns['broker_connect_contained'](-1, -1, b'/private/state', None, 1, None, None,
                                          self.service if service else None)
        return replies, injected

    def test_broker_exact_epoch_seqpacket_only_no_host_path_fallback(self):
        replies, installed = self.broker_connect(self.service.address + b'\0')
        self.assertEqual(replies, [0])
        self.assertEqual(len(installed), 1)
        client = installed[0]
        client.settimeout(1)
        os.write(client.fileno(), self.wire(self.request()))
        self.service.poll()
        self.assertEqual(json.loads(client.recv(65536))['outcome'], 'success')
        for path in (b'\0' + self.service.address, self.service.address + b'/extra',
                     self.service.address + b'\0\0', self.service.address.replace(b'service', b'../service'),
                     ('/run/aida-mutation/%s/service' % uuid.uuid4()).encode()):
            replies, installed = self.broker_connect(path)
            self.assertNotEqual(replies, [0], path)
            self.assertFalse(installed)
        for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
            replies, installed = self.broker_connect(self.service.address, kind=kind)
            self.assertNotEqual(replies, [0])
            self.assertFalse(installed)
        replies, installed = self.broker_connect(self.service.address, service=False)
        self.assertNotEqual(replies, [0])
        self.assertFalse(installed)

    # trace:BUG-2716 | ai:codex
    def test_negative_sender_pidfd_cleanup_keeps_channel_serviceable(self):
        channel = Mock(spec=socket.socket)
        self.service.channels[1] = (channel, time.monotonic() + 5)
        identity = ns['MutationIdentity'](os.getpid())
        self.addCleanup(identity.close)
        credentials = (socket.SOL_SOCKET, socket.SCM_CREDENTIALS,
                       struct.pack('3i', *self.credentials))

        def poll_packet(fd):
            request = self.request()
            pidfd = (socket.SOL_SOCKET, ns['SCM_PIDFD'], struct.pack('i', fd))
            channel.recvmsg.return_value = (self.wire(request), [credentials, pidfd], 0, None)
            channel.send.reset_mock()
            self.service.poll()
            channel.send.assert_called_once()
            reply = json.loads(channel.send.call_args.args[0])
            self.assertEqual(reply['request_id'], request['request_id'])
            return reply

        with patch.object(os, 'close', wraps=os.close) as close:
            with patch.object(self.service, 'identity', identity):
                for fd in (-1, -2, -(2 ** 31)):
                    with self.subTest(fd=fd):
                        self.assertEqual(poll_packet(fd)['error'], 'Unauthorized')
                        close.assert_not_called()
            self.assertFalse(self.service.accepted)
            # Use the fixture identity for success outside a contained UID map.
            sender_fd = os.pidfd_open(os.getpid())
            self.assertEqual(poll_packet(sender_fd)['outcome'], 'success')
            close.assert_called_once_with(sender_fd)

    def test_queued_dead_sender_pidfd_refuses_even_if_numeric_pid_is_reused(self):
        child = subprocess.Popen([sys.executable, '-c', 'import time;time.sleep(5)'])
        try:
            sender_fd = os.pidfd_open(child.pid)
            self.addCleanup(os.close, sender_fd)
            child.kill()
            child.wait(timeout=2)
            identity = ns['MutationIdentity'](os.getpid())
            self.addCleanup(identity.close)
            # A new/current process with the claimed numeric PID cannot revive
            # the kernel-held sender object attached to the queued packet.
            self.assertFalse(identity.check(*self.credentials, sender_fd=sender_fd))
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=2)

    def test_client_retry_retains_request_identity(self):
        # Exercise the production client with a real local seqpacket server;
        # first delivery is deliberately lost, then the exact bytes replay.
        with tempfile.TemporaryDirectory() as tmp:
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            path = tmp + '/service'
            listener.bind(path)
            listener.listen(2)
            listener.settimeout(3)
            seen = []
            errors = []
            def server():
                try:
                    for i in range(2):
                        conn, _ = listener.accept()
                        with conn:
                            packet = conn.recv(65536)
                            seen.append(packet)
                            if i == 1:
                                req = json.loads(packet)
                                conn.send(self.service.dispatch(packet, self.credentials))
                except BaseException as e:
                    errors.append(e)
            thread = threading.Thread(target=server)
            thread.start()
            real_socket = socket.socket
            class ClientSocket:
                def __init__(self, *args, **kwargs): self.sock = real_socket(*args, **kwargs)
                def __enter__(self): return self
                def __exit__(self, *args): self.sock.close()
                def __getattr__(self, name): return getattr(self.sock, name)
                def connect(self, endpoint): self.sock.connect(path)
            try:
                # Empty first response is uncertain delivery, not success.
                # The client currently treats malformed data as a bounded retry.
                with patch.dict(ns, socket=__import__('types').SimpleNamespace(
                        socket=ClientSocket, AF_UNIX=socket.AF_UNIX, SOCK_SEQPACKET=socket.SOCK_SEQPACKET,
                        SOCK_CLOEXEC=socket.SOCK_CLOEXEC, CMSG_SPACE=socket.CMSG_SPACE,
                        MSG_CMSG_CLOEXEC=socket.MSG_CMSG_CLOEXEC, SOL_SOCKET=socket.SOL_SOCKET,
                        SCM_RIGHTS=socket.SCM_RIGHTS, MSG_TRUNC=socket.MSG_TRUNC, MSG_CTRUNC=socket.MSG_CTRUNC)):
                    ns['mutation_probe'](self.service.address.decode())
            finally:
                thread.join(timeout=5)
                listener.close()
            self.assertFalse(thread.is_alive())
            self.assertFalse(errors, errors)
            self.assertEqual(len(seen), 2)
            self.assertEqual(seen[0], seen[1])
            self.assertEqual(len(self.service.accepted), 1)


def preflight_helper(mode):
    """Exercise the production preflight through its exec release, after privileged setup."""
    import contextlib
    import ctypes as C
    import errno

    tree = ast.parse((SOURCE / 'containment/contained_host.py').read_text())
    host = next(node for node in tree.body if getattr(node, 'name', '') == 'run_isolated_host')
    body = next(node.body for node in host.body if isinstance(node, ast.Try))
    start = next(i for i, node in enumerate(body) if isinstance(node, ast.While)
                 and 'preflight did not complete' in ast.unparse(node))
    end = next(i for i, node in enumerate(body) if ast.unparse(node) == "broker.send(b'exec-v1')")
    code = compile(ast.Module(body=body[start:end + 1], type_ignores=[]), 'host-preflight', 'exec')
    with contextlib.ExitStack() as stack:
        def pair():
            return tuple(stack.enter_context(s) for s in socket.socketpair(
                socket.AF_UNIX, socket.SOCK_SEQPACKET))

        notification, sender = pair()
        broker, shim = pair()
        proxy, _ = pair()
        broker.setsockopt(socket.SOL_SOCKET, socket.SO_PASSCRED, 1)
        shim.send(b'preflight-v1')
        if mode in ('hangup', 'exit-hangup'):
            sender.close()
        else:
            sender.send(b'N')

        entered = threading.Event()

        request = ns['Notification']()
        request.id = 41
        request.data.arch = 0xc000003e
        request.data.nr = 42
        # A zero-length sockaddr gets a denial without accessing tracee memory.
        def listener_ioctl(fd, operation, pointer):
            if operation.value == ns['RECV']:
                assert not entered.is_set(), 'broker attempted a second notification receive'
                entered.set()
                assert os.read(fd, 1) == b'N'
                if mode == 'withdrawn':
                    # Last task exits after readiness and before RECV dequeues.
                    sender.close()
                    threading.Event().wait()
                C.memmove(pointer, C.byref(request), C.sizeof(request))
            else:
                assert operation.value == ns['SEND']
                assert fd == notification.fileno()
                response = C.cast(pointer, C.POINTER(ns['Response'])).contents
                assert (response.id, response.error, response.flags) == (request.id, -errno.EACCES, 0)
                os.write(fd, b'R')
            return 0

        stack.enter_context(patch.object(ns['LIBC'], 'ioctl', listener_ioctl))

        receipt_r, receipt_w = os.pipe()
        acceptance, writer = os.pipe()
        os.write(writer, b'R')
        os.close(writer)
        process = Mock(pid=1)
        process.poll.return_value = 0 if mode == 'exit-hangup' else None
        context = dict(ns, notification=notification.fileno(), broker=broker, proxy=proxy,
                       end=time.monotonic() + 65, process=process,
                       mutation=None, state_fd=-1, state_prefix=b'', connector=None, port=0,
                       lane_net=None, lane_user=None,
                       identity=[line.split() for line in Path('/proc/self/uid_map').read_text().splitlines()],
                       namespaces={'net': os.readlink('/proc/self/ns/net')}, cfg={'policy_sha': 'fixture'},
                       receipt_fd=receipt_w, acceptance_fd=acceptance, credential_deadline=lambda: None)
        if mode == 'open':
            exec(code, context)
            assert sender.recv(1) == b'R'
            assert shim.recv(32) == b'exec-v1'
        else:
            try:
                exec(code, context)
            except RuntimeError as error:
                assert 'hung up' in str(error), error
            else:
                raise AssertionError('hung-up listener passed preflight')
            assert mode != 'withdrawn' or entered.is_set()
            shim.setblocking(False)
            try:
                released = shim.recv(32)
            except BlockingIOError:
                pass
            else:
                raise AssertionError(f'unexpected exec release: {released!r}')
        os.close(receipt_r)


def shutdown_helper(mode):
    """Run the production supervision loop with real readiness/HUP and a lane
    process, without requiring keyrings, namespaces or a vendor. Extract only
    the loop to leave privileged launch setup out of this shutdown regression.
    The separate interpreter gives even a blocking receive a hard watchdog.
    trace:BUG-2480 | ai:codex
    """
    tree = ast.parse((SOURCE / 'containment/contained_host.py').read_text())
    host = next(node for node in tree.body
                if isinstance(node, ast.FunctionDef) and node.name == 'run_isolated_host')
    loop, = [node for node in ast.walk(host) if isinstance(node, ast.While)
             and ast.unparse(node.test) == 'process.poll() is None']
    code = compile(ast.Module(body=[loop], type_ignores=[]), 'host-shutdown-loop', 'exec')
    notification, peer = socket.socketpair()
    proxy, proxy_peer = socket.socketpair()
    # Keep the wrapper alive briefly after its notification peer closes, as
    # happens when filtered tasks exit before bwrap has finished shutting down.
    child = """import socket,sys,time
s=socket.socket(fileno=int(sys.argv[1]))
s.settimeout(1)
if sys.argv[2]!='hangup':
    s.sendall(b'N')
    assert s.recv(1)==b'R'
else:
    time.sleep(.05)
s.close()
time.sleep(.2)
"""
    process = subprocess.Popen([sys.executable, '-c', child, str(peer.fileno()), mode],
                               pass_fds=(peer.fileno(),))
    peer.close()
    calls = []

    def receive_notification(*args):
        # A seccomp RECV can block on hang-up; a socket recv would merely
        # return EOF and hide the regression. Refuse that call explicitly.
        assert notification.recv(1) == b'N', 'broker received after listener hang-up'
        calls.append(mode)
        notification.sendall(b'R')
        return mode != 'cancelled'

    watch = [proxy, notification]
    context = dict(ns, process=process, notification=notification, proxy=proxy,
                   watch=watch, mutation=None, state_fd=-1, state_prefix=b'', connector=None,
                   port=0, lane_net=None, lane_user=None, oauth_denial_fd=None,
                   credential_deadline=lambda: None,
                   broker_connect_contained=receive_notification)
    start = time.monotonic()
    try:
        exec(code, context)
        assert process.wait(timeout=1) == 0
        assert time.monotonic() - start < 2, 'host missed shutdown deadline'
        assert notification not in watch, 'hung-up listener still watched'
        assert calls == ([] if mode == 'hangup' else [mode]), calls
        print('notification-shutdown-ok')
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=1)
        notification.close()
        proxy.close()
        proxy_peer.close()


def live_helper(fault='none'):
    """Synthetic shared-boundary fixture, never a real grant/vendor claim."""
    import select
    import shutil
    if not shutil.which('bwrap'):
        print('LIVE_UNAVAILABLE: bwrap missing', file=sys.stderr)
        return 77
    precheck = subprocess.run(['/usr/bin/bwrap', '--unshare-all', '--ro-bind', '/', '/',
                               '--proc', '/proc', '--dev', '/dev', '--', '/usr/bin/true'],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5)
    if precheck.returncode:
        print('LIVE_UNAVAILABLE: bwrap namespace prerequisite: ' + precheck.stderr.decode(), file=sys.stderr)
        return 77
    # Seed the disposable launcher's session the same way grant issuance
    # would. The real supervisor receives this ring through process inheritance.
    import ctypes as C
    seed = ns['keyctl'](ns['KEYCTL_JOIN'], C.c_char_p(None))
    if seed < 0:
        print('LIVE_SETUP_FAILED: cannot join fixture keyring, errno=%d' % C.get_errno(), file=sys.stderr)
        return 78
    original = ns['LIBC'].syscall(248, C.c_char_p(b'user'), C.c_char_p(b'aida-grant:synthetic-fixture-only'),
                                  C.c_char_p(b'x'), C.c_size_t(1), C.c_long(seed))
    if original < 0:
        print('LIVE_SETUP_FAILED: cannot seed fixture keyring, errno=%d' % C.get_errno(), file=sys.stderr)
        return 78
    print('live fixture grant seeded', flush=True)
    epoch = str(uuid.uuid4())
    endpoint = '/run/aida-mutation/%s/service' % epoch
    helper_auth, authority = socket.socketpair()
    receipt_r, receipt_w = os.pipe()
    acceptance_r, acceptance_w = os.pipe()
    cancel_r, cancel_w = os.pipe()
    fixture = tempfile.TemporaryDirectory()
    # /tmp is masked inside the lane; no fixture filesystem mount is needed.
    vendor = """import os,socket,json,uuid
print('vendor-exec-ready',flush=True)
endpoint=os.environ['AIDA_STORE_MUTATION_ENDPOINT']
s=socket.socket(socket.AF_UNIX,socket.SOCK_SEQPACKET)
s.settimeout(5)
s.connect(endpoint)
request=dict(version=1,launch_epoch=endpoint.split('/')[-2],request_id=str(uuid.uuid4()),op='session_probe',data=dict(challenge='after-exec'))
os.write(s.fileno(),json.dumps(request).encode())
reply=json.loads(s.recv(65536))
assert reply['result']['challenge']=='after-exec',reply
print('live-store-channel-ok',flush=True)
"""
    if fault == 'revoked':
        # Let the store probe succeed and keep the process alive for revocation.
        vendor = vendor.replace('live-store-channel-ok', 'post-exec-store-probe-ready')
        vendor += '\nimport signal\nsignal.pause()'
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as port_socket:
        port_socket.bind(('127.0.0.1', 0))
        port = port_socket.getsockname()[1]
    cfg = dict(grant='synthetic-fixture-only', ttl=30, port=port, allowed=[], state=fixture.name,
               policy_sha='fixture-policy', preflight=[], nested_userns=False,
               bwrap=['--unshare-all', '--die-with-parent', '--cap-drop', 'ALL', '--new-session',
                      '--ro-bind', '/', '/', '--dev', '/dev', '--proc', '/proc',
                      '--tmpfs', '/tmp', '--tmpfs', '/run'],
               argv=['/usr/bin/python3', '-I', '-S', '-c', vendor],
               mutation=dict(epoch=epoch, specs=[str(uuid.uuid4())], role='implementer',
                             authority_fd=helper_auth.fileno()))
    if fault == 'absent':
        cfg.pop('mutation')
    elif fault == 'wrong_epoch':
        cfg['mutation']['epoch'] = str(uuid.uuid4())
    elif fault == 'empty_grant':
        cfg['grant'] = ''
    lane_source = '\n'.join((SOURCE / name).read_text() for name in
                            ('containment/egress_probe.py', 'containment/contained_lane.py', 'store_mutation/client.py'))
    host_source = lane_source + '\n' + (SOURCE / 'store_mutation/service.py').read_text() + '\n' + (SOURCE / 'containment/contained_host.py').read_text()
    host_source += """
SOURCE = sys.argv[1]
original_require = require
original_ioctl = ioctl
endpoint_refused = False
def require(ok, reason):
    global endpoint_refused
    if not ok and reason == 'store endpoint refused':
        endpoint_refused = True
    original_require(ok, reason)
def ioctl(fd, command, argument):
    global endpoint_refused
    result = original_ioctl(fd, command, argument)
    if endpoint_refused and command == SEND:
        endpoint_refused = False
        if argument.error == -errno.EACCES:
            print('live store endpoint refused with EACCES', file=sys.stderr, flush=True)
    return result
sys.exit(host_exit(lambda: host_contained(json.loads(sys.argv[2]), *map(int, sys.argv[3:]))))
"""
    env = dict(os.environ, AIDA_STORE_MUTATION_ENDPOINT=endpoint)
    process = subprocess.Popen(['/usr/bin/python3', '-I', '-S', '-c', host_source, lane_source,
                                json.dumps(cfg), str(receipt_w), str(acceptance_r), str(cancel_r)],
                               env=env, stdout=subprocess.PIPE,
                               pass_fds=(helper_auth.fileno(), receipt_w, acceptance_r, cancel_r))
    helper_auth.close()
    os.close(receipt_w)
    os.close(acceptance_r)
    os.close(cancel_r)
    receipt = b''
    end = time.monotonic() + 20
    accepted = False
    executed = False
    probed = False
    authorized = False
    revoked = False
    delayed = False
    output = b''
    stdout_open = True
    try:
        while process.poll() is None:
            if time.monotonic() >= end:
                raise RuntimeError('live channel fixture deadline')
            ready, _, _ = select.select([authority] + ([] if accepted else [receipt_r]) +
                                       ([process.stdout] if stdout_open else []), [], [], .05)
            if process.stdout in ready:
                chunk = os.read(process.stdout.fileno(), 8192)
                output += chunk
                stdout_open = bool(chunk)
                executed = b'vendor-exec-ready\n' in output
                probed = b'post-exec-store-probe-ready\n' in output
            if authority in ready:
                if authority.recv(1) != b'?':
                    break
                if fault == 'slow_authority' and executed and not delayed:
                    # Delay a real post-exec check beyond the old 1s timeout,
                    # while remaining well inside the approved 5s I/O bound.
                    assert accepted
                    time.sleep(1.25)
                    delayed = True
                if fault == 'revoked' and probed:
                    assert accepted and executed
                    authority.sendall(b'R')
                    revoked = True
                else:
                    authority.sendall(b'Y')
                    authorized = True
            if receipt_r in ready:
                chunk = os.read(receipt_r, 8192)
                if not chunk:
                    break
                receipt += chunk
                if receipt.endswith(b'\n'):
                    obj = json.loads(receipt)
                    assert obj['mutation_epoch'] == epoch and obj['mutation_ready'], obj
                    os.write(acceptance_w, b'R')
                    accepted = True
        status = process.wait(timeout=3)
        output += process.stdout.read()
        sys.stdout.buffer.write(output)
        sys.stdout.flush()
        if authorized:
            print('live authority checked', flush=True)
        if revoked:
            print('post-exec-revocation-sent', flush=True)
        if fault == 'slow_authority':
            assert delayed, 'fixture never delayed a post-exec authority check'
            print('post-exec-authority-delay-ok', flush=True)
        return status
    finally:
        os.close(cancel_w)
        process.wait(timeout=3)
        authority.close()
        process.stdout.close()
        for fd in (receipt_r, acceptance_w):
            os.close(fd)
        fixture.cleanup()


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--preflight-helper':
        preflight_helper(sys.argv[2])
        sys.exit(0)
    if len(sys.argv) == 3 and sys.argv[1] == '--shutdown-helper':
        assert sys.argv[2] in ('hangup', 'notification', 'cancelled')
        shutdown_helper(sys.argv[2])
        sys.exit(0)
    if len(sys.argv) in (2, 3) and sys.argv[1] == '--live-helper':
        fault = sys.argv[2] if len(sys.argv) == 3 else 'none'
        assert fault in ('none', 'absent', 'wrong_epoch', 'empty_grant', 'revoked', 'slow_authority')
        sys.exit(live_helper(fault))
    unittest.main()
