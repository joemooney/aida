// trace:TASK-HOME-2151 | ai:codex
use crate::agent_rotation::{report_stop_path, ReportStopEvidence, REPORT_STOP_ENV};
use crate::launch::parent::spawn_next;
use aida_core::exec_context::Environment;
use aida_core::process_probe::ProbeSource;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::sync::OnceLock;
// trace:TASK-4359 | ai:codex
static REPORT_WRITER: OnceLock<File> = OnceLock::new();

pub(crate) unsafe fn retain_report_pipe(env: &Environment) {
    if let Some(writer) = unsafe { take_report_pipe(env) } {
        let _ = REPORT_WRITER.set(writer);
    }
}

pub(crate) fn report_stop(root: &std::path::Path) -> Option<ReportStop<'static>> {
    ReportStop::new(REPORT_WRITER.get()?, root)
}

const KEY: &std::ffi::CStr = c"AIDA_LAUNCH_SEQUENCE_FD";
const LIMIT: usize = 200;
pub(crate) const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
fn signal_set(signals: &[libc::c_int]) -> libc::sigset_t {
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}
fn block(set: &libc::sigset_t) -> io::Result<()> {
    match unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, set, std::ptr::null_mut()) } {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}
// trace:TASK-4355 | ai:codex
fn pending(set: &libc::sigset_t, tv_nsec: libc::c_long) -> Option<(libc::c_int, bool)> {
    let mut timeout: libc::timespec = unsafe { std::mem::zeroed() };
    timeout.tv_nsec = tv_nsec;
    // Terminal SIGINT already reaches the child through the process group.
    // kill(2) reports the same origin for a PID and a group, so forwarding a
    // user-sent signal may deliver it to the child twice.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let signal = libc::sigtimedwait(set, &mut info, &timeout);
        let leader_hangup = signal == libc::SIGHUP && libc::getsid(0) == libc::getpid();
        let sent = info.si_code <= 0;
        (signal > 0).then_some((signal, leader_hangup || sent))
    }
}
/// Run in a dedicated single-threaded process, then call exit. The mask stays
/// set until exit. Build fresh commands with inherited stdio and process group.
/// This preserves ignored INT, TERM and HUP. Command resets SIGPIPE for every child.
///
/// The caller supplies the original starter's PID and start time before handoff.
/// When the caller samples its parent at startup, adoption before that sample
/// can still record the adopter as creator of the same session. The mark grants no authority.
// trace:TASK-HOME-2152 | ai:codex
// trace:TASK-4362 | ai:codex
pub(crate) fn run(
    starter: Option<(u32, &str)>,
    mut command: impl FnMut(Option<&str>) -> Command,
) -> io::Result<ExitStatus> {
    let mut mark = starter_mark(starter);
    let mut signals = signal_set(&[]);
    for signal in SIGNALS {
        unsafe {
            let mut action = std::mem::zeroed::<libc::sigaction>();
            if libc::sigaction(signal, std::ptr::null(), &mut action) < 0 {
                return Err(io::Error::last_os_error());
            }
            if action.sa_sigaction != libc::SIG_IGN {
                libc::sigaddset(&mut signals, signal);
            }
        }
    }
    block(&signals)?;
    let mut next = None;
    let mut data = [0; LIMIT + 1];
    let mut last = ExitStatus::from_raw(0);
    loop {
        let successor = next.is_some();
        let cancelled = |signal| {
            if successor {
                last
            } else {
                ExitStatus::from_raw(signal)
            }
        };
        let mut launch = command(next);
        let (mut reader, writer) = match io::pipe() {
            Ok(pipe) => pipe,
            Err(error) if retry_without_mark(&error, &mut mark) => {
                if let Some((signal, _)) = pending(&signals, 0) {
                    return Ok(cancelled(signal));
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK)?;
        let fd = writer.as_raw_fd();
        launch.env(KEY.to_str().expect("ASCII key"), fd.to_string());
        if let Some((signal, _)) = pending(&signals, 0) {
            return Ok(cancelled(signal));
        }
        let mut child = match spawn_next(launch, fd, signals, successor, mark.is_some()) {
            Ok(Some(child)) => child,
            Ok(None) => {
                let warning = "warning: cannot check signals for next launch";
                let _ = writeln!(io::stderr(), "{warning}");
                return Ok(last);
            }
            Err(error) if retry_without_mark(&error, &mut mark) => {
                if let Some((signal, _)) = pending(&signals, 0) {
                    return Ok(cancelled(signal));
                }
                continue;
            }
            Err(error) => {
                if error.raw_os_error() == Some(libc::ECANCELED) {
                    if let Some((signal, _)) = pending(&signals, 0) {
                        return Ok(cancelled(signal));
                    }
                }
                return Err(error);
            }
        };
        drop(writer);
        let mut interrupted = false;
        last = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if let Some((signal, forward)) = pending(&signals, 20_000_000) {
                interrupted = true;
                // This unreaped child's PID cannot have been recycled.
                if forward {
                    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
                }
            }
        };
        next = match reader.read(&mut data) {
            Ok(0) => return Ok(last),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(last),
            Ok(n) if n <= LIMIT && data[n - 1] == b'\n' && valid(&data[..n - 1]) => {
                std::str::from_utf8(&data[..n - 1]).ok()
            }
            _ => {
                let _ = writeln!(io::stderr(), "warning: invalid next-launch report");
                return Ok(last);
            }
        };
        if interrupted {
            return Ok(last);
        }
        if let Some(id) = next.filter(|_| last.signal().is_some()) {
            let warning = format!("warning: the launch ended by a signal; {id} was not started");
            let _ = writeln!(io::stderr(), "{warning}");
            return Ok(last);
        }
    }
}
fn valid(id: &[u8]) -> bool {
    let allowed = |b: &u8| b.is_ascii_alphanumeric() || *b == b'-';
    !id.is_empty() && id.iter().all(allowed)
}
// SAFETY: call once at startup, with an unowned FD and no concurrent environment access.
pub(crate) unsafe fn take_report_pipe(env: &Environment) -> Option<File> {
    let unset = unsafe { libc::unsetenv(KEY.as_ptr()) } == 0;
    let raw = env.var(KEY.to_str().ok()?).ok()?.parse::<i32>().ok()?;
    (unset && raw >= 3).then_some(())?;
    use rustix::fs::{fcntl_getfl, fstat, FileType, OFlags};
    // SAFETY: fcntl checks that the raw descriptor is live before we borrow it.
    unsafe {
        (libc::fcntl(raw, libc::F_GETFD) >= 0).then_some(())?;
        let fd = BorrowedFd::borrow_raw(raw);
        let stat = fstat(fd).ok()?;
        if (fcntl_getfl(fd).ok()? & OFlags::ACCMODE) != OFlags::WRONLY
            || FileType::from_raw_mode(stat.st_mode) != FileType::Fifo
        {
            return None;
        }
        (libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) == 0).then_some(())?;
        let _ = REPORT_PIPE.set((stat.st_dev, stat.st_ino));
        Some(File::from_raw_fd(raw))
    }
}

// trace:TASK-HOME-2156 | ai:codex
const MARK: &str = "aida-launch-loop";
static REPORT_PIPE: OnceLock<(u64, u64)> = OnceLock::new();

fn mark_name(pid: u32, start: &str) -> String {
    format!("{MARK}:{pid}:{start}")
}

fn starter_mark(starter: Option<(u32, &str)>) -> Option<OwnedFd> {
    let starter = starter?;
    let parent = unsafe { libc::getppid() };
    let (pid, start) = loop_creator_identity(Some(parent as u32))?;
    (starter == (pid, start.as_str())).then_some(())?;
    let session = unsafe { libc::getsid(parent) };
    (session >= 0 && session == unsafe { libc::getsid(0) }).then_some(())?;
    let observed = unsafe { libc::getppid() };
    #[cfg(test)]
    let observed = if CHANGE_STARTER.get() { 1 } else { observed };
    (observed == parent).then_some(())?;
    rustix::fs::memfd_create(mark_name(pid, &start), rustix::fs::MemfdFlags::CLOEXEC).ok()
}

fn retry_without_mark(error: &io::Error, mark: &mut Option<OwnedFd>) -> bool {
    matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) && mark.take().is_some()
}

pub(crate) fn has_report_pipe() -> bool {
    REPORT_PIPE.get().is_some()
}

fn file_id(metadata: std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

// trace:TASK-4359 | ai:codex
pub(crate) struct ReportStop<'a> {
    _writer: &'a File,
    launch: uuid::Uuid,
    before_spawn: chrono::DateTime<chrono::Utc>,
    _parent: File,
    path: std::path::PathBuf,
}

impl<'a> ReportStop<'a> {
    fn new(writer: &'a File, root: &std::path::Path) -> Option<Self> {
        (REPORT_PIPE.get() == Some(&file_id(writer.metadata().ok()?))).then_some(())?;
        loop_creator()?;
        let launch = uuid::Uuid::new_v4();
        let (_parent, path) = report_stop_path(root, launch)?;
        Some(Self {
            _writer: writer,
            _parent,
            path,
            launch,
            before_spawn: chrono::Utc::now(),
        })
    }

    pub(crate) fn project(&mut self, vendor: &mut Command) {
        vendor.env(REPORT_STOP_ENV, self.launch.to_string());
        self.before_spawn = chrono::Utc::now();
    }

    pub(crate) fn parent(&self) -> &File {
        &self._parent
    }

    pub(crate) fn observe(
        &self,
        expected: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Option<ReportStopEvidence> {
        let expected = expected.filter(|id| !id.trim().is_empty())?;
        let evidence: ReportStopEvidence = crate::native_publication::read_json(&self.path).ok()?;
        (evidence.version == 1
            && evidence.launch == self.launch
            && evidence.session == expected
            && evidence.received >= self.before_spawn
            && evidence.received <= now
            && now - evidence.received <= chrono::TimeDelta::seconds(10))
        .then_some(evidence)
    }
}

impl Drop for ReportStop<'_> {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            if err.kind() != ErrorKind::NotFound {
                eprintln!("warning: failed to remove report Stop evidence: {err}");
            }
        }
    }
}

fn descriptor_flags(proc: &std::path::Path, fd: &std::ffi::OsStr) -> Option<i32> {
    let info = std::fs::read_to_string(proc.join("fdinfo").join(fd)).ok()?;
    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"))?;
    i32::from_str_radix(flags.trim(), 8).ok()
}

fn loop_has_descriptors(proc: &std::path::Path, pipe: (u64, u64), mark_name: &str) -> Option<()> {
    let mark_path = format!("/memfd:{mark_name} (deleted)");
    let (mut reader, mut mark) = (false, false);
    for entry in std::fs::read_dir(proc.join("fd")).ok()?.flatten() {
        if !reader && std::fs::metadata(entry.path()).ok().map(file_id) == Some(pipe) {
            reader = descriptor_flags(proc, &entry.file_name())
                .is_some_and(|flags| flags & (libc::O_ACCMODE | libc::O_PATH) == libc::O_RDONLY);
        }
        if !mark
            && std::fs::read_link(entry.path())
                .is_ok_and(|link| link.as_os_str() == mark_path.as_str())
        {
            mark = descriptor_flags(proc, &entry.file_name())
                .is_some_and(|flags| flags & libc::O_CLOEXEC != 0);
        }
        if reader && mark {
            return Some(());
        }
    }
    None
}

fn loop_creator_identity(parent: Option<u32>) -> Option<(u32, String)> {
    let pid = parent.filter(|&pid| pid > 1)?;
    let identity = ProbeSource::system().capture(pid).ok()?;
    Some((pid, identity.legacy_ticks_start()?))
}

#[cfg(test)]
thread_local! {
    static CHANGE_SECOND_PARENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CHANGE_STARTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Credit the parent's parent only if its live identity matches the starter mark.
// A session can supply descriptors, but this can only report our parent's parent,
// which it could already record by launching AIDA in our parent's place.
// The real loop only parents launches it starts itself and must never become a child subreaper.
pub(crate) fn loop_creator() -> Option<(u32, String)> {
    let pipe = *REPORT_PIPE.get()?;
    let parent = unsafe { libc::getppid() } as u32;
    (parent > 1).then_some(())?;
    let probe = ProbeSource::system();
    let first = probe.facts(parent).ok()?;
    let proc = std::path::PathBuf::from(format!("/proc/{parent}"));
    let parent_exe = File::open(proc.join("exe")).ok()?.metadata().ok()?;
    let own_exe = File::open("/proc/self/exe").ok()?.metadata().ok()?;
    (file_id(parent_exe) == file_id(own_exe)).then_some(())?;
    let creator = loop_creator_identity(Some(first.ppid))?;
    loop_has_descriptors(&proc, pipe, &mark_name(creator.0, &creator.1))?;
    let verified = aida_core::proc_identity::ProcIdentity::capture(creator.0).ok()?;
    (verified.legacy_ticks_start() == creator.1).then_some(())?;
    let second = probe.facts(parent).ok()?;
    let second_parent = second.ppid;
    #[cfg(test)]
    let second_parent = if CHANGE_SECOND_PARENT.get() {
        1
    } else {
        second_parent
    };
    (second.identity == first.identity
        && second_parent == creator.0
        && unsafe { libc::getppid() } as u32 == parent)
        .then_some(creator)
}

#[cfg(test)]
#[path = "launch_sequence_creator_tests.rs"]
pub(crate) mod creator_tests;
pub(crate) fn report(pipe: &mut File, id: &str) -> io::Result<()> {
    if id.len() >= LIMIT || !valid(id.as_bytes()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Any write-generated SIGPIPE is thread-directed and expires with the writer.
    std::thread::scope(|scope| {
        let writer = std::thread::Builder::new().spawn_scoped(scope, || {
            block(&signal_set(&[libc::SIGPIPE]))?;
            let line = format!("{id}\n");
            let complete = pipe.write(line.as_bytes())? == line.len();
            complete.then_some(()).ok_or(ErrorKind::WriteZero.into())
        })?;
        writer.join().expect("report writer")
    })
}
pub(crate) fn exit(status: ExitStatus) -> ! {
    if let Some(signal) = status.signal() {
        unsafe {
            match signal {
                #[cfg(target_os = "linux")]
                32 | 33 => {
                    let mask_bytes = (libc::SIGRTMAX() as usize).div_ceil(64) * 8;
                    if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                        // A zeroed kernel action encodes SIG_DFL with no flags,
                        // restorer or mask.
                        let action = [0_u64; 8];
                        libc::syscall(
                            libc::SYS_rt_sigaction,
                            signal,
                            action.as_ptr(),
                            std::ptr::null_mut::<libc::c_void>(),
                            mask_bytes,
                        );
                    }
                    // glibc filters these signals out of pthread_sigmask.
                    const WORD_BITS: usize = libc::c_ulong::BITS as usize;
                    let mut mask = [0 as libc::c_ulong; 128 / WORD_BITS];
                    let bit = (signal - 1) as usize;
                    mask[bit / WORD_BITS] = 1 << (bit % WORD_BITS);
                    libc::syscall(
                        libc::SYS_rt_sigprocmask,
                        libc::SIG_UNBLOCK,
                        mask.as_ptr(),
                        std::ptr::null_mut::<libc::c_void>(),
                        mask_bytes,
                    );
                }
                _ => {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::pthread_sigmask(
                        libc::SIG_UNBLOCK,
                        &signal_set(&[signal]),
                        std::ptr::null_mut(),
                    );
                }
            }
            // glibc's raise refuses its reserved signals 32 and 33. trace:TASK-4355 | ai:codex
            #[cfg(target_os = "linux")]
            libc::syscall(
                libc::SYS_tgkill,
                libc::getpid(),
                libc::syscall(libc::SYS_gettid),
                signal,
            );
            #[cfg(not(target_os = "linux"))]
            libc::raise(signal);
        }
        std::process::exit(128 + signal);
    }
    std::process::exit(status.code().expect("terminated child"))
}
#[cfg(test)]
#[cfg(target_os = "linux")]
#[test]
fn task_home_2151_sequence() {
    let env = Environment::capture();
    if let Ok(script) = env.var("SEQUENCE_FIXTURE") {
        if script == "report" {
            // The exact-test subprocess has no concurrent environment access.
            let mut pipe = unsafe { take_report_pipe(&env) }.unwrap();
            let mut grandchild = Command::new("bash");
            grandchild.args(["-c", "test ! -e /proc/self/fd/\"$1\"", "fixture"]);
            grandchild.arg(pipe.as_raw_fd().to_string());
            assert!(Environment::capture().get(KEY.to_str().unwrap()).is_none());
            assert!(grandchild.status().unwrap().success());
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            let error = report(&mut pipe, "NEXT").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            return;
        }
        extern "C" fn caught(_: libc::c_int) {}
        let injection = env.var("SEQUENCE_INTERRUPT").ok();
        let injection = injection.as_deref().map(|value| {
            let (phase, signal) = value.split_once(':').unwrap();
            (phase, signal.parse::<libc::c_int>().unwrap())
        });
        if let Some(("child", signal)) = injection {
            assert_ne!(
                unsafe { libc::signal(signal, caught as *const () as libc::sighandler_t) },
                libc::SIG_ERR
            );
        }
        if let Some(("blocked", signal)) = injection {
            crate::launch::parent::mask_reserved_sequence_fixture(libc::SIG_BLOCK, signal).unwrap();
        }
        let mut starter = None;
        let mut held = Vec::new();
        if let Ok(free) = env.var("SEQUENCE_FREE_FDS") {
            let parent = unsafe { libc::getppid() };
            assert_eq!(unsafe { libc::getsid(parent) }, unsafe { libc::getsid(0) });
            starter = Some(loop_creator_identity(Some(parent as u32)).unwrap());
            loop {
                match File::open("/dev/null") {
                    Ok(file) => held.push(file),
                    Err(error) => {
                        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                        break;
                    }
                }
            }
            held.truncate(held.len() - free.parse::<usize>().unwrap());
        }
        let starter = starter.as_ref().map(|(pid, start)| (*pid, start.as_str()));
        let status = run(starter, |id| {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", script, "fixture", id.unwrap_or("")]);
            if let Some((phase, signal)) = injection {
                if phase == "blocked" {
                    crate::launch::parent::unblock_reserved_sequence_fixture(&mut cmd, signal);
                } else if phase == "status" && id.is_some() {
                    crate::launch::parent::limit_sequence_fixture(&mut cmd, signal);
                } else if (phase == "first") == id.is_none() {
                    crate::launch::parent::interrupt_sequence_fixture(
                        &mut cmd,
                        signal,
                        phase == "child",
                    );
                }
            }
            cmd
        });
        exit(status.unwrap());
    }
    // Cargo/Nextest can leave glibc-reserved signals ignored across posix_spawn.
    // This driver needs default actions so its self-signaling children really die.
    // trace:TASK-4355 BUG-2926 | ai:claude
    let mut driver = Command::new("python3");
    crate::launch::parent::restore_reserved_sequence_fixture(&mut driver);
    assert!(driver.args(["-c", r#"
import fcntl, os, pty, resource, select, shlex, signal as s, subprocess as sp, sys, tempfile, termios
cmd = [sys.argv[1], '--exact', sys.argv[2], '--nocapture']
signals = [s.SIGINT, s.SIGTERM, s.SIGHUP]
guard = 20 # Seconds for each wait of one launch, only against a hang. trace:TASK-4355 | ai:claude
def launch(script, expected, sig=None, warnings=0, *, interrupt='', limit=None, inherited=(), ignored=None, pid_only=False, skipped=None, free=None):
    master_fd, slave = pty.openpty()
    master = os.fdopen(master_fd, "wb", buffering=0)
    def setup():
        if sig: fcntl.ioctl(slave, termios.TIOCSCTTY)
        if limit: resource.setrlimit(resource.RLIMIT_NOFILE, (limit, limit))
        for signum in signals: s.signal(signum, s.SIG_DFL)
        if ignored is not None:
            s.signal(ignored, s.SIG_IGN)
            s.pthread_sigmask(s.SIG_UNBLOCK, [ignored])
        s.pthread_sigmask(s.SIG_BLOCK, [signum for signum in signals if signum != ignored])
    env = dict(os.environ, SEQUENCE_FIXTURE=script, SEQUENCE_MARKER=marker)
    if interrupt: env['SEQUENCE_INTERRUPT'] = interrupt
    if free is not None: env['SEQUENCE_FREE_FDS'] = str(free)
    p = sp.Popen(cmd, env=env, stdin=slave, pass_fds=inherited,
                 stdout=sp.PIPE, stderr=sp.PIPE, preexec_fn=setup,
                 start_new_session=free is None, process_group=-1 if free is None else 0)
    os.close(slave)
    try:
        if sig:
            assert select.select([p.stderr], [], [], guard)[0] and os.read(p.stderr.fileno(), 128) == b'READY\n'
            if sig == -s.SIGINT: master.write(b'\x03')
            elif sig == -s.SIGHUP: master.close()
            elif pid_only or sig == s.SIGTERM: p.send_signal(sig)
            else: os.killpg(p.pid, sig)
        out, err = p.communicate(timeout=guard)
        assert not os.path.exists(marker), ('cancelled launch ran', interrupt)
        assert p.returncode == expected and err.count(b'invalid next-launch report') == warnings, (sig, out, err, p.returncode)
        skip_warnings = [line for line in err.splitlines() if b'the launch ended by a signal' in line]
        assert skip_warnings == ([] if skipped is None else [
            f'warning: the launch ended by a signal; {skipped} was not started'.encode()
        ]), err
        if script.startswith('kill -KILL "$PPID";'): assert b'test result: ok' in out
        if free == 3:
            assert b'START\n' not in out and b'code: 24' in err, (out, err)
        elif script.startswith('echo START;'): assert out.count(b'START\n') == 1
    finally:
        master.close()
        try:
            os.killpg(p.pid, s.SIGKILL)
        except ProcessLookupError:
            pass
        p.wait(timeout=guard)
marker_dir = tempfile.TemporaryDirectory()
marker = os.path.join(marker_dir.name, 'executed')
for code in [0, 1, 130]: launch(f'echo START; exit {code}', code)
launch('echo START; kill -TERM $$', -s.SIGTERM)
fd = '>&"$AIDA_LAUNCH_SEQUENCE_FD"'
launch(f'case "$1" in "") echo A {fd};; A) echo B {fd};; B) exit 42;; *) exit 3;; esac', 42)
for bad in ['A\nB', 'A B', 'A'*200, '../A']: launch(f"echo '{bad}' {fd}", 0, warnings=1)
# Bash runs traps promptly during its wait builtin, even for a PID-only signal.
for sig in [*signals, -s.SIGINT, -s.SIGHUP]:
    launch("[[ -z $1 ]] || exit 3; late() { trap '' INT TERM HUP; sleep .1; echo NEXT " + fd + "; exit 17; }; trap late INT TERM HUP; echo READY >&2; sleep 1 </dev/null >/dev/null 2>&1 & wait", 17, sig)
launch('sleep 60 >/dev/null 2>&1 & exit 0', 0) # Longer than the guard: run must not wait for it.
launch('kill -KILL "$PPID"; sleep .1; exec env SEQUENCE_FIXTURE=report ' + shlex.join(cmd), -s.SIGKILL)
launch('kill -KILL $$', -s.SIGKILL)
launch(f'kill -{int(s.SIGRTMIN)} $$', -s.SIGRTMIN)
touch = 'touch "$SEQUENCE_MARKER"'
for sig in signals:
    launch(f'if [[ -z $1 ]]; then echo B {fd}; exit 17; fi; {touch}', 17, interrupt=f'next:{int(sig)}')
    launch(touch, -sig, interrupt=f'first:{int(sig)}')
launch('exit 42', 42, limit=128)
launch(f'if [[ -z $1 ]]; then echo B {fd}; exit 17; fi; exit 42', 42, limit=128)
with open('/dev/null', 'rb') as source:
    os.dup2(source.fileno(), 198)
    launch('test /proc/self/fd/198 -ef /dev/null', 0, inherited=(198,))
    os.close(198)
failures = []
def regression(name, *args, **kwargs):
    try:
        launch(*args, **kwargs)
    except (AssertionError, sp.TimeoutExpired) as error:
        failures.append((name, error.args))
        if os.path.exists(marker): os.unlink(marker)
for sig in signals:
    regression(f'inherited ignored {sig.name}', f"""
case "$1" in
    "") kill -{int(sig)} $$ && kill -{int(sig)} "$PPID" && echo B {fd}; exit 17;;
    B) exit 42;;
    *) exit 3;;
esac
""", 42, ignored=sig)
regression('four free descriptors', 'echo START; exit 42', 42, limit=128, free=4)
regression('four free descriptors with successor', f'if [[ -z $1 ]]; then echo B {fd}; exit 17; fi; exit 42', 42, limit=128, free=4)
# The child may open /proc/PID/status only without the mark (126), or not at all (125).
for nofile, code in ((126, 42), (125, 17)):
    regression(f'status limit {nofile}', f'if [[ -z $1 ]]; then echo B {fd}; exit 17; fi; exit 42', code, limit=128, free=5, interrupt=f'status:{nofile}')
regression('three free descriptors', 'echo START; exit 42', 101, limit=128, free=3)
for sig in (s.SIGINT, s.SIGTERM):
    regression(f'caught {sig.name}', f'if [[ -z $1 ]]; then echo B {fd}; exit 17; fi; {touch}',
               -sig, interrupt=f'child:{int(sig)}')
for sig in (32, 33):
    die = f"""exec python3 -c 'import os; os.kill(os.getpid(), {sig})'"""
    regression(f'Linux signal {sig}', die, -sig)
    regression(f'blocked Linux signal {sig}', die, -sig, interrupt=f'blocked:{sig}')
regression('PID-only SIGINT', f"""
if [[ -n $1 ]]; then {touch}; exit 3; fi
trap 'echo B {fd}; exit 17' INT
echo READY >&2
while :; do sleep 1 </dev/null >/dev/null 2>&1 & wait; done
""", 17, s.SIGINT, pid_only=True)
count_int = """
import signal, sys
ctrl_c = [signal.SIGINT]
signal.pthread_sigmask(signal.SIG_BLOCK, ctrl_c)
print('READY', file=sys.stderr, flush=True)
first = signal.sigtimedwait(ctrl_c, GUARD)
assert first and first.si_code > 0, first # From the terminal, not from kill.
assert signal.sigtimedwait(ctrl_c, .5) is None
""".replace('GUARD', str(guard))
regression('one terminal Ctrl-C', 'exec python3 -c ' + shlex.quote(count_int), 0, -s.SIGINT)
for sig in (s.SIGKILL, s.SIGTERM):
    regression(f'report then {sig.name}',
               f'if [[ -z $1 ]]; then echo B {fd}; kill -{int(sig)} $$; fi; {touch}',
               -sig, skipped='B')
assert not failures, failures
"#]).arg(crate::test_exec::current_test_runner()).arg("launch_sequence::task_home_2151_sequence").status().unwrap().success());
}
