// trace:TASK-HOME-2156 | ai:codex
use super::*;
use crate::gate::review_authority;
use crate::session_start::{creator_shell, creator_shell_pid};
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

const FIXTURE: &str = "LOOP_CREATOR_FIXTURE";

fn ppid() -> u32 {
    unsafe { libc::getppid() as u32 }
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
        let deadline = Instant::now() + Duration::from_secs(12);
        while ppid() == before {
            assert!(Instant::now() < deadline, "launch was never reparented");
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
    if matches!(mode, "first" | "plain-child") {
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
        match mode {
            "loop" | "wrong-reader" | "no-pipe-loop" | "dying-loop" | "changing-loop" => {
                let (wrong_reader, wrong_writer) = io::pipe().unwrap();
                drop(wrong_reader);
                exit(
                    run(|next| {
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
                    rustix::fs::memfd_create("wrong-loop-mark", rustix::fs::MemfdFlags::CLOEXEC)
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
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(Command::new("python3")
        .args([
            "-c",
            r#"
import os, signal, subprocess as sp, sys

exe, test, mark, mode_key = sys.argv[1:]
cmd = [exe, '--exact', test, '--nocapture']
def start(pid):
    try:
        with open(f'/proc/{pid}/stat') as stat:
            return 'linux-starttime:' + stat.read().rsplit(')', 1)[1].split()[19]
    except FileNotFoundError:
        return 'missing'

def launch(mode, expected, count=1, *, pipe=False, flags=None, shells=0, code=0):
    env = dict(os.environ, **{mode_key: mode})
    fds = []
    try:
        if pipe:
            reader, writer = os.pipe()
            fds.extend([reader, writer])
            env['AIDA_LAUNCH_SEQUENCE_FD'] = str(writer)
        if flags is not None:
            fds.append(os.memfd_create(mark, flags))
        inherited = ([writer] if pipe else []) + (fds[-1:] if flags == 0 else [])
        p = sp.Popen(cmd, env=env, pass_fds=inherited, start_new_session=True,
                     stdout=sp.PIPE, stderr=sp.PIPE, text=True)
        if pipe:
            os.close(writer)
            fds.remove(writer)
        parent_start = start(p.pid)
        try:
            out, err = p.communicate(timeout=15)
            assert p.returncode == code, (mode, out, err, p.returncode)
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
            wanted = {'shell': os.getpid(), 'fixture': p.pid, 'reaper': int(parent)}[expected]
            if expected == 'reaper':
                assert wanted != p.pid, (mode, err)
            identity = parent_start if wanted == p.pid else start(wanted)
            assert identity != 'missing', (mode, wanted, err)
            assert (int(pid), ticks) == (wanted, identity), (mode, wanted, identity, err)
        ns = os.stat('/proc/self/ns/pid').st_ino
        prefix = '' if ns == 4026531836 else f'pidns-{ns}/'
        tokens = [line for line in err.splitlines() if line.startswith('SHELL ')]
        assert tokens == [f'SHELL shell:{wanted}@{prefix}{identity}'] * shells, (mode, err)
    finally:
        for fd in fds:
            os.close(fd)

launch('loop', 'shell', 2, shells=1)
# The Python parent holds the exact pipe and the valid mark. Only its image differs.
launch('ordinary', 'shell', pipe=True, flags=os.MFD_CLOEXEC)
launch('plain', 'fixture', shells=1)
launch('inherited-mark', 'fixture', flags=0, shells=1)
launch('wrong-mark', 'fixture', shells=1)
launch('wrong-reader', 'fixture')
launch('dying-loop', 'reaper', code=-signal.SIGKILL)
launch('no-pipe-loop', 'fixture')
launch('changing-loop', 'fixture')
"#
        ])
        .arg(crate::test_exec::current_test_runner())
        .arg("launch_sequence::creator_tests::task_2156_creator_processes")
        .arg(MARK)
        .arg(FIXTURE)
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
