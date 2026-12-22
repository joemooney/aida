// trace:TASK-HOME-2156 | ai:codex
// trace:TASK-4362 | ai:codex
use super::*;
use crate::gate::review_authority;
use crate::session_start::{creator_shell, creator_shell_pid};
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

const FIXTURE: &str = "LOOP_CREATOR_FIXTURE";

fn ppid() -> u32 {
    unsafe { libc::getppid() as u32 }
}

fn wait_for_parent(ready: impl Fn(u32) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready(ppid()) {
        assert!(Instant::now() < deadline, "process was never reparented");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn fixture(mode: &str) -> Command {
    let mut cmd = Command::new(crate::test_exec::current_test_runner());
    cmd.args([
        "--exact",
        "launch_sequence::creator_tests::task_2156_creator_processes",
        "--nocapture",
    ])
    .env(FIXTURE, mode);
    cmd
}

fn inherit(cmd: &mut Command, fd: i32) {
    unsafe {
        cmd.pre_exec(move || {
            (libc::fcntl(fd, libc::F_SETFD, 0) == 0)
                .then_some(())
                .ok_or_else(io::Error::last_os_error)
        });
    }
}

fn shell_token(pid: Option<u32>, start: Option<&str>) {
    let project = tempfile::tempdir().unwrap();
    let path = crate::leases::lease_path(project.path(), "creator-test");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        toml::to_string(&serde_json::json!({
            "id": "creator-test", "scope": "TASK-1", "slug": "task-1",
            "owner": "fixture", "worktree_path": project.path(), "branch": "task-1",
            "started_at": chrono::Utc::now(), "hostname": crate::hostname(),
            "creator_pid": pid.unwrap(), "creator_pid_start_time": start.unwrap(),
            "creator_pid_ns": review_authority::recorded_pid_ns(pid).unwrap(),
        }))
        .unwrap(),
    )
    .unwrap();
    let sessions = review_authority::author_sessions_at(project.path(), &["TASK-1".into()], None);
    assert_eq!(sessions.len(), 1);
    let tokens: Vec<_> = sessions[0]
        .tokens
        .iter()
        .filter(|token| token.starts_with("shell:"))
        .collect();
    assert_eq!(tokens.len(), 1);
    eprintln!("SHELL {}", tokens[0]);
}

fn launch(mode: &str, mut env: Environment) {
    if mode == "wrong-pipe" {
        let wrong_fd = env.get("WRONG_REPORT_FD").map(Into::into);
        env = env.with_value(KEY.to_str().unwrap(), wrong_fd);
    }
    let mut pipe = (mode != "no-pipe").then(|| unsafe { take_report_pipe(&env) }.unwrap());
    if mode == "dead-loop" {
        let before = ppid();
        assert_eq!(before, unsafe { libc::getpgrp() } as u32);
        assert_eq!(unsafe { libc::kill(before as i32, libc::SIGKILL) }, 0);
        wait_for_parent(|parent| parent != before);
    }
    if mode == "adopt-after" {
        let starter = env.var("LOOP_STARTER").unwrap().parse::<i32>().unwrap();
        let adopter = env.var("LOOP_ADOPTER").unwrap().parse::<u32>().unwrap();
        assert_eq!(
            ProbeSource::system().facts(ppid()).unwrap().ppid,
            starter as u32
        );
        assert_eq!(unsafe { libc::kill(starter, libc::SIGKILL) }, 0);
        let loop_pid = ppid();
        let deadline = Instant::now() + Duration::from_secs(12);
        while ProbeSource::system().facts(loop_pid).unwrap().ppid != adopter {
            assert!(Instant::now() < deadline, "loop was never adopted");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    CHANGE_SECOND_PARENT.set(mode == "changed-parent");
    let (pid, start) = creator_shell();
    assert_eq!(creator_shell_pid(), pid);
    eprintln!(
        "CREATOR {} {} {}",
        ppid(),
        pid.unwrap(),
        start.as_deref().unwrap_or("missing")
    );
    if matches!(
        mode,
        "first"
            | "plain-child"
            | "adopt-after"
            | "adopt-before"
            | "adopt-before-same-session"
            | "changed-starter"
    ) {
        shell_token(pid, start.as_deref());
    }
    if matches!(mode, "first" | "plain-child" | "ordinary") {
        report(pipe.as_mut().unwrap(), "SECOND").unwrap();
    }
}

#[test]
fn task_2156_creator_processes() {
    let env = Environment::capture();
    if let Ok(mode) = env.var(FIXTURE) {
        let starter = env.var("LOOP_STARTER_START").ok().map(|start| {
            let pid = env.var("LOOP_STARTER").unwrap().parse::<u32>().unwrap();
            (pid, start)
        });
        match mode {
            "adopt-before" | "adopt-before-same-session" | "adopt-after" | "changing-starter"
                if env.get(KEY.to_str().unwrap()).is_none() =>
            {
                if mode.starts_with("adopt-before") {
                    let adopter = env.var("LOOP_ADOPTER").unwrap().parse::<u32>().unwrap();
                    wait_for_parent(|parent| parent == adopter);
                    let original_session = env
                        .var("LOOP_STARTER_SESSION")
                        .unwrap()
                        .parse::<i32>()
                        .unwrap();
                    assert_eq!(unsafe { libc::getsid(0) }, original_session);
                    assert_eq!(
                        unsafe { libc::getsid(adopter as i32) } == original_session,
                        mode == "adopt-before-same-session"
                    );
                } else if mode == "adopt-after" {
                    assert_eq!(io::stdin().read_line(&mut String::new()).unwrap(), 0);
                }
                CHANGE_STARTER.set(mode == "changing-starter");
                let mode = if mode == "changing-starter" {
                    "changed-starter"
                } else {
                    mode
                };
                exit(run(starter, |_| fixture(mode)).unwrap());
            }
            "loop" | "missing-starter" | "wrong-start" | "wrong-session" | "wrong-pid"
            | "wrong-reader" | "no-pipe-loop" | "dying-loop" | "changing-loop" => {
                let (wrong_reader, wrong_writer) = io::pipe().unwrap();
                drop(wrong_reader);
                exit(
                    run(starter, |next| {
                        let mut cmd = fixture(match mode {
                            "wrong-reader" => "wrong-pipe",
                            "no-pipe-loop" => "no-pipe",
                            "dying-loop" => "dead-loop",
                            "changing-loop" => "changed-parent",
                            _ if next.is_some() => "second",
                            _ => "first",
                        });
                        cmd.env("WRONG_REPORT_FD", wrong_writer.as_raw_fd().to_string());
                        inherit(&mut cmd, wrong_writer.as_raw_fd());
                        cmd
                    })
                    .unwrap(),
                );
            }
            "plain" | "inherited-mark" | "wrong-mark" => {
                let _mark = (mode == "wrong-mark").then(|| {
                    let (pid, start) = loop_creator_identity(Some(ppid())).unwrap();
                    rustix::fs::memfd_create(
                        mark_name(pid, &format!("{start}0")),
                        rustix::fs::MemfdFlags::CLOEXEC,
                    )
                    .unwrap()
                });
                let (mut reader, writer) = io::pipe().unwrap();
                let mut cmd = fixture("plain-child");
                cmd.env(KEY.to_str().unwrap(), writer.as_raw_fd().to_string());
                inherit(&mut cmd, writer.as_raw_fd());
                let mut child = cmd.spawn().unwrap();
                drop(writer);
                assert!(child.wait().unwrap().success());
                let mut received = String::new();
                reader.read_to_string(&mut received).unwrap();
                assert_eq!(received, "SECOND\n");
            }
            _ => launch(mode, env.clone()),
        }
        return;
    }
    check_creator_processes("");
}

// trace:TASK-4362 | ai:codex
#[test]
fn task_4362_starter_refuses_different_session() {
    check_creator_processes("wrong-session");
}

#[test]
fn task_4362_starter_refuses_mismatched_pid() {
    check_creator_processes("wrong-pid");
}

fn check_creator_processes(control: &str) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(Command::new("python3")
        .args([
            "-c",
            r#"
import ctypes, os, signal, subprocess as sp, sys

exe, test, mark, mode_key, control = sys.argv[1:]
cmd = [exe, '--exact', test, '--nocapture']
def start(pid):
    try:
        with open(f'/proc/{pid}/stat') as stat:
            return 'linux-starttime:' + stat.read().rsplit(')', 1)[1].split()[19]
    except FileNotFoundError:
        return 'missing'

starter = '''
import os, subprocess as sp, sys
mode, *cmd = sys.argv[1:]
with open('/proc/self/stat') as stat:
    ticks = stat.read().rsplit(')', 1)[1].split()[19]
loop = sp.Popen(cmd, stdin=sp.PIPE, env=dict(os.environ, LOOP_STARTER=str(os.getpid()),
    LOOP_STARTER_START='linux-starttime:' + ticks, LOOP_STARTER_SESSION=str(os.getsid(0))))
with open(f'/proc/{loop.pid}/stat') as stat:
    print('LOOP', loop.pid, 'linux-starttime:' + stat.read().rsplit(')', 1)[1].split()[19], flush=True)
loop.stdin.close()
if mode == 'adopt-after': sys.exit(loop.wait(timeout=15))
'''

def check(mode, expected, count=1, *, pipe=False, flags=None, shells=0, code=0):
    env = dict(os.environ, **{mode_key: mode})
    fds = []
    try:
        if pipe:
            reader, writer = os.pipe()
            fds.extend([reader, writer])
            env['AIDA_LAUNCH_SEQUENCE_FD'] = str(writer)
        if flags is not None:
            pid = os.getppid() if mode == 'ordinary' else os.getpid()
            fds.append(os.memfd_create(f'{mark}:{pid}:{start(pid)}', flags))
        inherited = ([writer] if pipe else []) + (fds[-1:] if flags == 0 else [])
        adoption = mode.startswith('adopt-')
        if adoption:
            env['LOOP_ADOPTER'] = str(os.getpid())
        elif mode != 'missing-starter':
            env['LOOP_STARTER'] = str(os.getpid() + (1 if mode == 'wrong-pid' else 0))
            env['LOOP_STARTER_START'] = start(os.getpid()) + ('0' if mode == 'wrong-start' else '')
        else:
            env.pop('LOOP_STARTER_START', None)
        separate_session = mode == 'wrong-session' or (adoption and mode != 'adopt-before-same-session')
        argv = [sys.executable, '-c', starter, mode, *cmd] if adoption else cmd
        p = sp.Popen(argv, env=env, pass_fds=inherited,
                     start_new_session=separate_session, process_group=-1 if separate_session else 0,
                     stdout=sp.PIPE, stderr=sp.PIPE, text=True)
        if pipe:
            os.close(writer)
            fds.remove(writer)
        parent_start = start(p.pid)
        fixture_pid = p.pid
        try:
            out, err = p.communicate(timeout=15)
            assert p.returncode == code, (mode, out, err, p.returncode)
            if adoption:
                [record] = [line.split() for line in out.splitlines() if line.startswith('LOOP ')]
                _, fixture_pid, parent_start = record
                fixture_pid = int(fixture_pid)
                assert os.waitpid(fixture_pid, 0) == (fixture_pid, 0), (mode, out, err)
        finally:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            p.wait(timeout=15)
        if pipe:
            assert os.read(reader, 128) == b'SECOND\n', (mode, out, err)
        records = [line.split() for line in err.splitlines() if line.startswith('CREATOR ')]
        assert len(records) == count, (mode, out, err)
        for _, parent, pid, ticks in records:
            wanted = {'shell': os.getpid(), 'fixture': fixture_pid, 'reaper': int(parent)}[expected]
            if expected == 'reaper':
                assert wanted != p.pid, (mode, err)
            identity = parent_start if wanted == fixture_pid else start(wanted)
            assert identity != 'missing', (mode, wanted, err)
            if shells:
                ns = os.stat('/proc/self/ns/pid').st_ino
                prefix = '' if ns == 4026531836 else f'pidns-{ns}/'
                tokens = [line for line in err.splitlines() if line.startswith('SHELL ')]
                assert tokens == [f'SHELL shell:{wanted}@{prefix}{identity}'] * shells, (mode, err)
            assert (int(pid), ticks) == (wanted, identity), (mode, wanted, identity, err)
        if not shells:
            assert not any(line.startswith('SHELL ') for line in err.splitlines()), (mode, err)
    finally:
        for fd in fds:
            os.close(fd)

failures = []
def launch(mode, *args, **kwargs):
    try:
        check(mode, *args, **kwargs)
    except (AssertionError, sp.TimeoutExpired) as error:
        failures.append((mode, error.args))

if control:
    check(control, 'fixture', 2, shells=1)
    sys.exit(0)

launch('loop', 'shell', 2, shells=1)
launch('missing-starter', 'fixture', 2, shells=1)
launch('wrong-start', 'fixture', 2, shells=1)
# The Python parent holds the exact pipe and the valid mark. Only its image differs.
launch('ordinary', 'shell', pipe=True, flags=os.MFD_CLOEXEC)
launch('plain', 'fixture', shells=1)
launch('inherited-mark', 'fixture', flags=0, shells=1)
launch('wrong-mark', 'fixture', shells=1)
launch('wrong-reader', 'fixture')
launch('dying-loop', 'reaper', code=-signal.SIGKILL)
launch('no-pipe-loop', 'fixture')
launch('changing-loop', 'fixture')
launch('changing-starter', 'fixture', shells=1)
assert ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) == 0
launch('adopt-after', 'fixture', shells=1, code=-signal.SIGKILL)
launch('adopt-before', 'fixture', shells=1)
launch('adopt-before-same-session', 'fixture', shells=1)
assert not failures, failures
"#
        ])
        .arg(crate::test_exec::current_test_runner())
        .arg("launch_sequence::creator_tests::task_2156_creator_processes")
        .arg(MARK)
        .arg(FIXTURE)
        .arg(control)
        .status()
        .unwrap()
        .success());
}

#[test]
fn task_2156_creator_refuses_missing_or_init_grandparent() {
    for parent in [None, Some(1), Some(u32::MAX)] {
        assert_eq!(loop_creator_identity(parent), None);
    }
}

#[test]
fn task_2156_sequence_is_not_a_subreaper() {
    assert!(!include_str!("launch_sequence.rs").contains(concat!("PR_SET_", "CHILD_SUBREAPER")));
}

// trace:TASK-4359 | ai:codex
pub(crate) fn run_checked_fixture(command: impl FnMut(Option<&str>) -> Command) -> ! {
    let (pid, start) = loop_creator_identity(Some(ppid())).unwrap();
    exit(run(Some((pid, &start)), command).unwrap());
}

#[test]
#[rustfmt::skip]
fn task_4359_generated_stop_relay() {
    let env = Environment::capture();
    let mode = env.var(FIXTURE).unwrap_or("");
    let runner = crate::test_exec::current_test_runner();
    let test = std::thread::current().name().unwrap().to_owned();
    let child = |mode| {
        let mut cmd = Command::new(&runner);
        cmd.args(["--exact", &test, "--nocapture"]).env(FIXTURE, mode);
        cmd
    };
    match mode {
        "notice" => crate::status_awaiting::emit_notice_time_line(
            Some(crate::vendors::agy_rotation::RelayClient::parse("codex").unwrap()), env.var("AIDA_HOOK_EVENT").ok()),
        "heartbeat" => crate::hook_activity::handle("codex", Some("fixture".as_ref())),
        "loop" => {
            let (pid, start) = loop_creator_identity(Some(ppid())).unwrap();
            exit(run(Some((pid, &start)), |_| child("managed")).unwrap());
        }
        "" => {
            assert_eq!(child("loop").status().unwrap().into_raw(), 37 << 8);
            let (_reader, writer) = io::pipe().unwrap();
            let mut ordinary = child("ordinary");
            ordinary.env(KEY.to_str().unwrap(), writer.as_raw_fd().to_string());
            inherit(&mut ordinary, writer.as_raw_fd());
            assert!(ordinary.status().unwrap().success(), "ordinary parent with real FIFO");
            assert!(child("no-pipe").env_remove(KEY.to_str().unwrap()).status().unwrap().success());
        }
        _ => {
            let writer = unsafe { take_report_pipe(&env) };
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join(".aida")).unwrap();
            let mut context = writer.as_ref().and_then(|writer| ReportStop::new(writer, root.path()));
            assert_eq!(context.is_some(), mode == "managed", "{mode}: checked Stop context");
            let identity = writer.as_ref().map(|file| format!("{:?}", file_id(file.metadata().unwrap())));
            let mut vendor = Command::new("/usr/bin/python3");
            vendor.env_clear().current_dir(root.path()).env("PATH", ".:/usr/bin:/bin")
                .env("HOME", root.path()).env("RUNNER", &runner).env("TEST", test)
                .env("AIDA_LIB_TEST_REAL_HOMES", env.var("AIDA_LIB_TEST_REAL_HOMES").unwrap())
                .args(["-c", r#"
import json, os, socket, subprocess as sp, sys
from pathlib import Path
sp.run(['git', 'init', '-q'], check=True)
hooks = Path('.codex/hooks')
hooks.mkdir(parents=True)
assert ' "${relay[@]}"' not in sys.argv[2], 'bare Stop relay array expansion under set -u'
for name, body in zip(('aida-capture-prompt.sh', 'aida-activity-heartbeat.sh'), sys.argv[2:4]):
    (hooks / name).write_text(body)
    (hooks / name).chmod(0o700)
stop = [row['hooks'][0]['command'] for row in json.loads(sys.argv[1])['hooks']['Stop']]
def identity(stat): return str((stat.st_dev, stat.st_ino))
assert all(identity(fd.stat()) != sys.argv[4] for fd in Path('/proc/self/fd').iterdir()
           if fd.exists()), 'report writer survived exec'
Path('aida').write_text('''#!/bin/sh
case "$*" in
  'awaiting --notice --client codex') echo relay >> calls; mode=notice ;;
  'awaiting --notice') echo rotation >> calls; exit 0 ;;
  'internal activity-heartbeat codex') mode=heartbeat ;;
  *) exit 91 ;;
esac
LOOP_CREATOR_FIXTURE=$mode exec "$RUNNER" --exact "$TEST" --nocapture
''')
Path('aida').chmod(0o700)
clock = Path('.aida/turn-clock/native.toml')
clock.parent.mkdir(parents=True)
seed = 'last_seen = "2026-12-20T00:00:00Z"\nprompt_count = 7\n'
clock.write_text(seed)
def invoke(command, payload):
    return sp.run(command, shell=True, input=payload, text=True, capture_output=True, check=True, timeout=8).stdout
managed = 'AIDA_REPORT_STOP' in os.environ
assert not invoke(stop[1], '{')
assert not list(Path('.aida').glob('report-stop-*.json')), 'malformed evidence'
payload = dict(session_id='native', transcript_path='transcript')
for index, transcript in enumerate(('quiet', 'worth noting')):
    Path('transcript').write_text(transcript)
    assert bool(invoke(stop[1], json.dumps(payload))) == bool(index), 'reminder'
    calls = Path('calls').read_text().splitlines() if Path('calls').exists() else []
    records = list(Path('.aida').glob('report-stop-*.json'))
    assert (calls, len(records)) == (['relay'] * ((index + 2) if managed else 0), int(managed)), ('single relay and one Stop observation', calls, records)
if managed:
    for size, count in ((140000, 0), (9000, 1)):
        for record in Path('.aida').glob('report-stop-*.json'): record.unlink()
        assert invoke(stop[1], json.dumps(dict(payload, last_assistant_message='x' * size))), 'reminder after a long answer'
        assert len(list(Path('.aida').glob('report-stop-*.json'))) == count, ('long answer', size)
    Path('calls').unlink()
    report_stop = os.environ.pop('AIDA_REPORT_STOP')
    os.environ['AIDA_ROTATION_GENERATION'] = '1'
    reminder = invoke(stop[1], json.dumps(payload))
    assert Path('calls').exists() and Path('calls').read_text().splitlines() == ['rotation'], 'single rotation relay without --client'
    assert 'Verbal-tic detected' in json.loads(reminder)['systemMessage'], 'rotation reminder'
    del os.environ['AIDA_ROTATION_GENERATION']
    os.environ['AIDA_REPORT_STOP'] = report_stop
assert clock.read_text() == seed, 'human turn clock changed'
Path('.aida/sessions').mkdir()
Path('.aida/sessions/fixture.toml').write_text(f'id="fixture"\nscope="TASK-1"\nslug="task-1"\nowner="test"\nbranch="test"\nstarted_at="2026-12-20T00:00:00Z"\nhostname={json.dumps(socket.gethostname())}\nworktree_path={json.dumps(os.getcwd())}\n')
invoke(stop[0], json.dumps(dict(payload, hook_event_name='Stop')))
sys.exit(37 if managed else 0)
"#, include_str!("../../aida-core/templates/codex-hooks.json"),
                    include_str!("../../aida-core/templates/hooks/aida-capture-prompt.sh"),
                    include_str!("../../aida-core/templates/hooks/aida-activity-heartbeat.sh"),
                    identity.as_deref().unwrap_or("")]);
            if let Some(stop) = &mut context {
                stop.project(&mut vendor);
            }
            let status = vendor.status().unwrap();
            assert_eq!(status.into_raw(), if context.is_some() { 37 << 8 } else { 0 });
            if let Some(stop) = context {
                assert!(stop.observe(Some("native"), chrono::Utc::now()).is_some(), "matching Stop observation");
            }
            assert!(crate::events::read_all(root.path()).iter().any(|event| matches!(
                &event.kind, crate::events::EventKind::ActivityHeartbeat { summary, .. } if summary == "Turn finished"
            )));
            exit(status);
        }
    }
}

#[test]
#[rustfmt::skip]
fn task_4359_stop_evidence_matches_launch_session_and_time() {
    use crate::agent_rotation::write_report_stop;
    use chrono::{DateTime, TimeDelta};
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join(".aida")).unwrap();
    let now = DateTime::from_timestamp(1_800_000_000, 123_456_789).unwrap();
    let writer = File::open(root.path()).unwrap();
    let launch = uuid::Uuid::new_v4();
    let (_parent, path) = report_stop_path(root.path(), launch).unwrap();
    let stop = ReportStop { _writer: &writer, launch, before_spawn: now, _parent, path };
    for (row, expected, offset, later, valid) in [
        ("fresh", Some("native"), 0, 0, true),
        ("long session", Some("x".repeat(16_262).as_str()), 0, 0, true),
        ("earlier launch", Some("native"), 0, 0, false),
        ("different", Some("other"), 0, 0, false),
        ("unknown", None, 0, 0, false),
        ("before spawn", Some("native"), -1, 0, false),
        ("expired", Some("native"), 0, 11, false),
        ("future", Some("native"), 1, 0, false),
        ("unsupported", Some("native"), 0, 0, false),
        ("malformed", Some("native"), 0, 0, false),
        ("symlink", Some("native"), 0, 0, false),
    ] {
        let launch = if row == "earlier launch" { uuid::Uuid::new_v4() } else { stop.launch };
        let evidence = ReportStopEvidence { version: if row == "unsupported" { 2 } else { 1 },
            launch, session: expected.filter(|_| row == "long session").unwrap_or("native").into(), received: now + TimeDelta::seconds(offset) };
        write_report_stop(root.path(), &evidence).unwrap();
        let leaf = &stop.path;
        match row {
            "earlier launch" => fs::rename(leaf.with_file_name(format!("report-stop-{launch}.json")), &leaf).unwrap(),
            "malformed" => fs::write(&leaf, "{").unwrap(),
            "symlink" => {
                let target = root.path().join("target");
                fs::rename(&leaf, &target).unwrap();
                std::os::unix::fs::symlink(target, &leaf).unwrap();
            }
            _ => {}
        }
        let observed = stop.observe(expected, now + TimeDelta::seconds(later));
        assert_eq!(observed.is_some(), valid, "{row}");
        fs::remove_file(&leaf).unwrap();
    }
    let leaf = root.path().join(".aida").join(stop.path.file_name().unwrap());
    let unrelated = leaf.with_file_name(format!("report-stop-{}.json", uuid::Uuid::new_v4()));
    fs::write(&leaf, "own evidence").unwrap();
    fs::write(&unrelated, "keep").unwrap();
    drop(stop);
    assert!(!leaf.exists(), "owned evidence survived context drop");
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep");
}
