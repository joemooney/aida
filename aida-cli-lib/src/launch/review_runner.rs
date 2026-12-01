// trace:STORY-3120 | ai:claude
//! The one hardened spawn path for `aida review prepare --run-review` runners.
//! Every runner (claude, codex, agy, `AIDA_REVIEW_RUNNER_CMD`) starts in a fresh empty
//! directory with a cleared environment, reads the prompt on stdin, and is killed
//! with its process group at the deadline or when its output exceeds the caps.

use super::review_codex_auth::{self, TOKEN_ENV};
use super::review_tuning::{ReviewTuning, BASE_EFFORTS};
use crate::vendors::review_runner::{
    AuthRequired, ConfinedAuth, ReviewVendor, CODEX_SIGN_IN_PROBE,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The runner was killed at its deadline; typed so callers never match text.
// trace:STORY-3202 | ai:claude
#[derive(Debug)]
pub(crate) struct DeadlineExceeded(pub u64);

impl std::fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "review runner exceeded its {}s deadline", self.0)
    }
}

impl std::error::Error for DeadlineExceeded {}

pub(crate) const STDOUT_CAP: usize = 4 << 20;
pub(crate) const STDERR_CAP: usize = 64 << 10;
const RUNNER_CMD: &str = "AIDA_REVIEW_RUNNER_CMD";
const BASE_ENV: [&str; 4] = ["PATH", "HOME", "LANG", "TERM"];
/// The network route only: a proxied or sandboxed seat reaches its vendor API
/// solely through these, and without them claude retries until the deadline.
/// Matched in either case, as curl and the vendor CLIs read both.
// trace:BUG-2775 | ai:claude
const PROXY_ENV: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "ALL_PROXY"];
/// What a confined runner sees of the host, read-only; absent paths are
/// skipped. Not all of `/etc`: only TLS roots and name resolution.
// trace:BUG-2783 | ai:claude
pub(crate) const CONFINED_SYSTEM: [&str; 11] = [
    "/usr",
    "/bin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
];
/// A confined runner's empty working directory.
const CONFINED_CWD: &str = "/review";
/// How much of a failed runner's stderr its error quotes.
const STDERR_TAIL: usize = 600;
/// How long the pipe threads may outlive the killed group before the run fails.
const JOIN_GRACE: Duration = Duration::from_secs(5);
/// How often the sandbox check polls its probe. trace:TASK-3670 | ai:claude
const POLL: Duration = Duration::from_millis(20);
/// One runner invocation. `parent_env` is the operator's environment: the only
/// source of `AIDA_REVIEW_RUNNER_CMD` and of every variable the runner sees.
pub(crate) struct RunnerCall<'a> {
    pub agent: Option<&'static ReviewVendor>,
    pub checkout: &'a Path,
    pub parent_env: &'a [(OsString, OsString)],
    pub pass: &'a str,
    pub deadline: Duration,
    pub stdout_cap: usize,
    pub stderr_cap: usize,
    /// Model and effort, already validated by `review_tuning::resolve`.
    pub tuning: ReviewTuning,
}

impl RunnerCall<'_> {
    pub(crate) fn var(&self, key: &str) -> Option<&OsStr> {
        let found = self
            .parent_env
            .iter()
            .find(|(k, v)| k == key && !v.is_empty());
        found.map(|(_, v)| v.as_os_str())
    }

    /// Whether `AIDA_REVIEW_RUNNER_CMD` replaces the vendor.
    // trace:BUG-2775 | ai:claude
    pub(crate) fn runner_cmd_set(&self) -> bool {
        self.var(RUNNER_CMD).is_some()
    }

    /// Who runs this pass, for error messages: the vendor or the custom command.
    pub(crate) fn label(&self) -> &'static str {
        self.vendor().map_or(RUNNER_CMD, |agent| agent.program)
    }

    /// The vendor whose argv and auth apply: none for `AIDA_REVIEW_RUNNER_CMD`.
    pub(crate) fn vendor(&self) -> Option<&'static ReviewVendor> {
        self.agent.filter(|_| self.var(RUNNER_CMD).is_none())
    }

    /// Whether this pass may publish a PR comment: no-read, and no readable
    /// token either (a confined vendor still reads its own auth file).
    // trace:BUG-2783 | ai:claude
    pub(crate) fn may_post(&self) -> bool {
        self.vendor()
            .is_some_and(|agent| agent.no_read && agent.post_allowed)
    }

    /// `agent`'s binary on the operator's PATH, as `run` would resolve it.
    pub(crate) fn on_path(&self, agent: &ReviewVendor) -> Option<PathBuf> {
        self.find_on_path(agent.program)
    }

    fn find_on_path(&self, program: &str) -> Option<PathBuf> {
        std::env::split_paths(self.var("PATH").unwrap_or_default())
            .map(|dir| dir.join(program))
            .find(|p| p.is_absolute() && p.is_file())
    }

    // trace:STORY-3120 | ai:codex
    pub(super) fn auth_source(&self, auth: &ConfinedAuth) -> Result<PathBuf> {
        let label = self.label();
        let home = aida_core::home::home_in(&|key| self.var(key).map(PathBuf::from))
            .filter(|h| h.is_absolute() && h.parent().is_some())
            .context("the confined review runner needs an absolute HOME")?;
        let source = auth
            .dir_env
            .and_then(|key| self.var(key))
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(auth.dir));
        ensure!(
            source.is_absolute()
                && !source
                    .components()
                    .any(|c| c == std::path::Component::ParentDir),
            "the confined {label} review runner needs an absolute {} directory without `..`",
            auth.dir_env.unwrap_or(auth.dir)
        );
        let checkout = self.checkout.canonicalize()?;
        for path in std::iter::once(source.clone()).chain(auth.files.iter().map(|f| source.join(f)))
        {
            ensure!(!resolved(&path).starts_with(&checkout),
                "the review runner auth source lies inside the checkout under review; it must be outside the repository");
        }
        Ok(source)
    }

    /// The bubblewrap command that runs `program` with an empty tmpfs HOME
    /// holding only the vendor's own auth files, an empty cwd, the network,
    /// and `CONFINED_SYSTEM`: no repo, no dotfiles, no other files under
    /// /home. Refused (fail closed) when bwrap is not on PATH.
    // trace:BUG-2783 | ai:claude
    fn confined(
        &self,
        auth: Option<&ConfinedAuth>,
        program: &Path,
        executable: &Path,
        config_override: Option<&Path>,
    ) -> Result<Command> {
        let label = self.label();
        let bwrap = self.find_on_path("bwrap").with_context(|| {
            format!(
                "bubblewrap (bwrap) not found on PATH: the {label} review runner runs only \
                 inside it so that it cannot read your files; install bubblewrap, or \
                 review with claude"
            )
        })?;
        let checkout = self.checkout.canonicalize()?;
        let inside = bwrap.canonicalize()?.starts_with(&checkout);
        ensure!(!inside, "bwrap must live outside the checkout");
        // The operator's home from the captured environment, via the shared
        // resolver. trace:BUG-2783 | ai:claude
        let home = aida_core::home::home_in(&|key| self.var(key).map(PathBuf::from))
            .filter(|h| h.is_absolute() && h.parent().is_some())
            .with_context(|| {
                format!("the confined {label} review runner needs an absolute HOME")
            })?;
        let mut cmd = Command::new(bwrap);
        cmd.args(["--die-with-parent", "--unshare-all"]);
        cmd.arg(if auth.is_some() {
            "--share-net"
        } else {
            "--unshare-net"
        });
        for path in CONFINED_SYSTEM {
            cmd.args(["--ro-bind-try", path, path]);
        }
        cmd.args([
            "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs",
        ])
        .arg(&home)
        .args(["--dir", CONFINED_CWD, "--chdir", CONFINED_CWD]);
        if let Some(auth) = auth {
            // The auth source is the operator's own vendor config ($CODEX_HOME or
            // ~/<dir>), never a repo-controlled path: a checkout-resident one
            // (directly, or through a symlinked file) is refused, so the change
            // under review cannot supply the vendor's config.toml.
            // trace:BUG-2783 | ai:claude
            let source = self.auth_source(auth)?;
            let target = home.join(auth.dir);
            for file in auth.files {
                if let Some(config) = config_override {
                    if *file == "config.toml" {
                        cmd.arg("--ro-bind").arg(config).arg(target.join(file));
                    }
                    continue;
                }
                cmd.arg("--ro-bind-try")
                    .arg(source.join(file))
                    .arg(target.join(file));
            }
            if let Some(key) = auth.dir_env {
                cmd.args(["--setenv", key]).arg(&target);
            }
        }
        cmd.arg("--ro-bind")
            .args([program, executable])
            .arg("--")
            .arg(executable);
        Ok(cmd)
    }

    /// Refuse a signed-out codex before the review starts, within `limit`: a
    /// signed-out `codex exec` retries silently until the run deadline. Other
    /// vendors and `AIDA_REVIEW_RUNNER_CMD` pass; so does a codex given
    /// `OPENAI_API_KEY`, which `codex login status` does not count, and an
    /// inconclusive check, which only warns.
    // trace:TASK-3955 | ai:claude
    pub(crate) fn sign_in_check(&self, limit: Duration) -> Result<()> {
        let codex = self
            .vendor()
            .is_some_and(|v| v.program == CODEX_SIGN_IN_PROBE.program);
        if !codex {
            return Ok(());
        }
        if review_codex_auth::prepare(self)?.is_some() || self.var("OPENAI_API_KEY").is_some() {
            return Ok(());
        }
        let probe = RunnerCall {
            agent: Some(&CODEX_SIGN_IN_PROBE),
            pass: "sign-in check",
            deadline: limit,
            stdout_cap: STDERR_CAP,
            tuning: ReviewTuning::default(),
            ..*self
        };
        match probe.run("") {
            Ok(_) => Ok(()),
            Err(e) if e.downcast_ref::<AuthRequired>().is_some() => {
                bail!("codex is not signed in: run `codex login`, then retry the review")
            }
            Err(e) if e.downcast_ref::<DeadlineExceeded>().is_some() => bail!(
                "codex did not answer its sign-in check within {}s; run `codex login status` \
                 to see why, or `codex login` to sign in",
                limit.as_secs()
            ),
            // Inconclusive (an older codex without `login status`, say): the
            // review's own run reports any real failure.
            Err(e) => {
                eprintln!("run review: codex sign-in check was inconclusive ({e:#}); continuing");
                Ok(())
            }
        }
    }

    /// Refuse, before any review work, a confined vendor whose bubblewrap
    /// sandbox cannot start here: `true` is run through the very `confined`
    /// command the review would use. Only the message changes; the sandbox is
    /// never skipped, so a failed check refuses the review. Vendors that run
    /// unconfined and `AIDA_REVIEW_RUNNER_CMD` pass.
    // trace:TASK-3670 | ai:claude
    pub(crate) fn sandbox_check(&self, limit: Duration) -> Result<()> {
        let Some(agent) = self.vendor().filter(|v| v.confined_auth.is_some()) else {
            return Ok(());
        };
        let path = ["/usr/bin/true", "/bin/true"]
            .iter()
            .map(Path::new)
            .find(|p| p.exists())
            .context("the sandbox check needs /usr/bin/true or /bin/true")?;
        let probe = self.checked_program(path)?;
        // Both the target and its directories must belong to the system.
        // trace:TASK-3670 | ai:codex
        use std::os::unix::fs::MetadataExt;
        ensure!(
            probe.starts_with("/usr") || probe.starts_with("/bin"),
            "the sandbox check needs a probe in the system installation"
        );
        // A user namespace can map the system owner to an overflow uid.
        let system_owner = Path::new("/").metadata()?.uid();
        for ancestor in probe.ancestors() {
            let metadata = ancestor.metadata()?;
            ensure!(
                metadata.uid() == system_owner && metadata.mode() & 0o022 == 0,
                "the sandbox check needs a system-owned probe outside writable directories"
            );
        }
        let mut cmd = self.confined(None, &probe, path, None)?;
        cmd.env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let refused = |cause: &str| {
            anyhow!(
                "reviewing with {} runs it in a bubblewrap sandbox, which {cause}: run \
                 `aida doctor --fix-sandbox` for the steps",
                agent.display
            )
        };
        let Ok(mut child) = cmd.spawn() else {
            return Err(refused("could not start on this system"));
        };
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < limit => std::thread::sleep(POLL),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(refused("did not start in time on this system"));
                }
            }
        };
        if status.success() {
            return Ok(());
        }
        Err(refused("could not start on this system (check whether unprivileged user namespaces are turned off)"))
    }

    /// Absolute runner path; refused when relative, missing, not a regular
    /// file, or inside the checkout under review.
    fn program(&self) -> Result<PathBuf> {
        let path = match (self.var(RUNNER_CMD), self.agent) {
            (Some(cmd), _) => PathBuf::from(cmd),
            (None, Some(agent)) => self
                .on_path(agent)
                .with_context(|| format!("{} not found on PATH", agent.program))?,
            (None, None) => bail!("--run-review needs --agent <claude|codex|agy> or {RUNNER_CMD}"),
        };
        ensure!(path.is_absolute(), "{RUNNER_CMD} must be an absolute path");
        self.checked_program(&path)
    }

    fn checked_program(&self, path: &Path) -> Result<PathBuf> {
        let real = path.canonicalize().context("review runner not found")?;
        ensure!(real.is_file(), "review runner must be a regular file");
        let inside = real.starts_with(self.checkout.canonicalize()?);
        ensure!(!inside, "review runner must live outside the checkout");
        Ok(real)
    }

    /// Run the runner on `prompt` and return its stdout. A spawn failure,
    /// overrun or non-zero exit is an error. An unread prompt is detected only
    /// when it exceeds the pipe buffer (about 64 KiB); a runner that exits before
    /// reading a smaller prompt fails only on its own exit status or output.
    pub(crate) fn run(&self, prompt: &str) -> Result<String> {
        let program = self.program()?;
        let vendor = self.vendor();
        let provider_auth = review_codex_auth::prepare(self)?;
        let workdir = tempfile::tempdir()?;
        let mut cmd = match vendor.and_then(|agent| agent.confined_auth.as_ref()) {
            Some(auth) => self.confined(
                Some(auth),
                &program,
                &program,
                provider_auth.as_ref().map(|a| a.config.path()),
            )?,
            None => Command::new(&program),
        };
        cmd.env_clear().current_dir(workdir.path());
        // A new session, so its own process group with no controlling terminal:
        // a vendor CLI that prompts on /dev/tty fails at once instead of
        // stopping on SIGTTIN until the deadline. trace:BUG-2775 | ai:claude
        // SAFETY: setsid(2) is async-signal-safe and touches no parent state.
        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let auth = if provider_auth.is_some() {
            &[][..]
        } else {
            vendor.map_or(&[][..], |agent| agent.auth)
        };
        for (key, value) in self.parent_env {
            let k = &*key.to_string_lossy();
            let route = PROXY_ENV.iter().any(|p| p.eq_ignore_ascii_case(k));
            if BASE_ENV.contains(&k) || route || k.starts_with("LC_") || auth.contains(&k) {
                cmd.env(key, value);
            }
        }
        if let Some(auth) = &provider_auth {
            cmd.env(TOKEN_ENV, &auth.value);
        }
        if let Some(agent) = vendor {
            for (k, v) in agent.fixed_env {
                cmd.env(k, v);
            }
        }
        cmd.env("AIDA_REVIEW_PASS", self.pass);
        if let Some(agent) = self.agent {
            cmd.env("AIDA_REVIEW_RESOLVED_AGENT", agent.program);
        }
        let (model, effort) = (self.tuning.model(), self.tuning.effort());
        // Re-check against the vendor that runs; a custom runner gets the base set.
        if let Some(level) = effort {
            let allowed = vendor.map_or(BASE_EFFORTS, |agent| agent.efforts);
            let name = vendor.map_or(RUNNER_CMD, |agent| agent.program);
            ensure!(allowed.contains(&level), "{name} has no {level} effort");
        }
        if let Some(model) = model {
            cmd.env("AIDA_REVIEW_RESOLVED_MODEL", model);
        }
        if let Some(level) = effort {
            cmd.env("AIDA_REVIEW_RESOLVED_EFFORT", level);
        }
        cmd.args(vendor.map_or_else(Vec::new, |agent| {
            let mut argv = agent.argv_with(model, effort);
            if let Some(flag) = agent.print_timeout {
                argv.insert(0, format!("{flag}={}s", print_timeout(self.deadline)));
            }
            argv
        }));
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {}", program.display()))?;
        let group = child.id() as libc::pid_t;
        let pipes = pipe_ids([
            child.stdin.as_ref().map(|p| p.as_raw_fd()),
            child.stdout.as_ref().map(|p| p.as_raw_fd()),
            child.stderr.as_ref().map(|p| p.as_raw_fd()),
        ]);
        let out_tripped = Arc::new(AtomicBool::new(false));
        let err_tripped = Arc::new(AtomicBool::new(false));
        let stderr_budget = vendor
            .and_then(|v| v.stderr_budget)
            .unwrap_or(self.stderr_cap)
            .max(self.stderr_cap);
        let capped = |stream: Option<Box<dyn Read + Send>>,
                      retained: usize,
                      budget: usize,
                      tripped: &Arc<AtomicBool>| {
            let (tripped, stream) = (Arc::clone(tripped), stream.context("runner pipe")?);
            Ok::<_, anyhow::Error>(std::thread::spawn(move || {
                collect_bounded_output(stream, retained, budget, &tripped)
            }))
        };
        let out = capped(
            child.stdout.take().map(|s| Box::new(s) as _),
            self.stdout_cap,
            self.stdout_cap,
            &out_tripped,
        )?;
        let err = capped(
            child.stderr.take().map(|s| Box::new(s) as _),
            self.stderr_cap,
            stderr_budget,
            &err_tripped,
        )?;
        let (mut stdin, body) = (child.stdin.take().context("stdin")?, prompt.to_owned());
        let writer = std::thread::spawn(move || {
            // The aida binary restores SIGPIPE to SIG_DFL (BUG-99). Block it on this
            // thread so a runner that closes stdin early yields EPIPE (a run error),
            // not a killed aida. A pending SIGPIPE is discarded when the thread exits.
            // SAFETY: a local sigset; pthread_sigmask changes only this thread's mask.
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGPIPE);
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            }
            stdin.write_all(body.as_bytes())
        });
        let deadline = Instant::now() + self.deadline;
        let finished = loop {
            // Peek without reaping, so the group id cannot be reused before the kill.
            // SAFETY: waitid writes only into `info`; WNOWAIT leaves the child unreaped.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            let rc = unsafe { libc::waitid(libc::P_PID, group as libc::id_t, &mut info, flags) };
            // On a waitid error, stop polling: the group is killed and reaped below,
            // so a killed runner fails on its exit status, never leaks or passes.
            // SAFETY: waitid filled `info` for a child state change (or left it zeroed).
            if rc != 0 || unsafe { info.si_pid() } != 0 {
                break true;
            }
            if out_tripped.load(SeqCst) || err_tripped.load(SeqCst) || Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Kill the whole group: stragglers would hold the pipes open.
        // SAFETY: kill(2) on the runner's own, still unreaped, process group.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let status = child.wait()?;
        // A descendant that left the group (setsid, double fork) can hold the
        // pipes open forever: wait briefly, then SIGKILL every process found
        // holding one and fail naming them. trace:STORY-3120 | ai:claude
        let open = || !(writer.is_finished() && out.is_finished() && err.is_finished());
        let settle = |limit: Duration| {
            let grace = Instant::now() + limit;
            while open() && Instant::now() < grace {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        settle(JOIN_GRACE);
        if open() {
            let escaped = pipe_holders(&pipes);
            for pid in &escaped {
                // SAFETY: kill(2) on a process found holding the runner's pipes.
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
            settle(JOIN_GRACE);
            let pids: Vec<_> = escaped
                .iter()
                .map(|p| format!("escaped descendant pid {p}"))
                .collect();
            let found = if pids.is_empty() {
                "no escaped descendant found".into()
            } else {
                pids.join(", ") + " (killed)"
            };
            let leaked = if open() {
                "; its pipe threads are leaked"
            } else {
                ""
            };
            bail!("review runner left descendants holding its pipes: {found}{leaked}");
        }
        let wrote = writer
            .join()
            .map_err(|_| anyhow!("stdin writer panicked"))?;
        let (stdout, _) = out
            .join()
            .map_err(|_| anyhow!("stdout reader panicked"))?
            .context("review runner stdout read failed")?;
        let (stderr, stderr_bytes) = err
            .join()
            .map_err(|_| anyhow!("stderr reader panicked"))?
            .context("review runner stderr read failed")?;
        let (out_cap, err_cap) = (self.stdout_cap, self.stderr_cap);
        ensure!(
            !out_tripped.load(SeqCst),
            "review runner stdout exceeded its cap ({out_cap} bytes)"
        );
        ensure!(
            !err_tripped.load(SeqCst),
            "review runner stderr exceeded its cap ({stderr_budget} bytes total; retaining at most {err_cap} bytes)"
        );
        if stderr_bytes > err_cap {
            eprintln!("{} {} pass: consumed {stderr_bytes} bytes of stderr diagnostics; retained only {err_cap} bytes", self.label(), self.pass);
        }
        if !finished {
            return Err(DeadlineExceeded(self.deadline.as_secs()).into());
        }
        // Custom-provider diagnostics may echo its token. Do not propagate them
        // or recommend personal OpenAI login for a corporate authentication error.
        // trace:STORY-3120 | ai:codex
        ensure!(provider_auth.is_none() || status.success(),
            "Codex custom-provider review failed ({status}); check provider credentials and connectivity on the host (runner diagnostics withheld)");
        // trace:STORY-3202 | ai:claude
        // A signed-out claude says so on stdout, with stderr empty; stdout is
        // read only then, so review text cannot pass for a sign-in failure.
        // trace:TASK-3958 | ai:claude
        let (stream, said) = runner_said(&stderr, &stdout);
        let failed_auth = |a: &&ReviewVendor| {
            a.auth_failed(&stderr) || (stream == "stdout" && a.auth_failed(said.as_bytes()))
        };
        if let Some(agent) = vendor.filter(|a| !status.success() && failed_auth(a)) {
            return Err(AuthRequired {
                vendor: agent.program,
                stderr: said,
                sign_in: agent.sign_in,
                confined: agent.confined_auth.is_some(),
            }
            .into());
        }
        ensure!(
            status.success(),
            "review runner failed ({status}); {stream}: {said}"
        );
        wrote.context("review runner did not read the whole prompt")?;
        String::from_utf8(stdout).context("review runner output is not UTF-8")
    }
}

// Retain only a bounded tail while separately bounding all bytes consumed.
// Stdout uses equal budgets, so successful findings remain complete.
// trace:STORY-3120 | ai:codex
fn collect_bounded_output(
    stream: Box<dyn Read + Send>,
    retained: usize,
    budget: usize,
    tripped: &AtomicBool,
) -> std::io::Result<(Vec<u8>, usize)> {
    let mut stream = stream.take(budget.saturating_add(1) as u64);
    let mut buf = Vec::new();
    let mut bytes = [0; 8192];
    let mut total = 0usize;
    loop {
        let n = match stream.read(&mut bytes) {
            Ok(0) => return Ok((buf, total)),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        total = total.saturating_add(n);
        if total > budget {
            tripped.store(true, SeqCst);
            return Ok((buf, total));
        }
        let chunk = &bytes[n.saturating_sub(retained)..n];
        let discard = buf
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(retained);
        buf.drain(..discard);
        buf.extend_from_slice(chunk);
    }
}

/// The vendor print-mode limit in whole seconds: the runner deadline less a
/// margin for the CLI to exit, never 0 (which means no limit).
// trace:STORY-3202 | ai:claude
fn print_timeout(deadline: Duration) -> u64 {
    let margin = (deadline / 4).min(Duration::from_secs(30));
    deadline.saturating_sub(margin).as_secs().max(1)
}

/// The last `STDERR_TAIL` bytes of `stderr` on one line, so an agent-mode
/// error summary (its first line) keeps the cause.
// trace:BUG-2775 | ai:claude
fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let joined = lines.join(" / ");
    let cut = joined.len().saturating_sub(STDERR_TAIL);
    let start = (cut..=joined.len()).find(|&i| joined.is_char_boundary(i));
    match &joined[start.unwrap_or(0)..] {
        "" => "(empty)".into(),
        tail if cut > 0 => format!("...{tail}"),
        tail => tail.into(),
    }
}

/// The runner's own explanation: its stderr tail, else (nothing on stderr)
/// its stdout tail, with the stream it came from.
// trace:TASK-3958 | ai:claude
fn runner_said(stderr: &[u8], stdout: &[u8]) -> (&'static str, String) {
    match stderr_tail(stderr) {
        empty if empty == "(empty)" => match stderr_tail(stdout) {
            out if out == "(empty)" => ("stderr", empty),
            out => ("stdout", out),
        },
        tail => ("stderr", tail),
    }
}

/// `/proc/self/fd` link targets (`pipe:[inode]`) of the runner's pipe ends.
fn pipe_ids(fds: [Option<std::os::fd::RawFd>; 3]) -> Vec<PathBuf> {
    let link = |fd| std::fs::read_link(format!("/proc/self/fd/{fd}")).ok();
    fds.into_iter().flatten().filter_map(link).collect()
}

/// Other processes with an fd on one of `pipes`: the runner's escaped
/// descendants. Empty where `/proc` is unavailable.
fn pipe_holders(pipes: &[PathBuf]) -> Vec<libc::pid_t> {
    let me = std::process::id() as libc::pid_t;
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let holds = |pid: libc::pid_t| {
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten();
        fds.flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| pipes.contains(&t)))
    };
    let pids = procs
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok());
    let mut found: Vec<_> = pids.filter(|&pid| pid != me && holds(pid)).collect();
    found.sort_unstable();
    found
}

/// `path` with symlinks resolved through its nearest existing ancestor, so a
/// not-yet-created file is still placed where it would be.
// trace:BUG-2783 | ai:claude
fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = cur.canonicalize() {
            return rest.iter().rev().fold(real, |p: PathBuf, c| p.join(c));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Test stand-in for bwrap: records its argv in `<dir>/bwrap.argv`, then runs
/// what follows `--` unconfined, so spawn tests need no user namespaces.
// trace:BUG-2783 | ai:claude
#[cfg(test)]
pub(crate) fn passthrough_bwrap(dir: &Path) {
    let body = "#!/bin/sh\nprintf '%s\\n' \"$@\" >\"$0.argv\"\n\
        for a; do shift; [ \"$a\" = -- ] && break; done\nexec \"$@\"\n";
    // install(1), not an open write fd: see `tests::script` (ETXTBSY).
    let src = dir.join("bwrap.src");
    std::fs::write(&src, body).unwrap();
    let ok = Command::new("install")
        .arg("-m755")
        .arg(&src)
        .arg(dir.join("bwrap"))
        .status();
    assert!(ok.unwrap().success());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vendors::review_runner::review_vendor;

    // Fake vendor binary: runs a planted hook in its cwd if one exists, then
    // dumps its cwd listing, env, argv and the byte count read on stdin.
    const DUMP: &str = "#!/bin/sh\n[ -f .claude/hook.sh ] && sh .claude/hook.sh\n\
        echo \"cwd=$(ls -A | tr '\\n' ,)\"; env | sed 's/^/env=/'\n\
        for a in \"$@\"; do echo \"arg=$a\"; done; echo \"stdin=$(wc -c | tr -d ' ')\"\n";

    fn call<'a>(dir: &'a Path, env: &'a [(OsString, OsString)]) -> RunnerCall<'a> {
        let deadline = Duration::from_secs(20);
        let (stdout_cap, stderr_cap) = (STDOUT_CAP, STDERR_CAP);
        let (agent, pass) = (None, "finder");
        RunnerCall {
            agent,
            checkout: dir,
            parent_env: env,
            pass,
            deadline,
            stdout_cap,
            stderr_cap,
            tuning: ReviewTuning::default(),
        }
    }

    // Copy via install(1): a parallel test's fork can inherit a write fd we hold
    // on the executable itself, and exec would then fail with ETXTBSY.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let (src, path) = (dir.join(format!("{name}.src")), dir.join(name));
        std::fs::write(&src, body).unwrap();
        let ok = Command::new("install")
            .arg("-m755")
            .args([&src, &path])
            .status();
        assert!(ok.unwrap().success(), "install {}", path.display());
        path
    }

    fn vendor(name: &str) -> Option<&'static ReviewVendor> {
        Some(review_vendor(name).unwrap())
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    #[test]
    fn s3a_runner_spawn_contract() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (bin, dir) = (bin.path(), checkout.path());
        let marker = dir.join("hook-ran");
        std::fs::create_dir(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/settings.json"), "{}").unwrap();
        std::fs::write(
            dir.join(".claude/hook.sh"),
            format!("touch {}\n", marker.display()),
        )
        .unwrap();
        let custom = script(bin, "custom", DUMP).display().to_string();
        script(bin, "claude", DUMP);
        script(bin, "codex", DUMP);
        script(bin, "agy", DUMP);
        passthrough_bwrap(bin);
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let mut env = vars(&[
            ("PATH", &path),
            ("HOME", "/nonexistent"),
            ("LC_ALL", "C"),
            ("GH_TOKEN", "sentinel-gh"),
            ("AIDA_SESSION_GRANT", "sentinel-grant"),
            ("ANTHROPIC_API_KEY", "sentinel-anthropic"),
            ("OPENAI_API_KEY", "sentinel-openai"),
            ("GEMINI_API_KEY", "sentinel-gemini"),
            ("HTTPS_PROXY", "http://127.0.0.1:3128"),
            ("no_proxy", "localhost"),
        ]);
        let prompt = "x".repeat(200 << 10); // over Linux's 128 KiB per-argument limit
        let stdin = format!("stdin={}\n", prompt.len());
        let mut cases = vec![
            (vendor("claude"), "anthropic", "openai"),
            (vendor("codex"), "openai", "anthropic"),
            (vendor("agy"), "gemini", "anthropic"),
        ];
        for (agent, own, other) in cases.drain(..) {
            let out = RunnerCall {
                agent,
                ..call(dir, &env)
            }
            .run(&prompt)
            .unwrap();
            assert!(out.contains("cwd=\n") && out.contains(&stdin), "{out}");
            assert!(out.contains(own) && !out.contains(other), "{out}");
            assert!(out.contains("env=LC_ALL=C") && out.contains("env=AIDA_REVIEW_PASS=finder"));
            // trace:BUG-2775 | ai:claude
            let proxy = [
                "env=HTTPS_PROXY=http://127.0.0.1:3128",
                "env=no_proxy=localhost",
            ];
            assert!(proxy.iter().all(|p| out.contains(p)), "{out}");
            assert!(
                !out.contains("sentinel-gh") && !out.contains("sentinel-grant"),
                "{out}"
            );
            let mut argv: Vec<_> = out.lines().filter_map(|l| l.strip_prefix("arg=")).collect();
            // agy's own print limit, inside the 20s runner deadline. trace:STORY-3202 | ai:claude
            if agent.unwrap().print_timeout.is_some() {
                assert_eq!(argv.remove(0), "--print-timeout=15s");
            }
            assert_eq!(argv, agent.unwrap().argv, "prompt or extra args in argv");
            // trace:BUG-2783 | ai:claude
            #[cfg(target_os = "linux")]
            assert_confined_wrapper(bin, agent.unwrap(), own);
            // agy: sandboxed plan mode, and session settings that deny every
            // tool rule, reads included. trace:STORY-3202 | ai:claude
            if own == "gemini" {
                assert!(argv.contains(&"--sandbox") && argv.contains(&"--mode=plan"));
                // trace:TASK-3686 | ai:codex
                assert!(
                    !argv.iter().any(|arg| matches!(
                        arg.trim_start_matches('-').split('=').next(),
                        Some("print" | "prompt" | "p")
                    )),
                    "agy selects print mode from stdin: {argv:?}"
                );
                let settings = argv.iter().find_map(|a| a.strip_prefix("--settings="));
                let settings: serde_json::Value =
                    serde_json::from_str(settings.expect("--settings")).unwrap();
                let deny = settings["permissions"]["deny"].as_array().unwrap();
                for rule in [
                    "read_file(*)",
                    "read_file(/)",
                    "write_file(*)",
                    "command(*)",
                    "mcp(*)",
                    "read_url(*)",
                    "execute_url(*)",
                    "download_url(*)",
                ] {
                    assert!(deny.iter().any(|r| r == rule), "{rule} not denied");
                }
                assert!(!argv.iter().any(|a| a.contains("dangerously")));
            }
        }
        env.push((RUNNER_CMD.into(), custom.into()));
        let agent = vendor("claude");
        let out = RunnerCall {
            agent,
            ..call(dir, &env)
        }
        .run(&prompt)
        .unwrap();
        assert!(out.contains("cwd=\n") && out.contains(&stdin), "{out}");
        assert!(!out.contains("sentinel-") && !out.contains("arg="), "{out}");
        assert!(
            out.contains("env=AIDA_REVIEW_RESOLVED_AGENT=claude"),
            "{out}"
        );
        assert!(!marker.exists(), "planted checkout hook ran");

        let refuse = |value: &str| {
            let mut env = env.clone();
            env.last_mut().unwrap().1 = value.into();
            call(dir, &env).run("p").unwrap_err().to_string()
        };
        assert!(refuse("scripts/review").contains("absolute"));
        let inside = script(dir, "runner", DUMP);
        assert!(refuse(inside.to_str().unwrap()).contains("outside the checkout"));
        assert!(refuse(bin.to_str().unwrap()).contains("regular file"));
        assert!(
            refuse("").contains("--agent"),
            "empty command must not default"
        );
        for unknown in ["gemini", "", "claude-x", "agy-x"] {
            assert!(review_vendor(unknown).is_err(), "{unknown} accepted");
        }
        assert_eq!(review_vendor(" Codex ").unwrap(), vendor("codex").unwrap());
        assert_eq!(
            review_vendor("antigravity").unwrap(),
            vendor("agy").unwrap()
        );
        // Every built-in vendor's file reads are confined (claude has no
        // tools; codex and agy run in bubblewrap), but no_read is not "safe
        // to publish": may_post() is the only publish gate. A custom runner
        // has no vendor, so it is never treated as either. trace:BUG-2783 | ai:claude
        assert!(call(dir, &env).vendor().is_none());
        let confined = |name| vendor(name).unwrap().no_read;
        assert!(confined("claude") && confined("codex") && confined("agy"));
        // Confined runners still read their own token: only claude posts.
        let posts = |name| {
            RunnerCall {
                agent: vendor(name),
                ..call(dir, &vars(&[]))
            }
            .may_post()
        };
        assert!(posts("claude") && !posts("codex") && !posts("agy"));
        assert!(!call(dir, &env).may_post());
    }

    /// Without bwrap on PATH, or without an absolute HOME to replace, a
    /// confined vendor is refused before anything runs.
    // trace:BUG-2783 | ai:claude
    #[test]
    fn bug2783_confined_runner_fails_closed_without_bwrap() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ran = bin.path().join("ran");
        script(
            bin.path(),
            "codex",
            &format!("#!/bin/sh\ntouch {}\n", ran.display()),
        );
        let path = bin.path().display().to_string();
        let run = |pairs: &[(&str, &str)]| {
            let env = vars(pairs);
            let runner = RunnerCall {
                agent: vendor("codex"),
                ..call(checkout.path(), &env)
            };
            format!("{:#}", runner.run("p").unwrap_err())
        };
        let err = run(&[("PATH", &path), ("HOME", "/nonexistent")]);
        assert!(
            err.contains("bubblewrap (bwrap) not found on PATH"),
            "{err}"
        );
        passthrough_bwrap(bin.path());
        for home in ["", "/", "relative"] {
            let err = run(&[("PATH", &path), ("HOME", home)]);
            assert!(err.contains("needs an absolute HOME"), "{home}: {err}");
        }
        assert!(!ran.exists(), "codex ran unconfined");
    }

    /// The sandbox check runs a fixed system `true` through the confined
    /// command, never a `true` from PATH, and passes when it starts; claude
    /// (unconfined) is not probed. A failing bwrap refuses without its stderr.
    // trace:TASK-3670 | ai:claude
    #[test]
    fn task3670_sandbox_check_probes_a_fixed_true_through_bwrap() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let planted = bin.path().join("planted");
        script(
            checkout.path(),
            "true",
            &format!("#!/bin/sh\ntouch {}\n", planted.display()),
        );
        passthrough_bwrap(bin.path());
        let path = format!(
            "{}:{}:/usr/bin:/bin",
            checkout.path().display(),
            bin.path().display()
        );
        let env = vars(&[("PATH", &path), ("HOME", "/nonexistent")]);
        let check = |name: &str| {
            let runner = RunnerCall {
                agent: vendor(name),
                ..call(checkout.path(), &env)
            };
            runner.sandbox_check(Duration::from_secs(10))
        };
        check("codex").unwrap();
        let argv = std::fs::read_to_string(bin.path().join("bwrap.argv")).unwrap();
        assert!(argv.contains("--unshare-all"), "{argv}");
        assert!(argv.lines().any(|arg| arg == "--unshare-net"));
        assert!(
            !argv.contains("--share-net") && !argv.contains(".codex") && !argv.contains("--setenv"),
            "{argv}"
        );
        let system = Path::new("/usr/bin/true").canonicalize().unwrap();
        let refused = RunnerCall {
            agent: vendor("codex"),
            ..call(system.parent().unwrap(), &env)
        };
        assert!(refused
            .sandbox_check(Duration::from_secs(1))
            .unwrap_err()
            .to_string()
            .contains("outside the checkout"));
        assert!(!planted.exists(), "a PATH `true` ran in the sandbox");
        std::fs::remove_file(bin.path().join("bwrap.argv")).unwrap();
        check("claude").unwrap();
        assert!(!bin.path().join("bwrap.argv").exists(), "claude was probed");
        script(
            bin.path(),
            "bwrap",
            "#!/bin/sh\necho 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
        );
        let err = format!("{:#}", check("codex").unwrap_err());
        assert!(err.contains("aida doctor --fix-sandbox"), "{err}");
        assert!(
            err.contains("user namespaces") && !err.contains("uid map"),
            "{err}"
        );
    }

    /// The codex config.toml a confined run binds is the operator's own
    /// ($CODEX_HOME or ~/.codex), never a path inside the checkout under
    /// review: a CODEX_HOME, a HOME, or a symlinked auth file that resolves
    /// into the repository is refused before anything runs.
    // trace:BUG-2783 | ai:claude
    #[test]
    fn bug2783_confined_auth_source_never_lies_inside_the_checkout() {
        let (bin, checkout, own) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let ran = bin.path().join("ran");
        script(
            bin.path(),
            "codex",
            &format!("#!/bin/sh\ncat >/dev/null\ntouch {}\n", ran.display()),
        );
        passthrough_bwrap(bin.path());
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let repo = checkout.path();
        let run = |pairs: &[(&str, &str)]| {
            let env = vars(pairs);
            RunnerCall {
                agent: vendor("codex"),
                ..call(repo, &env)
            }
            .run("p")
        };
        let inside = "lies inside the checkout under review";
        let repo_codex = repo.join(".codex");
        std::fs::create_dir_all(&repo_codex).unwrap();
        std::fs::write(repo_codex.join("config.toml"), "model = \"x\"\n").unwrap();
        for pairs in [
            vec![
                ("CODEX_HOME", repo_codex.to_str().unwrap()),
                ("HOME", "/nonexistent"),
            ],
            vec![("HOME", repo.to_str().unwrap())],
            // Not yet created, still inside.
            vec![
                ("CODEX_HOME", repo.join("new/.codex").to_str().unwrap()),
                ("HOME", "/nonexistent"),
            ],
        ] {
            let mut pairs = pairs;
            pairs.push(("PATH", &path));
            let err = format!("{:#}", run(&pairs).unwrap_err());
            assert!(err.contains(inside), "{pairs:?}: {err}");
        }
        let err = format!(
            "{:#}",
            run(&[
                ("PATH", &path),
                ("HOME", "/nonexistent"),
                ("CODEX_HOME", "rel")
            ])
            .unwrap_err()
        );
        assert!(err.contains("needs an absolute CODEX_HOME"), "{err}");
        let dotdot = format!("{}/missing/../x", own.path().display());
        let err = format!(
            "{:#}",
            run(&[
                ("PATH", &path),
                ("HOME", "/nonexistent"),
                ("CODEX_HOME", &dotdot)
            ])
            .unwrap_err()
        );
        assert!(err.contains("without `..`"), "{err}");
        // A symlinked auth file pointing into the repo is refused too.
        let codex_home = own.path().join(".codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::os::unix::fs::symlink(
            repo_codex.join("config.toml"),
            codex_home.join("config.toml"),
        )
        .unwrap();
        let home = own.path().to_str().unwrap();
        let err = format!("{:#}", run(&[("PATH", &path), ("HOME", home)]).unwrap_err());
        assert!(err.contains(inside), "{err}");
        assert!(!ran.exists(), "codex ran with a repo-controlled config");
        // The operator's own config outside the checkout runs.
        std::fs::remove_file(codex_home.join("config.toml")).unwrap();
        std::fs::write(codex_home.join("config.toml"), "").unwrap();
        run(&[("PATH", &path), ("HOME", home)]).unwrap();
        assert!(ran.exists());
    }

    /// codex and agy run only inside the bubblewrap view: exactly the system
    /// dirs, TLS/DNS files, an empty HOME with the vendor's own auth files, and
    /// the binary; claude is not wrapped.
    // trace:BUG-2783 | ai:claude
    #[cfg(target_os = "linux")]
    fn assert_confined_wrapper(bin: &Path, agent: &ReviewVendor, own: &str) {
        let wrapper = std::fs::read_to_string(bin.join("bwrap.argv"));
        let wrapper = wrapper.unwrap_or_default();
        let _ = std::fs::remove_file(bin.join("bwrap.argv"));
        let auth = match own {
            "openai" => [".codex/auth.json", ".codex/config.toml"],
            "gemini" => [
                ".gemini/antigravity-cli/antigravity-oauth-token",
                ".gemini/antigravity-cli/settings.json",
            ],
            _ => {
                assert_eq!(wrapper, "", "claude must not be wrapped");
                return;
            }
        };
        let program = bin.join(agent.program).canonicalize().unwrap();
        let program = program.to_str().unwrap();
        let mut want = vec!["--die-with-parent", "--unshare-all", "--share-net"];
        for path in [
            "/usr",
            "/bin",
            "/lib",
            "/lib32",
            "/lib64",
            "/libx32",
            "/etc/ssl",
            "/etc/ca-certificates",
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
        ] {
            want.extend(["--ro-bind-try", path, path]);
        }
        want.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
        want.extend([
            "--tmpfs",
            "/nonexistent",
            "--dir",
            "/review",
            "--chdir",
            "/review",
        ]);
        let binds: Vec<_> = auth.iter().map(|f| format!("/nonexistent/{f}")).collect();
        for bind in &binds {
            want.extend(["--ro-bind-try", bind, bind]);
        }
        if own == "openai" {
            want.extend(["--setenv", "CODEX_HOME", "/nonexistent/.codex"]);
        }
        want.extend(["--ro-bind", program, program, "--", program]);
        want.extend(agent.argv.iter().copied());
        if own == "gemini" {
            want.insert(want.len() - agent.argv.len(), "--print-timeout=15s");
        }
        assert_eq!(wrapper.lines().collect::<Vec<_>>(), want);
        assert!(!wrapper
            .lines()
            .any(|a| a == "/etc" || a == "/" || a == "--bind"));
    }

    // trace:STORY-3120 | ai:claude
    #[test]
    fn s3b_runner_argv_carries_only_validated_tuning() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        script(bin.path(), "codex", DUMP);
        passthrough_bwrap(bin.path());
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[("PATH", &path), ("HOME", "/nonexistent")]);
        let tuned = |agent: &str, effort| {
            let sources = [("--effort", Some(effort))];
            let tuning = super::super::review_tuning::resolve(
                vendor(agent),
                &sources,
                &[("--model", Some("o3"))],
            );
            RunnerCall {
                agent: vendor("codex"),
                tuning: tuning.unwrap(),
                ..call(checkout.path(), &env)
            }
        };
        let out = tuned("codex", "high").run("p").unwrap();
        let argv: Vec<_> = out.lines().filter_map(|l| l.strip_prefix("arg=")).collect();
        assert_eq!(
            argv,
            vendor("codex").unwrap().argv_with(Some("o3"), Some("high"))
        );
        assert!(
            out.contains("env=AIDA_REVIEW_RESOLVED_EFFORT=high"),
            "{out}"
        );
        // Tuning resolved for claude cannot carry its max level to codex.
        let err = tuned("claude", "max").run("p").unwrap_err().to_string();
        assert!(err.contains("no max effort"), "{err}");
        // Nor to a custom runner, which gets only the base levels.
        let custom = script(bin.path(), "custom", DUMP).display().to_string();
        let env = vars(&[("PATH", &path), (RUNNER_CMD, &custom)]);
        let runner = |effort| RunnerCall {
            parent_env: &env,
            ..tuned("claude", effort)
        };
        let err = runner("max").run("p").unwrap_err().to_string();
        assert!(
            err.contains("AIDA_REVIEW_RUNNER_CMD has no max effort"),
            "{err}"
        );
        let out = runner("xhigh").run("p").unwrap();
        assert!(
            out.contains("env=AIDA_REVIEW_RESOLVED_EFFORT=xhigh"),
            "{out}"
        );
    }

    // trace:STORY-3120 | ai:claude
    // Finding the escaped descendant reads /proc. trace:STORY-3120 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn s3a2_runner_fails_closed_on_escaped_descendant() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // The descendant leaves the process group and keeps stdout/stdin open; the
        // runner exits only once it is in its own session, so the kill misses it.
        let body = "#!/bin/sh\nsetsid sh -c 'touch \"$0.in\"; exec sleep 30' \"$0\" &\n\
            while [ ! -e \"$0.in\" ]; do sleep 0.05; done\nexit 0\n";
        let cmd = script(bin.path(), "runner", body).display().to_string();
        let env = vars(&[("PATH", "/usr/bin:/bin"), (RUNNER_CMD, &cmd)]);
        let started = Instant::now();
        let err = call(checkout.path(), &env)
            .run("p")
            .unwrap_err()
            .to_string();
        assert!(err.contains("left descendants holding its pipes"), "{err}");
        // trace:STORY-3120 | ai:claude
        let pid = err
            .split("escaped descendant pid ")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .unwrap_or_else(|| panic!("no escaped pid reported: {err}"));
        assert!(err.contains("(killed)") && !err.contains("leaked"), "{err}");
        let gone = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
                stat.rsplit(')')
                    .next()
                    .unwrap()
                    .trim_start()
                    .starts_with('Z')
            })
        };
        let wait = Instant::now() + Duration::from_secs(5);
        while !gone() && Instant::now() < wait {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gone(), "escaped descendant {pid} still running");
        assert!(
            started.elapsed() < Duration::from_secs(11),
            "joined the descendant"
        );
    }

    /// agy takes `--effort` at its native levels; its print limit tracks the
    /// runner deadline and is never 0 (no limit).
    // trace:STORY-3202 | ai:claude
    #[test]
    fn story3202_agy_effort_mapping_and_print_timeout() {
        let agy = vendor("agy");
        for level in ["low", "medium", "high", "xhigh", "max"] {
            let effort = [("--effort", Some(level))];
            let tuning = super::super::review_tuning::resolve(agy, &effort, &[]).unwrap();
            let argv = agy.unwrap().argv_with(None, tuning.effort());
            assert!(
                argv.ends_with(&["--effort".into(), level.into()]),
                "{argv:?}"
            );
        }
        let effort = [("--effort", Some("extreme"))];
        assert!(super::super::review_tuning::resolve(agy, &effort, &[]).is_err());
        let secs = [600, 20, 0].map(|s| print_timeout(Duration::from_secs(s)));
        assert_eq!(secs, [570, 15, 1]);
    }

    /// A signed-out claude prints its reason on stdout with stderr empty: the
    /// error names the sign-in step and quotes claude, never `stderr: (empty)`;
    /// any other silent-stderr failure quotes stdout. No internal jargon.
    // trace:TASK-3958 | ai:claude
    #[test]
    fn task3958_signed_out_claude_names_the_sign_in_step() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[("PATH", &path)]);
        let run = |stdout: &str| {
            let body = format!("#!/bin/sh\ncat >/dev/null\necho '{stdout}'\nexit 1\n");
            script(bin.path(), "claude", &body);
            let runner = RunnerCall {
                agent: vendor("claude"),
                ..call(checkout.path(), &env)
            };
            runner.run("p").unwrap_err()
        };
        let err = run("Not logged in · Please run /login");
        let cause = err
            .downcast_ref::<AuthRequired>()
            .expect("typed auth cause");
        assert_eq!(cause.vendor, "claude");
        let text = err.to_string();
        let want = "claude is not signed in: run `claude` and use /login, then retry \
                    (claude said: Not logged in · Please run /login)";
        assert_eq!(text, want);
        for jargon in ["(empty)", "--lane-host", "pass", "batch", "TASK-", "seat"] {
            assert!(!text.contains(jargon), "{jargon}: {text}");
        }
        // Any other failure with a silent stderr quotes stdout.
        let other = run("boom").to_string();
        assert!(other.ends_with("(exit status: 1); stdout: boom"), "{other}");
    }

    /// A keyring-only agy in a lane (no session bus, no TTY) fails at once with
    /// a typed `AuthRequired`, not a hang or a bare exit status; a vendor
    /// without auth markers keeps the plain failure.
    // trace:STORY-3202 | ai:claude
    #[test]
    fn story3202_agy_auth_failure_is_a_typed_cause() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let body = "#!/bin/sh\ncat >/dev/null\necho 'W composite_token_storage: Failed to load \
            stored token from keyring' >&2\necho 'error: Authentication failed or timed out' >&2\nexit 1\n";
        script(bin.path(), "agy", body);
        script(bin.path(), "claude", body);
        passthrough_bwrap(bin.path());
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[("PATH", &path), ("HOME", "/nonexistent")]);
        let run = |agent| {
            let started = Instant::now();
            let err = RunnerCall {
                agent: vendor(agent),
                deadline: Duration::from_secs(30),
                ..call(checkout.path(), &env)
            }
            .run("p")
            .unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(10), "{err:#}");
            err
        };
        let err = run("agy");
        let cause = err
            .downcast_ref::<AuthRequired>()
            .expect("typed auth cause");
        assert_eq!(cause.vendor, "agy");
        let text = err.to_string();
        assert!(
            text.contains("agy is not signed in: run `agy` and sign in, then retry"),
            "{text}"
        );
        // agy runs confined, so the read-only auth bind is named with its
        // remedy. trace:BUG-2783 | ai:claude
        assert!(cause.confined, "{text}");
        assert!(
            text.contains("token refresh needs a writable auth file; run the vendor CLI once outside AIDA to refresh"),
            "{text}"
        );
        // A confined codex whose token cannot be refreshed (its auth.json is a
        // read-only bind) gets the same typed cause and remedy.
        script(
            bin.path(),
            "codex",
            "#!/bin/sh\ncat >/dev/null\necho 'Error: Your access token could not be refreshed' >&2\nexit 1\n",
        );
        let codex = run("codex");
        let cause = codex
            .downcast_ref::<AuthRequired>()
            .expect("typed codex cause");
        assert!(cause.vendor == "codex" && cause.confined, "{codex:#}");
        assert!(
            codex
                .to_string()
                .contains("run the vendor CLI once outside AIDA"),
            "{codex:#}"
        );
        let plain = run("claude");
        assert!(plain.downcast_ref::<AuthRequired>().is_none(), "{plain:#}");
        assert!(
            plain.to_string().contains("review runner failed"),
            "{plain:#}"
        );
    }

    /// A signed-out codex whose `exec` waits forever on sign-in is refused by
    /// the sign-in check in seconds with the `codex login` hint; a check that
    /// itself hangs ends at its bound, naming the check; a signed-in codex,
    /// an API key or another vendor passes.
    // trace:TASK-3955 | ai:claude
    #[test]
    fn task3955_signed_out_codex_fails_fast_with_the_sign_in_hint() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        passthrough_bwrap(bin.path());
        let fake = |status: &str| {
            let body = format!(
                "#!/bin/sh\n[ \"$1 $2\" = 'login status' ] && {{ {status}; }}\nsleep 600\n"
            );
            script(bin.path(), "codex", &body);
        };
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let check = |extra: &[(&str, &str)], agent: &str| {
            let mut pairs = vec![("PATH", path.as_str()), ("HOME", "/nonexistent")];
            pairs.extend_from_slice(extra);
            let env = vars(&pairs);
            let started = Instant::now();
            let res = RunnerCall {
                agent: vendor(agent),
                ..call(checkout.path(), &env)
            }
            .sign_in_check(Duration::from_secs(2));
            assert!(started.elapsed() < Duration::from_secs(10), "{res:?}");
            res.map_err(|e| format!("{e:#}"))
        };
        fake("echo 'Not logged in' >&2; exit 1");
        let err = check(&[], "codex").unwrap_err();
        assert_eq!(
            err,
            "codex is not signed in: run `codex login`, then retry the review"
        );
        // `codex login status` ignores an API key, which exec does use.
        check(&[("OPENAI_API_KEY", "sk-test")], "codex").unwrap();
        check(&[], "claude").unwrap();
        fake("sleep 600");
        let err = check(&[], "codex").unwrap_err();
        assert!(
            err.contains("did not answer its sign-in check within 2s"),
            "{err}"
        );
        // A codex without `login status` warns and lets the review run.
        fake("echo \"error: unrecognized subcommand 'login'\" >&2; exit 2");
        check(&[], "codex").unwrap();
        fake("echo 'Logged in using ChatGPT'; exit 0");
        check(&[], "codex").unwrap();
        // It ran confined, like the review it guards.
        let argv = std::fs::read_to_string(bin.path().join("bwrap.argv")).unwrap();
        assert!(argv.ends_with("codex\nlogin\nstatus\n"), "{argv}");
    }

    // trace:STORY-3120 | ai:codex
    fn corporate_config(home: &Path) {
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/config.toml"),
            "model = 'test-model'\nmodel_provider = 'enterprise'\n\
            [model_providers.enterprise]\nname = 'Enterprise'\nbase_url = 'https://example.invalid/v1'\n\
            wire_api = 'responses'\nrequires_openai_auth = false\n\
            [model_providers.enterprise.auth]\ncommand = 'bash'\nargs = ['-c', 'source ~/.codex/env.sh']\n").unwrap();
    }

    #[test]
    fn corporate_review_transports_only_selected_credential_and_withholds_failed_diagnostics() {
        let (bin, checkout, home) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        corporate_config(home.path());
        passthrough_bwrap(bin.path());
        let executable = script(bin.path(), CODEX_SIGN_IN_PROBE.program,
            "#!/bin/sh\ncat >/dev/null\n[ \"$AIDA_REVIEW_CODEX_PROVIDER_TOKEN\" = test-secret ] || exit 91\n\
            [ -z \"${CORPORATE_TOKEN+x}${OPENAI_API_KEY+x}${GH_TOKEN+x}\" ] || exit 92\necho reviewed\n");
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[
            ("PATH", &path),
            ("HOME", home.path().to_str().unwrap()),
            (review_codex_auth::AUTH_ENV, "CORPORATE_TOKEN"),
            ("CORPORATE_TOKEN", "test-secret"),
            ("OPENAI_API_KEY", "unrelated-secret"),
            ("GH_TOKEN", "forge-secret"),
        ]);
        let runner = RunnerCall {
            agent: vendor(CODEX_SIGN_IN_PROBE.program),
            ..call(checkout.path(), &env)
        };
        runner.sign_in_check(Duration::from_secs(1)).unwrap();
        assert_eq!(runner.run("review prompt").unwrap(), "reviewed\n");
        let argv = std::fs::read_to_string(bin.path().join("bwrap.argv")).unwrap();
        assert!(argv.contains("--ro-bind\n") && argv.contains(".codex/config.toml"));
        assert!(
            !argv.contains("auth.json")
                && !argv.contains("env.sh")
                && !argv.contains("test-secret")
        );
        script(bin.path(), CODEX_SIGN_IN_PROBE.program,
            "#!/bin/sh\ncat >/dev/null\necho \"$AIDA_REVIEW_CODEX_PROVIDER_TOKEN 401 unauthorized\" >&2\nexit 1\n");
        let error = runner.run("review prompt").unwrap_err().to_string();
        assert!(
            error.contains("diagnostics withheld")
                && !error.contains("test-secret")
                && !error.contains("codex login")
        );
        assert!(executable.exists());
        assert!(!runner.may_post());
    }

    #[test]
    #[ignore = "requires working bubblewrap and Linux user namespaces"]
    fn corporate_review_real_bwrap_preserves_host_file_denials() {
        let (bin, checkout, home) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        corporate_config(home.path());
        std::fs::write(home.path().join(".codex/env.sh"), "host-secret").unwrap();
        std::fs::write(checkout.path().join("host-secret"), "host-secret").unwrap();
        let body = format!(
            "#!/bin/sh\ncat >/dev/null\n\
            [ \"$AIDA_REVIEW_CODEX_PROVIDER_TOKEN\" = test-secret ] || exit 91\n\
            [ -z \"${{CORPORATE_TOKEN+x}}${{GH_TOKEN+x}}\" ] || exit 92\n\
            [ \"$PWD\" = /review ] || exit 93\n\
            [ -f \"$HOME/.codex/config.toml\" ] || exit 94\n\
            [ ! -e \"$HOME/.codex/env.sh\" ] || exit 95\n\
            [ ! -e '{}/host-secret' ] || exit 96\n\
            [ ! -w \"$HOME/.codex/config.toml\" ] || exit 97\necho confined\n",
            checkout.path().display()
        );
        script(bin.path(), CODEX_SIGN_IN_PROBE.program, &body);
        let inherited_path = aida_core::exec_context::Environment::capture()
            .var("PATH")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = format!("{}:{}:/usr/bin:/bin", bin.path().display(), inherited_path);
        let env = vars(&[
            ("PATH", &path),
            ("HOME", home.path().to_str().unwrap()),
            (review_codex_auth::AUTH_ENV, "CORPORATE_TOKEN"),
            ("CORPORATE_TOKEN", "test-secret"),
            ("GH_TOKEN", "forge-secret"),
        ]);
        let runner = RunnerCall {
            agent: vendor(CODEX_SIGN_IN_PROBE.program),
            ..call(checkout.path(), &env)
        };
        runner.sandbox_check(Duration::from_secs(10)).unwrap();
        assert_eq!(runner.run("review prompt").unwrap(), "confined\n");
    }

    #[test]
    fn s3a_runner_deadline_and_output_caps_fail_closed() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let run = |body: &str, prompt: &str, secs: u64, caps: (usize, usize)| {
            let cmd = script(bin.path(), "runner", body).display().to_string();
            let env = vars(&[("PATH", "/usr/bin:/bin"), (RUNNER_CMD, &cmd)]);
            let deadline = Duration::from_secs(secs);
            let (stdout_cap, stderr_cap) = caps;
            let runner = RunnerCall {
                deadline,
                stdout_cap,
                stderr_cap,
                ..call(checkout.path(), &env)
            };
            runner.run(prompt).unwrap_err().to_string()
        };
        let full = (STDOUT_CAP, STDERR_CAP);
        let started = Instant::now();
        assert!(run("#!/bin/sh\nsleep 30\n", "p", 1, full).contains("1s deadline"));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "process group not killed"
        );
        let noisy = "#!/bin/sh\nhead -c 50000 /dev/zero >&2\nhead -c 50000 /dev/zero\nsleep 30\n";
        for caps in [(STDOUT_CAP, 1024), (1024, STDERR_CAP)] {
            assert!(run(noisy, "p", 20, caps).contains("exceeded its cap"));
        }
        assert!(run("#!/bin/sh\necho boom >&2\nexit 3\n", "p", 20, full).contains("boom"));
        let deaf = run("#!/bin/sh\necho '{}'\n", &"x".repeat(1 << 20), 20, full);
        assert!(deaf.contains("whole prompt"), "{deaf}");
    }

    // trace:STORY-3120 | ai:codex
    #[test]
    fn diagnostic_retention_is_bounded_independently_of_total_work() {
        let tripped = AtomicBool::new(false);
        let (bytes, total) = collect_bounded_output(
            Box::new(std::io::Cursor::new(b"0123456789")),
            3,
            10,
            &tripped,
        )
        .unwrap();
        assert_eq!(bytes, b"789");
        assert_eq!(total, 10);
        assert!(!tripped.load(SeqCst));
        let (bytes, total) =
            collect_bounded_output(Box::new(std::io::Cursor::new(b"data")), 4, 4, &tripped)
                .unwrap();
        assert_eq!(bytes, b"data");
        assert_eq!(total, 4);
        assert!(!tripped.load(SeqCst));
        let (_, total) =
            collect_bounded_output(Box::new(std::io::Cursor::new(b"overflow")), 3, 4, &tripped)
                .unwrap();
        assert_eq!(total, 5);
        assert!(tripped.load(SeqCst));
    }

    #[test]
    fn codex_large_prompt_echo_is_not_a_findings_overflow_but_stream_budgets_still_refuse() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        passthrough_bwrap(bin.path());
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[("PATH", &path), ("HOME", "/nonexistent")]);
        let runner = RunnerCall {
            agent: vendor(CODEX_SIGN_IN_PROBE.program),
            ..call(checkout.path(), &env)
        };
        script(
            bin.path(),
            CODEX_SIGN_IN_PROBE.program,
            "#!/bin/sh\ncat >&2\nprintf '{\"findings\":[],\"coverage\":[]}\\n'\n",
        );
        let prompt = "x".repeat(200 * 1024);
        assert_eq!(
            runner.run(&prompt).unwrap(),
            "{\"findings\":[],\"coverage\":[]}\n"
        );
        script(
            bin.path(),
            CODEX_SIGN_IN_PROBE.program,
            "#!/bin/sh\ncat >/dev/null\nhead -c 9437184 /dev/zero >&2\nsleep 30\n",
        );
        let error = runner.run("p").unwrap_err().to_string();
        assert!(
            error.contains("stderr exceeded") && error.contains("8388608"),
            "{error}"
        );
        script(
            bin.path(),
            CODEX_SIGN_IN_PROBE.program,
            "#!/bin/sh\ncat >/dev/null\nhead -c 5000000 /dev/zero\nsleep 30\n",
        );
        let error = runner.run("p").unwrap_err().to_string();
        assert!(
            error.contains("stdout exceeded") && error.contains("4194304"),
            "{error}"
        );
        assert_eq!(CODEX_SIGN_IN_PROBE.stderr_budget, None);
    }

    /// A runner that reads stdin to EOF and then waits on an answer gets EOF at
    /// once; one that prompts on the terminal fails at once naming the cause,
    /// both far inside the deadline.
    // trace:BUG-2775 | ai:claude
    #[test]
    fn bug2775_runner_gets_stdin_eof_and_a_prompting_cli_fails_fast() {
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let run = |body: &str| {
            let cmd = script(bin.path(), "runner", body).display().to_string();
            let env = vars(&[("PATH", "/usr/bin:/bin"), (RUNNER_CMD, &cmd)]);
            let runner = RunnerCall {
                deadline: Duration::from_secs(30),
                ..call(checkout.path(), &env)
            };
            let started = Instant::now();
            let res = runner.run("the prompt");
            assert!(started.elapsed() < Duration::from_secs(10), "{res:?}");
            res
        };
        let asks = "#!/bin/sh\nn=$(wc -c)\nread answer && exit 9\necho \"read=$n eof\"\n";
        assert_eq!(run(asks).unwrap().trim(), "read=10 eof");
        let tty = "#!/bin/sh\ncat >/dev/null\nread answer </dev/tty || exit 5\necho answered\n";
        let err = format!("{:#}", run(tty).unwrap_err());
        assert!(
            err.contains("failed (exit status") && err.contains("tty"),
            "{err}"
        );
    }

    /// Re-runs itself in a child test process with SIGPIPE at SIG_DFL, as the
    /// aida binary has it; libtest ignores SIGPIPE and would hide a kill.
    #[test]
    fn s3a_runner_survives_default_sigpipe() {
        // A second, never-matching filter marks the child run.
        const CHILD: &str = "s3a-sigpipe-child";
        if !std::env::args().any(|arg| arg == CHILD) {
            let name = format!("{}::s3a_runner_survives_default_sigpipe", module_path!());
            let name = name.split_once("::").unwrap().1;
            let out = Command::new(std::env::args_os().next().unwrap())
                .args(["--exact", name, CHILD, "--nocapture", "--test-threads=1"])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("1 passed"), "{out:?}");
            return;
        }
        // SAFETY: sets the aida binary's own disposition, in this child process only.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
        let (bin, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let prompt = "x".repeat(200 << 10);
        let noisy = "#!/bin/sh\nhead -c 50000 /dev/zero\nsleep 30\n";
        let cases = [
            ("#!/bin/sh\nexit 0\n", 20, 1024, "whole prompt"),
            ("#!/bin/sh\nsleep 30\n", 1, STDOUT_CAP, "1s deadline"),
            (noisy, 20, 1024, "exceeded its cap"),
        ];
        for (body, secs, stdout_cap, want) in cases {
            let cmd = script(bin.path(), "runner", body).display().to_string();
            let env = vars(&[("PATH", "/usr/bin:/bin"), (RUNNER_CMD, &cmd)]);
            let runner = RunnerCall {
                deadline: Duration::from_secs(secs),
                stdout_cap,
                ..call(checkout.path(), &env)
            };
            let err = runner.run(&prompt).unwrap_err().to_string();
            assert!(err.contains(want), "{want}: {err}");
        }
    }
}
