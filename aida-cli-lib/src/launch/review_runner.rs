// trace:STORY-3120 | ai:claude
//! The one hardened spawn path for `aida review prepare --run-review` runners.
//! Every runner (claude, codex, agy, `AIDA_REVIEW_RUNNER_CMD`) starts in a fresh empty
//! directory with a cleared environment, reads the prompt on stdin, and is killed
//! with its process group at the deadline or when its output exceeds the caps.

use super::review_tuning::{ReviewTuning, BASE_EFFORTS};
use crate::launch::contained::codex_auth;
use crate::vendors::review_runner::{
    AuthRequired, ConfinedAuth, QuotaExceeded, ReviewVendor, AGY_DENY_ALL_SETTINGS,
    AGY_GEMINI_API_KEY_SETTINGS, CODEX_SIGN_IN_PROBE,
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

/// The deadline stopped the runner or prevented it from starting.
// trace:STORY-3202 | ai:claude
#[derive(Debug)]
pub(crate) struct DeadlineExceeded(pub Duration);

impl std::fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keeps fractions, so a 200 ms allowance reads "200ms". trace:BUG-2904 | ai:claude
        write!(f, "review runner exceeded its {:?} deadline", self.0)
    }
}

impl std::error::Error for DeadlineExceeded {}

/// The caller's flag ended the run, or kept it from starting.
// trace:STORY-3966 | ai:claude
#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the caller cancelled the run")
    }
}

impl std::error::Error for Cancelled {}

/// [`Cancelled`] once the flag is set.
// trace:STORY-3966 | ai:claude
pub(crate) fn not_cancelled(cancel: Option<&AtomicBool>) -> Result<()> {
    match cancel {
        Some(flag) if flag.load(SeqCst) => Err(Cancelled.into()),
        _ => Ok(()),
    }
}

/// The runner exited with a non-zero status; typed so callers classify transient
/// exits without matching formatted prose.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug)]
pub(crate) struct RunnerExitFailure {
    pub status: String,
    pub stream: &'static str,
    pub detail: String,
}

impl std::fmt::Display for RunnerExitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "review runner failed ({}); {}: {}",
            self.status, self.stream, self.detail
        )
    }
}

impl std::error::Error for RunnerExitFailure {}

pub(crate) const STDOUT_CAP: usize = 4 << 20;
/// `codex exec` echoes the full stdin prompt banner to stderr before emitting
/// its JSON output on stdout, so `STDERR_CAP` must accommodate multi-file
/// batches with full target files, package manifests, and CodeGraph AST slices.
// trace:TASK-3972 | ai:antigravity
pub(crate) const STDERR_CAP: usize = 1 << 20;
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

#[cfg(test)]
thread_local! {
    static BEFORE_RETRY_WAIT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
    static PROBE_EXIT_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    pub(super) static BEFORE_SANDBOX_START: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

// trace:STORY-3966 | ai:codex
fn spawn_with_deadline(
    cmd: &mut Command,
    end: Instant,
    cancel: Option<&AtomicBool>,
    limit: Duration,
) -> Result<std::process::Child> {
    // trace:STORY-3966 | ai:claude
    not_cancelled(cancel)?;
    ensure!(Instant::now() < end, DeadlineExceeded(limit));
    let mut result = cmd.spawn();
    for _ in 0..5 {
        if !matches!(&result, Err(e) if e.raw_os_error() == Some(libc::ETXTBSY)) {
            break;
        }
        #[cfg(test)]
        BEFORE_RETRY_WAIT.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook();
            }
        });
        let left = end.saturating_duration_since(Instant::now());
        std::thread::sleep(Duration::from_millis(50).min(left));
        not_cancelled(cancel)?;
        if Instant::now() >= end {
            return Err(DeadlineExceeded(limit).into());
        }
        result = cmd.spawn();
    }
    result.map_err(Into::into)
}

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
    /// Time already spent on this runner's preflight, shared by its passes: a
    /// pass may take `deadline` less this. Work between the preflight and the
    /// pass is not counted, as later passes start long after the preflight.
    // trace:STORY-3966 | ai:codex
    pub sign_in_elapsed: Option<Duration>,
    /// Model and effort, already validated by `review_tuning::resolve`.
    pub tuning: ReviewTuning,
}

/// What one run may add to a [`RunnerCall`], and what it reports back even when
/// it fails. The default adds nothing.
// trace:STORY-3966 | ai:claude
#[derive(Default)]
pub(crate) struct RunGuard<'a> {
    /// Ends the run as its deadline would, and the descendants that left the
    /// vendor's group with it.
    pub cancel: Option<&'a AtomicBool>,
    /// End a vendor without bubblewrap when the thread that started it is gone.
    pub die_with_parent: bool,
    /// Folders besides the checkout that may hold neither the program nor the
    /// vendor's sign-in; canonical paths.
    pub forbidden: Vec<PathBuf>,
    /// Redact a secret in its JSON-escaped forms too.
    pub all_forms: bool,
    /// Sign-in values staged for this run, for the caller's own redaction.
    pub secrets: Vec<String>,
    /// The file that was started; `None` when nothing was.
    pub program: Option<PathBuf>,
    /// The stream a failed run's explanation came from.
    pub stream: Option<&'static str>,
}

/// What a vendor said before its run about being signed in.
// trace:STORY-3966 | ai:claude
#[derive(Debug)]
pub(crate) enum SignIn {
    /// Nothing to ask: another vendor, the custom program, or an API key.
    NotNeeded,
    SignedIn,
    SignedOut(AuthRequired),
    /// Not within the limit.
    NoAnswer,
    /// No usable answer, also where the probe was refused or cancelled.
    Unclear(anyhow::Error),
}

/// A started vendor. Where the run returns or panics before its own kill, it is
/// killed and reaped here: its starting thread must outlive it.
// trace:STORY-3966 | ai:claude
struct Started {
    child: std::process::Child,
    killed: bool,
}

impl Drop for Started {
    fn drop(&mut self) {
        if !self.killed {
            // SAFETY: kill(2) on the runner's own, still unreaped, process group.
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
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
        self.find_on_path(agent.program, &[])
    }

    /// Resolve `agent`'s binary on `PATH`, skipping untrusted shims while
    /// preserving typed resolution errors from a trusted installation (such as
    /// a Codex npm wrapper whose native platform binary is missing).
    // trace:TASK-3972 | ai:antigravity
    pub(crate) fn resolve_vendor_on_path(&self, agent: &ReviewVendor) -> Result<Option<PathBuf>> {
        let roots = self.forbidden_writable_roots(&[])?;
        let mut trusted_dir_err = None;
        let mut untrusted_dir_err = None;
        for dir in std::env::split_paths(self.var("PATH").unwrap_or_default()) {
            let candidate = dir.join(agent.program);
            if !candidate.is_absolute() || !candidate.is_file() {
                continue;
            }
            let dir_untrusted = is_dir_untrusted(&dir, &roots);
            match self.validate_program_candidate(&candidate, &[]) {
                Ok(real) => return Ok(Some(real)),
                Err(e) if dir_untrusted => {
                    if untrusted_dir_err.is_none() {
                        untrusted_dir_err = Some(e);
                    }
                }
                Err(e) => {
                    if trusted_dir_err.is_none() {
                        trusted_dir_err = Some(e);
                    }
                }
            }
        }
        match trusted_dir_err.or(untrusted_dir_err) {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    fn find_on_path(&self, program: &str, extra: &[PathBuf]) -> Option<PathBuf> {
        std::env::split_paths(self.var("PATH").unwrap_or_default())
            .map(|dir| dir.join(program))
            .filter(|p| p.is_absolute() && p.is_file())
            .find_map(|p| self.validate_program_candidate(&p, extra).ok())
    }

    /// Writable roots that must never host a review runner executable: the
    /// checkout under review, its git common-dir if linked, and any explicit
    /// writable lane/temp/cache roots in `parent_env`, plus the caller's `extra`.
    // trace:TASK-3972 | ai:antigravity
    fn forbidden_writable_roots(&self, extra: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let checkout = self.checkout.canonicalize()?;
        let mut roots = vec![checkout.clone()];
        roots.extend_from_slice(extra);
        // If `checkout/.git` is a linked-worktree pointer file, forbid its gitdir too.
        let dot_git = checkout.join(".git");
        if dot_git.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&dot_git) {
                if let Some(rest) = raw.trim().strip_prefix("gitdir:") {
                    let p = Path::new(rest.trim());
                    let abs = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        checkout.join(p)
                    };
                    roots.push(resolved(&abs));
                }
            }
        }
        for key in [
            "XDG_RUNTIME_DIR",
            "XDG_CACHE_HOME",
            "CARGO_TARGET_DIR",
            "PWD",
        ] {
            if let Some(val) = self.var(key) {
                let p = Path::new(val);
                if p.is_absolute() {
                    let r = resolved(p);
                    if !roots.contains(&r) {
                        roots.push(r);
                    }
                }
            }
        }
        Ok(roots)
    }

    /// Validate a candidate runner path and resolve any npm `@openai/codex/bin/codex.js`
    /// wrapper to its canonical native ELF executable via `codex_auth::resolve_native_program`.
    /// Refuses relative paths, non-regular files, group- or world-writable files
    /// or ancestors (at any depth, allowing only root-owned sticky higher
    /// ancestors such as `/tmp`), foreign-owned directories/files, and any path
    /// (before or after symlink/wrapper resolution) inside the checkout or any
    /// writable lane/temp root.
    // trace:TASK-3972 | ai:antigravity
    fn validate_program_candidate(&self, path: &Path, extra: &[PathBuf]) -> Result<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        ensure!(path.is_absolute(), "{RUNNER_CMD} must be an absolute path");
        let roots = self.forbidden_writable_roots(extra)?;
        let checkout = &roots[0];
        let check_outside_roots = |candidate: &Path| -> Result<()> {
            ensure!(
                !candidate.starts_with(checkout),
                "review runner must live outside the checkout"
            );
            for root in roots.iter().skip(1) {
                ensure!(
                    !candidate.starts_with(root),
                    "review runner must live outside writable root: {}",
                    root.display()
                );
            }
            Ok(())
        };
        if let Some(parent) = path.parent() {
            check_outside_roots(&resolved(parent))?;
        }
        let real = path.canonicalize().context("review runner not found")?;
        check_outside_roots(&real)?;
        let orig_md = std::fs::metadata(&real).context("review runner not found")?;
        ensure!(orig_md.is_file(), "review runner must be a regular file");
        validate_path_ancestors(path)?;
        validate_leaf_mode(&real, &orig_md)?;
        validate_path_ancestors(&real)?;
        let real = codex_auth::resolve_native_program(&real)?;
        let md = std::fs::metadata(&real).context("review runner not found")?;
        ensure!(md.is_file(), "review runner must be a regular file");
        check_outside_roots(&real)?;
        validate_leaf_mode(&real, &md)?;
        validate_path_ancestors(&real)?;
        Ok(real)
    }

    /// Which subscription login the operator has for `agent`: a file on disk
    /// (`~/.claude/.credentials.json` for Claude, `~/.codex/auth.json` for Codex,
    /// `~/.gemini/antigravity-cli/antigravity-oauth-token` for Antigravity), or
    /// only the keyring marker `~/.config/antigravity/credential-user-scope`,
    /// which counts as a login only when its token was staged for the call.
    /// When a usable login is present, pay-per-token API key env vars
    /// (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`,
    /// `CODEX_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`) are not forwarded
    /// so the CLI uses the operator's subscription instead of billing an API
    /// key separately.
    // trace:TASK-3972 | ai:antigravity+claude
    fn subscription_login(&self, agent: &ReviewVendor) -> Login {
        let Some(home) = aida_core::home::home_in(&|key| self.var(key).map(PathBuf::from))
            .filter(|h| h.is_absolute())
        else {
            return Login::None;
        };
        let non_empty_file =
            |p: PathBuf| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0);
        if let Some(auth) = &agent.confined_auth {
            let dir = match auth.dir_env.and_then(|key| self.var(key)) {
                Some(d) => PathBuf::from(d),
                None => home.join(auth.dir),
            };
            if let Some(cred_file) = auth.files.first() {
                if non_empty_file(dir.join(cred_file)) {
                    return Login::File;
                }
            }
            if let Some((_, _, scope_rel)) = auth.keyring_fallback {
                if non_empty_file(home.join(scope_rel)) {
                    return Login::KeyringMarker;
                }
            }
            Login::None
        } else {
            let claude_dir = self
                .var("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            match non_empty_file(claude_dir.join(".credentials.json")) {
                true => Login::File,
                false => Login::None,
            }
        }
    }

    /// Scrub any credential or secret environment value from `self.parent_env`
    /// plus any staged keyring or auth-file secret values in `extra_secrets`
    /// so vendor stderr or quota messages never leak secrets.
    // trace:TASK-3972 STORY-3765 | ai:antigravity
    pub(crate) fn redact_credentials_in_env(
        parent_env: &[(OsString, OsString)],
        text: &str,
    ) -> String {
        let mut out = text.to_owned();
        for secret in Self::env_secrets(parent_env) {
            out = out.replace(&secret, "[REDACTED]");
        }
        out
    }

    /// The credential and secret values in `parent_env`: the one list every
    /// redaction uses.
    // trace:TASK-3972 STORY-3765 STORY-3966 | ai:antigravity+claude
    pub(crate) fn env_secrets(parent_env: &[(OsString, OsString)]) -> Vec<String> {
        let mut out = Vec::new();
        for (key, value) in parent_env {
            let k = key.to_string_lossy();
            let upper = k.to_ascii_uppercase();
            let is_secret_key = upper.ends_with("_KEY")
                || upper.ends_with("_TOKEN")
                || upper.ends_with("_SECRET")
                || upper.ends_with("_PASSWORD")
                || upper.ends_with("_CREDENTIAL")
                || upper.ends_with("_GRANT");
            if is_secret_key {
                let v = value.to_string_lossy();
                if v.len() >= 4 {
                    out.push(v.into_owned());
                }
            }
        }
        out
    }

    // trace:TASK-3972 | ai:antigravity
    fn redact_credentials_with(&self, text: &str, extra_secrets: &[String]) -> String {
        let mut out = Self::redact_credentials_in_env(self.parent_env, text);
        for secret in extra_secrets {
            if secret.len() >= 4 && out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[REDACTED]");
            }
        }
        out
    }

    /// `text` without any form of the same secrets, and how many places were
    /// replaced.
    // trace:STORY-3966 | ai:claude
    pub(crate) fn redact_all_forms(&self, text: &str, extra_secrets: &[String]) -> (String, u64) {
        let mut secrets = Self::env_secrets(self.parent_env);
        secrets.extend_from_slice(extra_secrets);
        super::vendor_redact::redact_all_forms(text, &secrets)
    }

    /// Stage a keyring-backed OAuth token into `stage_dir` (`0600`) when the
    /// file-backed token (`files[0]`) is absent on disk and the vendor's desktop
    /// keyring scope marker exists under `home`. Returns both the staged file
    /// path and the raw secret bytes so diagnostics can redact them.
    // trace:TASK-3972 | ai:antigravity
    fn stage_keyring_auth(
        &self,
        home: &Path,
        auth: &ConfinedAuth,
        source: &Path,
        file: &str,
        stage_dir: &Path,
    ) -> Option<(PathBuf, Vec<u8>)> {
        let (service, username, scope_rel) = auth.keyring_fallback?;
        if auth.files.first().copied() != Some(file) {
            return None;
        }
        let disk_path = source.join(file);
        if std::fs::metadata(&disk_path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return None;
        }
        if !std::fs::metadata(home.join(scope_rel)).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return None;
        }
        #[cfg(test)]
        let helper = tests::KEYRING_HELPER.with(|h| h.borrow().clone());
        #[cfg(not(test))]
        let helper: Option<PathBuf> = None;
        let secret = run_keyring_helper(
            helper.as_deref().unwrap_or(Path::new("/usr/bin/python3")),
            stage_dir,
            self.parent_env,
            service,
            username,
            KEYRING_DEADLINE,
            KEYRING_SECRET_CAP,
        )?;
        let staged = stage_dir.join(file);
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)
            .ok()?;
        f.write_all(&secret).ok()?;
        Some((staged, secret))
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
        stage_dir: Option<&Path>,
        extra_secrets: &mut Vec<String>,
        extra: &[PathBuf],
    ) -> Result<Command> {
        let label = self.label();
        let bwrap = self.find_on_path("bwrap", extra).with_context(|| {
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
            let source = match auth.dir_env.and_then(|key| self.var(key)) {
                Some(dir) => PathBuf::from(dir),
                None => home.join(auth.dir),
            };
            // The auth source is the operator's own vendor config ($CODEX_HOME or
            // ~/<dir>), never a repo-controlled path: a checkout-resident one
            // (directly, or through a symlinked file) is refused, so the change
            // under review cannot supply the vendor's config.toml.
            // trace:BUG-2783 | ai:claude
            // No `..`: under a missing ancestor it would escape `resolved`.
            let plain = !(source.components()).any(|c| c == std::path::Component::ParentDir);
            ensure!(
                source.is_absolute() && plain,
                "the confined {label} review runner needs an absolute {} directory without `..`",
                auth.dir_env.unwrap_or(auth.dir)
            );
            let sources =
                std::iter::once(source.clone()).chain(auth.files.iter().map(|f| source.join(f)));
            for path in sources {
                let real = resolved(&path);
                // trace:STORY-3966 | ai:claude
                let matched = match real.starts_with(&checkout) {
                    true => Some("the checkout under review".to_owned()),
                    false => (extra.iter().find(|root| real.starts_with(root)))
                        .map(|root| root.display().to_string()),
                };
                if let Some(folder) = matched {
                    bail!(
                        "the {label} review runner's auth source {} lies inside {folder}; it \
                         must be your own vendor config outside the repository",
                        path.display()
                    );
                }
            }
            let target = home.join(auth.dir);
            for file in auth.files {
                let src = if let Some((staged, secret_bytes)) = stage_dir
                    .and_then(|dir| self.stage_keyring_auth(&home, auth, &source, file, dir))
                {
                    collect_secret_tokens_from_bytes(&secret_bytes, extra_secrets);
                    staged
                } else {
                    let disk = source.join(file);
                    if auth.files.first().copied() == Some(file) {
                        if let Ok(raw) = read_bounded_file(&disk, KEYRING_SECRET_CAP) {
                            collect_secret_tokens_from_bytes(&raw, extra_secrets);
                        }
                    }
                    disk
                };
                cmd.arg("--ro-bind-try").arg(src).arg(target.join(file));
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
    /// `OPENAI_API_KEY` or `CODEX_API_KEY`, which `codex login status` does not
    /// count, and an inconclusive check, which only warns.
    // trace:TASK-3955 STORY-3966 | ai:claude
    // trace:TASK-3972 | ai:antigravity
    // trace:STORY-3966 | ai:codex
    pub(crate) fn sign_in_check(&mut self, limit: Duration) -> Result<()> {
        let started = Instant::now();
        let cutoff = started + limit.min(self.deadline);
        // The same folders as the run itself refuses.
        let mut guard = RunGuard {
            forbidden: super::vendor_run::start_repository(&std::env::current_dir()?)?,
            ..RunGuard::default()
        };
        match self.sign_in_state(limit, Some(cutoff), &mut guard) {
            SignIn::NotNeeded | SignIn::SignedIn => {}
            SignIn::SignedOut(_) => {
                bail!("codex is not signed in: run `codex login`, then retry the review");
            }
            SignIn::NoAnswer => bail!(
                "codex did not answer its sign-in check within {}s; run `codex login status` \
                 to see why, or `codex login` to sign in",
                limit.as_secs()
            ),
            // Inconclusive (an older codex without `login status`, say): the
            // review's own run reports any real failure.
            SignIn::Unclear(e) => {
                eprintln!("run review: codex sign-in check was inconclusive ({e:#}); continuing");
            }
        }
        self.sign_in_elapsed = Some(started.elapsed());
        Ok(())
    }

    /// The part of [`Self::sign_in_check`] that asks, and prints nothing.
    /// `guard` is the probe's own; its secrets count also when this fails.
    // trace:STORY-3966 | ai:claude
    pub(crate) fn sign_in_state(
        &self,
        limit: Duration,
        cutoff: Option<Instant>,
        guard: &mut RunGuard<'_>,
    ) -> SignIn {
        let codex = self
            .vendor()
            .is_some_and(|v| v.program == CODEX_SIGN_IN_PROBE.program);
        // A keyring marker alone is no login here: nothing is staged for the probe.
        // trace:TASK-3972 | ai:claude
        let has_sub = self
            .vendor()
            .is_some_and(|v| self.subscription_login(v) == Login::File);
        if !codex
            || (!has_sub
                && (self.var("OPENAI_API_KEY").is_some() || self.var("CODEX_API_KEY").is_some()))
        {
            return SignIn::NotNeeded;
        }
        let probe = RunnerCall {
            agent: Some(&CODEX_SIGN_IN_PROBE),
            pass: "sign-in check",
            deadline: limit,
            stdout_cap: STDERR_CAP,
            // A caller's smaller cap is meant for its run, not for this answer.
            stderr_cap: STDERR_CAP,
            tuning: ReviewTuning::default(),
            ..*self
        };
        // trace:STORY-3966 | ai:codex
        guard.all_forms = true;
        match probe.run_guarded("", cutoff, guard) {
            Ok(_) => SignIn::SignedIn,
            Err(e) if e.is::<DeadlineExceeded>() => SignIn::NoAnswer,
            Err(e) => match e.downcast::<AuthRequired>() {
                Ok(signed_out) => SignIn::SignedOut(signed_out),
                Err(e) => SignIn::Unclear(e),
            },
        }
    }

    /// Refuse, before any review work, a confined vendor whose bubblewrap
    /// sandbox cannot start here: `true` is run through the very `confined`
    /// command the review would use. Only the message changes; the sandbox is
    /// never skipped, so a failed check refuses the review. Vendors that run
    /// unconfined and `AIDA_REVIEW_RUNNER_CMD` pass.
    // trace:TASK-3670 | ai:claude
    pub(crate) fn sandbox_check(&self, limit: Duration) -> Result<()> {
        let forbidden = super::vendor_run::start_repository(&std::env::current_dir()?)?;
        self.sandbox_check_outside(limit, &forbidden, None)
    }

    /// [`Self::sandbox_check`] that also takes no bwrap from `extra`.
    // trace:STORY-3966 | ai:claude
    pub(crate) fn sandbox_check_outside(
        &self,
        limit: Duration,
        extra: &[PathBuf],
        cutoff: Option<Instant>,
    ) -> Result<()> {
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
        let mut ignored_secrets = Vec::new();
        let mut cmd = self.confined(None, &probe, path, None, &mut ignored_secrets, extra)?;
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
        // trace:STORY-3966 | ai:claude
        #[cfg(test)]
        let exit_now = || PROBE_EXIT_NOW.take().unwrap_or_else(Instant::now);
        #[cfg(not(test))]
        let exit_now = Instant::now;
        #[cfg(test)]
        BEFORE_SANDBOX_START.with_borrow_mut(|hook| hook.as_mut().map(|hook| hook()));
        let started = Instant::now();
        let end = started + limit;
        // trace:STORY-3966 | ai:codex
        let end = cutoff.map_or(end, |cutoff| cutoff.min(end));
        let mut child = match spawn_with_deadline(&mut cmd, end, None, limit) {
            Ok(child) => child,
            Err(error) if error.is::<DeadlineExceeded>() => {
                return Err(refused("did not start in time on this system"))
            }
            Err(_) => return Err(refused("could not start on this system")),
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) if exit_now() < end => break status,
                Ok(None) if Instant::now() < end => std::thread::sleep(POLL),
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
    /// file, group- or world-writable (file or ancestor), or inside the
    /// checkout or any writable lane/temp root. Walks `PATH` skipping any
    /// planted checkout-resident or writable shim earlier on `PATH`, and reuses
    /// `codex_auth::resolve_native_program` so an npm `@openai/codex/bin/codex.js`
    /// wrapper resolves deterministically to its bundled native ELF binary
    /// before bubblewrap binds it.
    // trace:TASK-3972 | ai:antigravity
    pub(crate) fn program(&self) -> Result<PathBuf> {
        self.program_outside(&[])
    }

    /// [`Self::program`] that also refuses a program inside `extra`.
    // trace:STORY-3966 | ai:claude
    pub(crate) fn program_outside(&self, extra: &[PathBuf]) -> Result<PathBuf> {
        match (self.var(RUNNER_CMD), self.agent) {
            (Some(cmd), _) => self.validate_program_candidate(Path::new(cmd), extra),
            (None, Some(agent)) => {
                let roots = self.forbidden_writable_roots(extra)?;
                let mut trusted_dir_err = None;
                let mut untrusted_dir_err = None;
                for dir in std::env::split_paths(self.var("PATH").unwrap_or_default()) {
                    let candidate = dir.join(agent.program);
                    if !candidate.is_absolute() || !candidate.is_file() {
                        continue;
                    }
                    let dir_untrusted = is_dir_untrusted(&dir, &roots);
                    match self.validate_program_candidate(&candidate, extra) {
                        Ok(real) => return Ok(real),
                        Err(e) if dir_untrusted => {
                            if untrusted_dir_err.is_none() {
                                untrusted_dir_err = Some(e);
                            }
                        }
                        Err(e) => {
                            if trusted_dir_err.is_none() {
                                trusted_dir_err = Some(e);
                            }
                        }
                    }
                }
                match trusted_dir_err.or(untrusted_dir_err) {
                    Some(e) => Err(e),
                    None => bail!("{} not found on PATH", agent.program),
                }
            }
            (None, None) => bail!("--run-review needs --agent <claude|codex|agy> or {RUNNER_CMD}"),
        }
    }

    fn checked_program(&self, path: &Path) -> Result<PathBuf> {
        let real = path.canonicalize().context("review runner not found")?;
        ensure!(real.is_file(), "review runner must be a regular file");
        let inside = real.starts_with(self.checkout.canonicalize()?);
        ensure!(!inside, "review runner must live outside the checkout");
        Ok(real)
    }

    /// Run the runner on `prompt` and return its stdout. Resolves the admitted
    /// executable once, carries that exact path into spawn, and records it for
    /// `run_with_program`. A spawn failure, overrun or non-zero exit is an error.
    /// An unread prompt is detected only when it exceeds the pipe buffer (about
    /// 64 KiB); a runner that exits before reading a smaller prompt fails only
    /// on its own exit status or output.
    pub(crate) fn run(&self, prompt: &str) -> Result<String> {
        self.run_until(prompt, None)
    }

    /// [`Self::run`] that also never spawns at or after `cutoff`, nor accepts a
    /// result then: the countdown starts before preparation, not after it.
    /// Shares the vendor-run checks and passes review text through unchanged.
    // trace:BUG-2904 | ai:claude
    // trace:STORY-3966 | ai:claude
    // trace:STORY-3966 | ai:codex
    pub(crate) fn run_until(&self, prompt: &str, cutoff: Option<Instant>) -> Result<String> {
        super::vendor_run::run_review(self, prompt, cutoff)
    }

    /// The one start of a vendor: [`Self::run_until`] under what `guard` adds.
    // trace:STORY-3966 | ai:claude
    pub(super) fn run_guarded(
        &self,
        prompt: &str,
        cutoff: Option<Instant>,
        guard: &mut RunGuard<'_>,
    ) -> Result<String> {
        crate::forwarded_signals::discover(self.checkout);
        let RunGuard {
            cancel,
            die_with_parent,
            forbidden,
            all_forms,
            secrets: extra_secrets,
            program: started,
            stream: said_on,
        } = guard;
        let expired = || cutoff.is_some_and(|end| Instant::now() >= end);
        let program = self.program_outside(forbidden)?;
        let vendor = self.vendor();
        let workdir = tempfile::tempdir()?;
        let auth_stage = tempfile::tempdir()?;
        let mut cmd = match vendor.and_then(|agent| agent.confined_auth.as_ref()) {
            Some(auth) => self.confined(
                Some(auth),
                &program,
                &program,
                Some(auth_stage.path()),
                extra_secrets,
                forbidden,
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
        // bubblewrap does the same itself (--die-with-parent).
        // trace:STORY-3966 | ai:claude
        #[cfg(target_os = "linux")]
        if *die_with_parent && !vendor.is_some_and(|agent| agent.confined_auth.is_some()) {
            let parent = std::process::id() as libc::pid_t;
            // SAFETY: prctl(2) and getppid(2) are async-signal-safe and touch
            // only the child. The second call covers a parent gone before the first.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let auth = vendor.map_or(&[][..], |agent| agent.auth);
        // A keyring marker counts as a login only when its token was staged for
        // THIS call; otherwise the exported key is passed on. trace:TASK-3972 | ai:claude
        let staged = vendor
            .and_then(|agent| agent.confined_auth.as_ref())
            .and_then(|auth| auth.files.first())
            .is_some_and(|file| auth_stage.path().join(file).is_file());
        let login = vendor.map_or(Login::None, |agent| self.subscription_login(agent));
        let has_subscription = login == Login::File || (login == Login::KeyringMarker && staged);
        let is_billed_api_key = |k: &str| {
            matches!(
                k,
                "ANTHROPIC_API_KEY"
                    | "ANTHROPIC_AUTH_TOKEN"
                    | "OPENAI_API_KEY"
                    | "CODEX_API_KEY"
                    | "GEMINI_API_KEY"
                    | "GOOGLE_API_KEY"
            )
        };
        fn canonical(k: &str) -> &str {
            match k {
                "CODEX_API_KEY" => "OPENAI_API_KEY",
                "GOOGLE_API_KEY" => "GEMINI_API_KEY",
                other => other,
            }
        }
        // Names only, never a value: the line and the error hint show which
        // exported key the vendor does not get, or gets because no login was read.
        let exported: Vec<_> = (self.parent_env.iter())
            .map(|(k, _)| k.to_string_lossy())
            .filter(|k| is_billed_api_key(k) && auth.contains(&canonical(k)))
            .filter(|k| self.var(k).is_some())
            .collect();
        let mut key_hint = None;
        // The sign-in probe is no review call of its own: one line per call.
        let probe = self.pass == "sign-in check";
        if let (Some(agent), false) = (vendor, exported.is_empty() || probe) {
            let (names, program) = (exported.join(", "), agent.program);
            if has_subscription {
                let hint = format!(
                    "{names} set but not passed on: {program} uses its subscription login instead"
                );
                key_notice(&hint);
                key_hint = Some(hint);
            } else if login == Login::KeyringMarker {
                key_notice(&format!(
                    "{program}'s subscription login could not be read, so {names} is used \
                     instead (billed per token)"
                ));
            }
        }
        for (key, value) in self.parent_env {
            let k = &*key.to_string_lossy();
            let route = PROXY_ENV.iter().any(|p| p.eq_ignore_ascii_case(k));
            let allow_auth = auth.contains(&k) && !(has_subscription && is_billed_api_key(k));
            if BASE_ENV.contains(&k) || route || k.starts_with("LC_") || allow_auth {
                cmd.env(key, value);
            }
        }
        // Standard API key synonym mapping (only when no subscription login is present):
        // CODEX_API_KEY -> OPENAI_API_KEY and GOOGLE_API_KEY -> GEMINI_API_KEY.
        // trace:TASK-3972 | ai:antigravity
        if !has_subscription {
            if auth.contains(&"OPENAI_API_KEY") && self.var("OPENAI_API_KEY").is_none() {
                if let Some(val) = self.var("CODEX_API_KEY") {
                    cmd.env("OPENAI_API_KEY", val);
                }
            }
            if auth.contains(&"GEMINI_API_KEY") && self.var("GEMINI_API_KEY").is_none() {
                if let Some(val) = self.var("GOOGLE_API_KEY") {
                    cmd.env("GEMINI_API_KEY", val);
                }
            }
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
        let use_gemini_api_key = !has_subscription
            && (self.var("GEMINI_API_KEY").is_some() || self.var("GOOGLE_API_KEY").is_some());
        cmd.args(vendor.map_or_else(Vec::new, |agent| {
            let mut argv = agent.argv_with(model, effort);
            if use_gemini_api_key {
                if let Some(slot) = argv.iter_mut().find(|a| *a == AGY_DENY_ALL_SETTINGS) {
                    *slot = AGY_GEMINI_API_KEY_SETTINGS.to_owned();
                }
            }
            if let Some(flag) = agent.print_timeout {
                argv.insert(0, format!("{flag}={}s", print_timeout(self.deadline)));
            }
            argv
        }));
        not_cancelled(*cancel)?;
        if expired() {
            return Err(DeadlineExceeded(self.deadline).into());
        }
        let deadline = Instant::now() + self.deadline;
        let deadline = cutoff.map_or(deadline, |end| end.min(deadline));
        let child =
            spawn_with_deadline(&mut cmd, deadline, *cancel, self.deadline).map_err(|error| {
                match error.downcast::<std::io::Error>() {
                    Ok(error) => anyhow!(error).context(format!("spawn {}", program.display())),
                    Err(error) => error,
                }
            })?;
        let mut running = Started {
            child,
            killed: false,
        };
        let child = &mut running.child;
        *started = Some(program.clone());
        let group = child.id() as libc::pid_t;
        let pipes = pipe_ids([
            child.stdin.as_ref().map(|p| p.as_raw_fd()),
            child.stdout.as_ref().map(|p| p.as_raw_fd()),
            child.stderr.as_ref().map(|p| p.as_raw_fd()),
        ]);
        let tripped = Arc::new(AtomicBool::new(false));
        let capped = |stream: Option<Box<dyn Read + Send>>, cap: usize| {
            let (tripped, stream) = (Arc::clone(&tripped), stream.context("runner pipe")?);
            Ok::<_, anyhow::Error>(std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stream.take(cap as u64 + 1).read_to_end(&mut buf);
                tripped.fetch_or(buf.len() > cap, SeqCst);
                buf
            }))
        };
        let out = capped(
            child.stdout.take().map(|s| Box::new(s) as _),
            self.stdout_cap,
        )?;
        let err = capped(
            child.stderr.take().map(|s| Box::new(s) as _),
            self.stderr_cap,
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
                // trace:STORY-3966 | ai:codex
                let now = Instant::now();
                #[cfg(test)]
                let now = PROBE_EXIT_NOW.take().unwrap_or(now);
                break !probe || now < deadline;
            }
            let stop = tripped.load(SeqCst) || not_cancelled(*cancel).is_err();
            if stop || Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let finished = finished && !expired();
        // On cancel also the descendants that left the group, listed before the
        // kill takes away the parents they are found by. trace:STORY-3966 | ai:claude
        let cancelled = not_cancelled(*cancel);
        let escaping = match &cancelled {
            Ok(()) => Vec::new(),
            Err(_) => crate::exit_signal::collect_process_tree(group as u32),
        };
        // Kill the whole group: stragglers would hold the pipes open. The group
        // is the runner's own and still unreaped.
        crate::forwarded_signals::signal_child_tree(
            group as u32,
            &escaping,
            libc::SIGKILL,
            if probe { "" } else { "review-cleanup" },
        );
        running.killed = true;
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
            cancelled?;
            bail!("review runner left descendants holding its pipes: {found}{leaked}");
        }
        let wrote = writer
            .join()
            .map_err(|_| anyhow!("stdin writer panicked"))?;
        let stdout = out.join().map_err(|_| anyhow!("stdout reader panicked"))?;
        let stderr = err.join().map_err(|_| anyhow!("stderr reader panicked"))?;
        cancelled?;
        let (out_cap, err_cap) = (self.stdout_cap, self.stderr_cap);
        ensure!(
            !tripped.load(SeqCst),
            "review runner output exceeded its cap ({out_cap} bytes stdout, {err_cap} stderr)"
        );
        if !finished {
            return Err(DeadlineExceeded(self.deadline).into());
        }
        // trace:STORY-3202 | ai:claude
        // A signed-out claude says so on stdout, with stderr empty; stdout is
        // read only then, so review text cannot pass for a sign-in failure.
        // Redact secrets on the full output BEFORE truncating to `STDERR_TAIL`
        // or extracting bounded quota detail so a secret split across the tail
        // boundary cannot leak. trace:TASK-3958 TASK-3972 | ai:antigravity
        let redact = |text: &str| match all_forms {
            true => self.redact_all_forms(text, extra_secrets).0,
            false => self.redact_credentials_with(text, extra_secrets),
        };
        let redacted_stderr = redact(&String::from_utf8_lossy(&stderr));
        let redacted_stdout = redact(&String::from_utf8_lossy(&stdout));
        let (stream, said) = runner_said(redacted_stderr.as_bytes(), redacted_stdout.as_bytes());
        *said_on = Some(stream);
        let failed_auth = |a: &&ReviewVendor| {
            a.auth_failed(&stderr) || (stream == "stdout" && a.auth_failed(&stdout))
        };
        if let Some(agent) = vendor.filter(|a| !status.success() && failed_auth(a)) {
            return Err(AuthRequired {
                vendor: agent.program,
                stderr: said,
                sign_in: agent.sign_in,
                confined: agent.confined_auth.is_some(),
                key_hint,
            }
            .into());
        }
        // trace:TASK-3972 | ai:antigravity
        if let Some((agent, detail)) = vendor.filter(|_| !status.success()).and_then(|a| {
            a.quota_failed(redacted_stderr.as_bytes())
                .or_else(|| {
                    (stream == "stdout")
                        .then(|| a.quota_failed(redacted_stdout.as_bytes()))
                        .flatten()
                })
                .map(|d| (a, redact(&d)))
        }) {
            return Err(QuotaExceeded {
                vendor: agent.program,
                detail,
                pass: self.pass.to_owned(),
                key_hint,
            }
            .into());
        }
        if !status.success() {
            return Err(RunnerExitFailure {
                status: status.to_string(),
                stream,
                detail: said,
            }
            .into());
        }
        wrote.context("review runner did not read the whole prompt")?;
        let text = String::from_utf8(stdout).context("review runner output is not UTF-8")?;
        LAST_EXECUTED_PROGRAM.with(|slot| *slot.borrow_mut() = Some(program));
        Ok(text)
    }

    /// Run `self.run(prompt)` and return `(stdout, executed_program_path)` from
    /// the exact executable path passed to `spawn` (TASK-3972 AC2).
    // trace:TASK-3972 | ai:antigravity
    pub(crate) fn run_with_program(&self, prompt: &str) -> Result<(String, PathBuf)> {
        self.run_with_program_until(prompt, None)
    }

    pub(crate) fn run_with_program_until(
        &self,
        prompt: &str,
        cutoff: Option<Instant>,
    ) -> Result<(String, PathBuf)> {
        LAST_EXECUTED_PROGRAM.with(|slot| *slot.borrow_mut() = None);
        let out = self.run_until(prompt, cutoff)?;
        let program = LAST_EXECUTED_PROGRAM
            .with(|slot| slot.borrow_mut().take())
            .context("executed runner program path was not recorded")?;
        Ok((out, program))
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
pub(crate) fn stderr_tail(stderr: &[u8]) -> String {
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

/// Wall-clock deadline and stdout cap for the isolated keyring helper.
// trace:TASK-3972 | ai:antigravity
const KEYRING_DEADLINE: Duration = Duration::from_secs(5);
const KEYRING_SECRET_CAP: usize = 64 * 1024;

thread_local! {
    static LAST_EXECUTED_PROGRAM: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Current process's user-private primary group id, if and only if the primary
/// group is named after the current user, has no supplementary members, and no
/// other local account shares it as a primary group (matching
/// `aida_core::store_hooks::private_primary_gid`). Computed once per process.
// trace:TASK-3972 | ai:antigravity
fn current_private_primary_gid() -> Option<u32> {
    static CACHED: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        use std::ffi::CStr;
        // SAFETY: geteuid/getegid have no preconditions and cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let mut pbuf = vec![0 as libc::c_char; 16 * 1024];
        let mut gbuf = vec![0 as libc::c_char; 64 * 1024];
        // SAFETY: getpwuid_r/getgrgid_r write into sized buffers;
        // null output pointers are checked before reading any field.
        let (user, group, has_members) = unsafe {
            let mut pw: libc::passwd = std::mem::zeroed();
            let mut pw_out: *mut libc::passwd = std::ptr::null_mut();
            if libc::getpwuid_r(uid, &mut pw, pbuf.as_mut_ptr(), pbuf.len(), &mut pw_out) != 0
                || pw_out.is_null()
            {
                return None;
            }
            let user = CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned();
            let mut gr: libc::group = std::mem::zeroed();
            let mut gr_out: *mut libc::group = std::ptr::null_mut();
            if libc::getgrgid_r(gid, &mut gr, gbuf.as_mut_ptr(), gbuf.len(), &mut gr_out) != 0
                || gr_out.is_null()
            {
                return None;
            }
            let group = CStr::from_ptr(gr.gr_name).to_string_lossy().into_owned();
            let mut has_members = false;
            if !gr.gr_mem.is_null() {
                let mut cur = gr.gr_mem;
                while !(*cur).is_null() {
                    let member = CStr::from_ptr(*cur).to_string_lossy();
                    if member != user {
                        has_members = true;
                        break;
                    }
                    cur = cur.add(1);
                }
            }
            (user, group, has_members)
        };
        if user.is_empty() || user != group || has_members {
            return None;
        }
        static PWENT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = PWENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut shared_primary = false;
        // SAFETY: serialized by PWENT_LOCK; pointers are read before advancing.
        unsafe {
            libc::setpwent();
            loop {
                let entry = libc::getpwent();
                if entry.is_null() {
                    break;
                }
                if (*entry).pw_gid == gid && !(*entry).pw_name.is_null() {
                    let name = CStr::from_ptr((*entry).pw_name).to_string_lossy();
                    if name != user {
                        shared_primary = true;
                        break;
                    }
                }
            }
            libc::endpwent();
        }
        (!shared_primary).then_some(gid)
    })
}

/// Pure permission/ownership check for a runner leaf or ancestor directory:
/// - Owner must be `me` or `system_owner`.
/// - World-write (`0o002`) is always refused unless `sticky_ancestor_allowed`
///   and the directory is a root-owned sticky directory (e.g. `/tmp`, `/dev/shm`).
/// - Group-write (`0o020`) is refused unless it is a root-owned sticky higher
///   ancestor OR owned by `me` under `me`'s verified single-user private group.
// trace:TASK-3972 BUG-b6b1278890774ef993d2ebc327862470-632 | ai:antigravity
#[allow(clippy::too_many_arguments)]
fn check_owner_and_mode(
    kind: &str,
    path: &Path,
    owner: u32,
    group: u32,
    mode: u32,
    me: u32,
    system_owner: u32,
    private_gid: Option<u32>,
    sticky_ancestor_allowed: bool,
) -> Result<()> {
    let perm = mode & 0o7777;
    ensure!(
        owner == me || owner == system_owner,
        "review runner {kind} has untrusted owner (owner uid {owner}, gid {group}, effective uid {me}, expected {me} or {system_owner}, mode 0o{perm:04o}): {:?}",
        path.as_os_str()
    );
    let sticky_system = sticky_ancestor_allowed && owner == system_owner && (mode & 0o1000 != 0);
    if sticky_system {
        return Ok(());
    }
    ensure!(
        mode & 0o002 == 0,
        "review runner {kind} must not be world-writable (mode 0o{perm:04o}, owner uid {owner}, gid {group}, effective uid {me}): {:?}",
        path.as_os_str()
    );
    let user_private_group = owner == me && private_gid == Some(group);
    ensure!(
        mode & 0o020 == 0 || user_private_group,
        "review runner {kind} must not be group-writable (mode 0o{perm:04o}, owner uid {owner}, gid {group}, effective uid {me}): {:?}",
        path.as_os_str()
    );
    Ok(())
}

/// Validate that a candidate runner file is owned by the caller or system
/// owner and is neither group-writable (outside a verified user-private group)
/// nor world-writable.
// trace:TASK-3972 | ai:antigravity
fn validate_leaf_mode(path: &Path, md: &std::fs::Metadata) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid(2) has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let system_owner = Path::new("/").metadata()?.uid();
    check_owner_and_mode(
        "executable",
        path,
        md.uid(),
        md.gid(),
        md.mode(),
        me,
        system_owner,
        current_private_primary_gid(),
        false,
    )
}

/// Validate the full ancestor directory chain of `path` up to `/`:
/// - Every directory must be owned by the caller or system owner.
/// - The immediate parent must never be world-writable (not even sticky `/tmp`)
///   or shared-group-writable.
/// - Every higher ancestor must be neither world-writable nor shared-group-writable,
///   except a root-owned sticky directory (e.g. `/tmp` or `/dev/shm` mode `1777`).
// trace:TASK-3972 BUG-2874 | ai:antigravity
pub(crate) fn validate_path_ancestors(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        bail!("review runner has no parent directory: {}", path.display());
    };
    // SAFETY: geteuid(2) has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let system_owner = Path::new("/").metadata()?.uid();
    let private_gid = current_private_primary_gid();
    for (depth, anc) in parent.ancestors().enumerate() {
        let md = std::fs::metadata(anc)
            .with_context(|| format!("review runner ancestor not readable: {}", anc.display()))?;
        check_owner_and_mode(
            "ancestor directory",
            anc,
            md.uid(),
            md.gid(),
            md.mode(),
            me,
            system_owner,
            private_gid,
            depth > 0,
        )?;
    }
    Ok(())
}

/// True when a `PATH` directory itself sits inside a forbidden writable root
/// or fails ancestor permission validation (so a planted shim in it should be
/// skipped while continuing to search later `PATH` entries).
// trace:TASK-3972 | ai:antigravity
fn is_dir_untrusted(dir: &Path, forbidden_roots: &[PathBuf]) -> bool {
    let dir_real = resolved(dir);
    if forbidden_roots.iter().any(|r| dir_real.starts_with(r)) {
        return true;
    }
    validate_path_ancestors(&dir.join("probe")).is_err()
}

/// Read at most `cap` bytes from a regular file on disk (best-effort, used
/// only to populate in-memory redaction patterns for bound vendor auth files).
// trace:TASK-3972 | ai:antigravity
fn read_bounded_file(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(cap as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Extract candidate secret tokens (>= 8 bytes) from a staged keyring payload
/// or vendor auth file so `redact_credentials_with` scrubs them if echoed.
// trace:TASK-3972 | ai:antigravity
fn collect_secret_tokens_from_bytes(raw: &[u8], out: &mut Vec<String>) {
    let Ok(text) = std::str::from_utf8(raw) else {
        return;
    };
    let trimmed = text.trim();
    if trimmed.len() >= 8 && trimmed.len() <= 4096 && !trimmed.contains('\n') {
        out.push(trimmed.to_owned());
    }
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
        fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
            match v {
                serde_json::Value::String(s) if s.len() >= 8 && s.len() <= 4096 => {
                    out.push(s.clone());
                }
                serde_json::Value::Array(arr) => {
                    for item in arr {
                        walk(item, out);
                    }
                }
                serde_json::Value::Object(map) => {
                    for val in map.values() {
                        walk(val, out);
                    }
                }
                _ => {}
            }
        }
        walk(&json, out);
    }
}

/// Run the isolated, bounded host keyring lookup helper in `stage_dir` with
/// Python `-I` (no cwd/PYTHONPATH/user-site imports), an explicit wall-clock
/// deadline, and a stdout byte cap. Kills the helper's process group on
/// timeout or cap overrun and returns `None` without partial data.
// trace:TASK-3972 | ai:antigravity
fn run_keyring_helper(
    python_exe: &Path,
    stage_dir: &Path,
    parent_env: &[(OsString, OsString)],
    service: &str,
    username: &str,
    deadline: Duration,
    cap: usize,
) -> Option<Vec<u8>> {
    let script = "import dbus, sys\n\
        bus = dbus.SessionBus()\n\
        svc = bus.get_object('org.freedesktop.secrets', '/org/freedesktop/secrets')\n\
        iface = dbus.Interface(svc, 'org.freedesktop.Secret.Service')\n\
        _, session = iface.OpenSession('plain', dbus.String('', variant_level=1))\n\
        unlocked, _ = iface.SearchItems({'service': sys.argv[1], 'username': sys.argv[2]})\n\
        if not unlocked: sys.exit(1)\n\
        secrets = iface.GetSecrets(unlocked, session)\n\
        sys.stdout.buffer.write(bytes(secrets[unlocked[0]][2]))\n";
    let mut cmd = Command::new(python_exe);
    cmd.env_clear()
        .current_dir(stage_dir)
        .args(["-I", "-c", script, service, username])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for key in ["HOME", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"] {
        if let Some((_, val)) = parent_env.iter().find(|(k, v)| k == key && !v.is_empty()) {
            cmd.env(key, val);
        }
    }
    // SAFETY: setsid(2) is async-signal-safe and isolates the helper in its own process group.
    unsafe {
        cmd.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut child = cmd.spawn().ok()?;
    let group = child.id() as libc::pid_t;
    let stdout_pipe = child.stdout.take()?;
    let tripped = Arc::new(AtomicBool::new(false));
    let tripped_clone = Arc::clone(&tripped);
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.take(cap as u64 + 1).read_to_end(&mut buf);
        tripped_clone.fetch_or(buf.len() > cap, SeqCst);
        buf
    });
    let end = Instant::now() + deadline;
    let finished = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if tripped.load(SeqCst) || Instant::now() >= end => break false,
            Ok(None) => std::thread::sleep(POLL),
            Err(_) => break false,
        }
    };
    // SAFETY: kill(2) on the helper's own process group before reaping.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    let status = child.wait().ok()?;
    let out = reader.join().ok()?;
    if !finished || tripped.load(SeqCst) || !status.success() || out.is_empty() {
        return None;
    }
    Some(out)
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

/// The kind of subscription login found for a vendor.
// trace:TASK-3972 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Login {
    None,
    File,
    KeyringMarker,
}

/// One line to stderr about which credential a review call uses; names only.
// trace:TASK-3972 | ai:claude
fn key_notice(line: &str) {
    eprintln!("run review: {line}");
    #[cfg(test)]
    tests::NOTICES.with(|n| n.borrow_mut().push(line.to_owned()));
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
mod reviewer_preflight_tests {
    use super::tests::{call, script, vars, vendor};
    use super::*;

    // trace:STORY-3966 | ai:codex
    fn with_reviewer(login: &str, model: &str, test: impl FnOnce(RunnerCall<'_>, &Path, &Path)) {
        let [bin, checkout, home] = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let probe = bin.path().join("probe-started");
        let started = bin.path().join("review-started");
        passthrough_bwrap(bin.path());
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let auth = r#"{"tokens":{"access_token":"synthetic\"staged-credential"}}"#;
        std::fs::write(home.path().join(".codex/auth.json"), auth).unwrap();
        let body = format!(
            "#!/bin/sh\nif [ \"$1 $2\" = 'login status' ]; then\n  \
             [ ! -e '{0}' ] || sleep 60\n  : > '{0}'\n  {login}\nfi\n\
             : > '{1}'\ncat >/dev/null\n{model}\necho review\n",
            probe.display(),
            started.display()
        );
        script(bin.path(), CODEX_SIGN_IN_PROBE.program, &body);
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[("PATH", &path), ("HOME", home.path().to_str().unwrap())]);
        let runner = RunnerCall {
            agent: vendor(CODEX_SIGN_IN_PROBE.program),
            ..call(checkout.path(), &env)
        };
        test(runner, &probe, &started);
    }

    // trace:STORY-3966 | ai:codex
    #[test]
    fn story3966_reviewer_signed_out_does_not_start_review() {
        let escaped = r#"synthetic\"staged-credential"#;
        let login = format!("printf '%s\\n' 'Not logged in: {escaped}' >&2; exit 1");
        with_reviewer(&login, "", |runner, probe, started| {
            let error = runner.run("hi").unwrap_err();
            assert!(probe.exists() && !started.exists());
            let cause = error.downcast_ref::<AuthRequired>().unwrap();
            assert!(!cause.stderr.contains(escaped), "{error:#}");
        });
    }

    // trace:STORY-3966 | ai:codex
    #[test]
    fn bug_3054_only_review_cleanup_is_logged() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        with_reviewer("exit 0", "", |mut runner, _, _| {
            let dir = runner.checkout.join(".aida");
            std::fs::create_dir(&dir).unwrap();
            let log = dir.join("signals.log");
            runner.sign_in_check(Duration::from_secs(5)).unwrap();
            assert!(!log.exists());
            assert_eq!(runner.run("hi").unwrap(), "review\n");
            let line = std::fs::read_to_string(log).unwrap();
            assert_eq!(line.lines().count(), 1);
            assert!(line.contains("review-cleanup"), "{line}");
        });
    }

    // trace:BUG-3054 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn bug_3054_review_without_a_checkout_ignores_a_hanging_git() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let gitbin = tempfile::tempdir().unwrap();
        crate::test_exec::write_executable(
            &gitbin.path().join("git"),
            "#!/bin/sh\nexec sleep 30\n",
        );
        let path = format!("{}:/usr/bin:/bin", gitbin.path().display());
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(
            gitbin.path(),
            None,
            &[("PATH", Some(&path))],
        );
        with_reviewer("exit 0", "", |runner, _, _| {
            assert!(!runner.checkout.join(".git").exists());
            let started = Instant::now();
            let cutoff = started + Duration::from_secs(5);
            assert_eq!(runner.run_until("hi", Some(cutoff)).unwrap(), "review\n");
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                started.elapsed()
            );
        });
    }

    #[test]
    fn story3966_reviewer_reuses_preflight() {
        with_reviewer("exit 0", "", |mut runner, probe, started| {
            runner.sign_in_check(Duration::from_secs(5)).unwrap();
            assert_eq!(runner.run("hi").unwrap(), "review\n");
            assert!(probe.exists() && started.exists());
        });
    }

    // trace:STORY-3966 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn story3966_reviewer_starts_wait_for_a_short_writer() {
        with_reviewer("exit 0", "", |mut runner, probe, started| {
            let bwrap = probe.with_file_name("bwrap");
            let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
            let hold_writer = |mut release: Option<Box<dyn FnOnce()>>| {
                attempts.set(0);
                let count = attempts.clone();
                let mut writer = Some(std::fs::File::options().write(true).open(&bwrap).unwrap());
                BEFORE_RETRY_WAIT.replace(Some(Box::new(move || {
                    count.set(count.get() + 1);
                    if let Some(release) = release.take() {
                        release();
                        drop(writer.take());
                    }
                })));
            };
            let short = Duration::from_millis(30);
            let expire = move || std::thread::sleep(short);
            hold_writer(Some(Box::new(expire)));
            let error = runner.sandbox_check(short).unwrap_err();
            assert!(error
                .to_string()
                .contains("did not start in time on this system"));
            assert!(!probe.with_file_name("bwrap.argv").exists());
            let limit = runner.deadline;
            for cutoff in [Some(Instant::now() + Duration::from_secs(1)), None] {
                runner.deadline = cutoff.map_or(short, |_| limit);
                hold_writer(Some(Box::new(move || match cutoff {
                    Some(end) => std::thread::sleep(end.saturating_duration_since(Instant::now())),
                    None => expire(),
                })));
                let mut guard = RunGuard::default();
                let result = runner.run_guarded("hi", cutoff, &mut guard);
                assert!(
                    matches!(&result, Err(e) if e.is::<DeadlineExceeded>()),
                    "{cutoff:?}: {result:?}"
                );
                assert!(guard.program.is_none(), "spawn after deadline {cutoff:?}");
            }
            runner.deadline = limit;

            let cancel = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&cancel);
            hold_writer(Some(Box::new(move || flag.store(true, SeqCst))));
            let mut guard = RunGuard {
                cancel: Some(&cancel),
                ..Default::default()
            };
            let error = runner.run_guarded("hi", None, &mut guard).unwrap_err();
            assert!(error.is::<Cancelled>() && guard.program.is_none() && !started.exists());

            hold_writer(None);
            let error = runner
                .run_guarded("hi", None, &mut RunGuard::default())
                .unwrap_err();
            let io = error.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(io.raw_os_error(), Some(libc::ETXTBSY));
            assert_eq!(attempts.get(), 5);

            let release = || Some(Box::new(|| {}) as Box<dyn FnOnce()>);
            hold_writer(release());
            runner.sandbox_check(limit).unwrap();
            hold_writer(release());
            runner.sign_in_check(limit).unwrap();
            hold_writer(release());
            assert_eq!(runner.run("hi").unwrap(), "review\n");
            BEFORE_RETRY_WAIT.replace(None);
            assert!(probe.exists() && started.exists());
        });
    }

    // trace:STORY-3966 | ai:codex
    #[test]
    fn story3966_reviewer_deadline_includes_sign_in() {
        // Each phase fits the 650 ms budget on its own, but together they exceed it.
        let (login, model) = ("sleep 0.25; exit 0", "sleep 0.5");
        with_reviewer(login, model, |mut runner, probe, started| {
            runner.deadline = Duration::from_millis(650);
            let early = runner.run_until("hi", Some(Instant::now() + Duration::from_millis(100)));
            assert!(early.unwrap_err().is::<DeadlineExceeded>() && !started.exists());
            // A busy host may have used the 100 ms up before the probe started.
            let _ = std::fs::remove_file(probe);
            let now = Instant::now();
            assert!(runner.run("hi").unwrap_err().is::<DeadlineExceeded>());
            assert!(started.exists() && (650..5_000).contains(&now.elapsed().as_millis()));
        });
    }

    #[test]
    fn story3966_sign_in_rejects_exit_after_local_deadline() {
        with_reviewer("exit 0", "", |runner, _, _| {
            let cutoff = Instant::now() + Duration::from_secs(60);
            PROBE_EXIT_NOW.set(Some(cutoff - Duration::from_secs(1)));
            let mut guard = RunGuard::default();
            let state = runner.sign_in_state(runner.deadline, Some(cutoff), &mut guard);
            assert!(matches!(state, SignIn::NoAnswer) && PROBE_EXIT_NOW.get().is_none());
        });
    }

    #[test]
    fn story3966_sandbox_retry_keeps_absolute_cutoff() {
        with_reviewer("exit 0", "", |runner, probe, _| {
            let bwrap = probe.with_file_name("bwrap");
            let mut writer = Some(std::fs::File::options().write(true).open(bwrap).unwrap());
            // trace:STORY-3966 | ai:claude
            let cutoff = Instant::now() + Duration::from_secs(2);
            let ran = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = ran.clone();
            BEFORE_RETRY_WAIT.replace(Some(Box::new(move || {
                drop(writer.take());
                flag.set(true);
                std::thread::sleep(cutoff.saturating_duration_since(Instant::now()));
            })));
            let error = runner
                .sandbox_check_outside(runner.deadline, &[], Some(cutoff))
                .unwrap_err();
            assert!(ran.get() && error.to_string().contains("did not start in time"));
            assert!(!probe.with_file_name("bwrap.argv").exists());
        });
    }

    /// A passed cutoff starts nothing: neither a ready bwrap nor one being written.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_sandbox_passed_cutoff_starts_nothing() {
        with_reviewer("exit 0", "", |runner, probe, _| {
            BEFORE_RETRY_WAIT.replace(Some(Box::new(|| panic!("a start was tried"))));
            let bwrap = probe.with_file_name("bwrap");
            let open = || std::fs::File::options().write(true).open(&bwrap).unwrap();
            for held in [false, true] {
                let _writer = held.then(open);
                let error = runner
                    .sandbox_check_outside(runner.deadline, &[], Some(Instant::now()))
                    .unwrap_err();
                assert!(error.to_string().contains("did not start in time"));
                assert!(!probe.with_file_name("bwrap.argv").exists());
            }
        });
    }

    /// A finished probe counts only where it was seen before the end.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_sandbox_rejects_exit_seen_at_the_end() {
        with_reviewer("exit 0", "", |runner, _, _| {
            let cutoff = Instant::now() + Duration::from_secs(60);
            for (seen, accepted) in [(cutoff, false), (cutoff - Duration::from_secs(1), true)] {
                PROBE_EXIT_NOW.set(Some(seen));
                let checked =
                    runner.sandbox_check_outside(Duration::from_secs(120), &[], Some(cutoff));
                assert_eq!(checked.is_ok(), accepted, "{checked:?}");
                assert!(PROBE_EXIT_NOW.get().is_none());
            }
        });
    }

    // trace:STORY-3966 | ai:codex
    #[test]
    fn story3966_reviewer_over_limit_starts_nothing() {
        with_reviewer("exit 0", "", |mut runner, probe, started| {
            for (seconds, stdout, stderr, field) in [
                (901, STDOUT_CAP, STDERR_CAP, "deadline_ms"),
                (1, STDOUT_CAP + 1, STDERR_CAP, "stdout_max"),
                (1, STDOUT_CAP, STDERR_CAP + 1, "stderr_max"),
            ] {
                runner.deadline = Duration::from_secs(seconds);
                (runner.stdout_cap, runner.stderr_cap) = (stdout, stderr);
                let error = runner.run("hi").unwrap_err().to_string();
                assert!(error.starts_with(field), "{error}");
                assert!(!probe.exists() && !started.exists());
            }
        });
    }

    /// Run the calling test again in a child whose current folder is a new
    /// repository, prepared by `prepare`. `Some(repository)` in that child.
    // trace:STORY-3966 | ai:codex
    fn inside_a_repository(test: &str, prepare: impl FnOnce(&Path)) -> Option<PathBuf> {
        const CHILD: &str = "story3966-in-a-repository";
        if std::env::args().any(|arg| arg == CHILD) {
            return Some(std::env::current_dir().unwrap());
        }
        let repo = tempfile::tempdir().unwrap();
        prepare(repo.path());
        let name = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
        let executable = std::path::absolute(std::env::args_os().next().unwrap()).unwrap();
        let out = Command::new(executable)
            .current_dir(repo.path())
            .args(["--exact", &name, CHILD, "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        None
    }

    // trace:STORY-3966 | ai:codex
    #[test]
    fn story3966_reviewer_forbidden_start_repository_starts_nothing() {
        let Some(repo) = inside_a_repository(
            "story3966_reviewer_forbidden_start_repository_starts_nothing",
            |repo| std::fs::create_dir(repo.join(".git")).unwrap(),
        ) else {
            return;
        };
        let checkout = tempfile::tempdir().unwrap();
        let started = repo.join("review-started");
        let body = format!("#!/bin/sh\n: > '{}'\necho review\n", started.display());
        let tool = script(&repo, "runner", &body);
        let env = vars(&[(RUNNER_CMD, tool.to_str().unwrap())]);
        let result = call(checkout.path(), &env).run("hi");
        assert!(!started.exists(), "the review process started");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("outside writable root"));
    }

    /// The two checks before a review take neither codex nor bwrap from the
    /// repository that the command was started in.
    // trace:STORY-3966 | ai:codex
    #[test]
    fn story3966_preflight_starts_nothing_from_the_start_repository() {
        let Some(repo) = inside_a_repository(
            "story3966_preflight_starts_nothing_from_the_start_repository",
            |repo| std::fs::create_dir(repo.join(".git")).unwrap(),
        ) else {
            return;
        };
        let checkout = tempfile::tempdir().unwrap();
        let started = repo.join("started");
        let body = format!("#!/bin/sh\n: > '{}'\nexit 0\n", started.display());
        let path = repo.to_str().unwrap();
        let env = vars(&[("PATH", path), ("HOME", "/nonexistent")]);
        let mut runner = RunnerCall {
            agent: vendor(CODEX_SIGN_IN_PROBE.program),
            ..call(checkout.path(), &env)
        };
        let limit = Duration::from_secs(5);
        script(&repo, "bwrap", &body);
        assert!(runner.sandbox_check(limit).is_err());
        assert!(!started.exists(), "bwrap started from the repository");
        // With a good bwrap only the program is in the wrong place.
        let bin = tempfile::tempdir().unwrap();
        passthrough_bwrap(bin.path());
        std::fs::remove_file(repo.join("bwrap")).unwrap();
        script(&repo, CODEX_SIGN_IN_PROBE.program, &body);
        let path = format!("{path}:{}:/usr/bin:/bin", bin.path().display());
        let env = vars(&[("PATH", &path), ("HOME", "/nonexistent")]);
        runner.parent_env = &env;
        let _ = runner.sign_in_check(limit);
        assert!(!started.exists(), "codex started from the repository");
    }

    /// A pipe in place of a Git pointer file has no writer: reading it would
    /// wait for ever, before the deadline of the call counts.
    // trace:STORY-3966 | ai:codex
    #[test]
    fn story3966_reviewer_refuses_a_pipe_as_git_pointer_at_once() {
        use std::os::unix::ffi::OsStrExt;
        let pipe = |path: PathBuf| {
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: a valid C string; mkfifo touches nothing else.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        };
        for (case, at) in [(0, ".git"), (1, ".git/commondir")] {
            let repo = tempfile::tempdir().unwrap();
            if case == 1 {
                std::fs::create_dir(repo.path().join(".git")).unwrap();
            }
            pipe(repo.path().join(at));
            let (send, answer) = std::sync::mpsc::channel();
            let start = repo.path().to_owned();
            std::thread::spawn(move || {
                send.send(super::super::vendor_run::start_repository(&start))
            });
            let answer = answer.recv_timeout(Duration::from_secs(20));
            let refused = answer.expect("the pipe was read").unwrap_err().to_string();
            assert!(refused.contains("not a regular file"), "{at}: {refused}");
        }
        let Some(_) = inside_a_repository(
            "story3966_reviewer_refuses_a_pipe_as_git_pointer_at_once",
            |repo| pipe(repo.join(".git")),
        ) else {
            return;
        };
        with_reviewer("exit 0", "", |mut runner, probe, started| {
            let limit = Duration::from_secs(5);
            let refusals = [
                runner.sandbox_check(limit).unwrap_err(),
                runner.sign_in_check(limit).unwrap_err(),
                runner.run("hi").unwrap_err(),
            ];
            for refused in refusals {
                assert!(
                    refused.to_string().contains("not a regular file"),
                    "{refused:#}"
                );
            }
            assert!(!probe.exists() && !started.exists());
        });
    }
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

    pub(super) fn call<'a>(dir: &'a Path, env: &'a [(OsString, OsString)]) -> RunnerCall<'a> {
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
            sign_in_elapsed: None,
            tuning: ReviewTuning::default(),
        }
    }

    // Copy via install(1): a parallel test's fork can inherit a write fd we hold
    // on the executable itself, and exec would then fail with ETXTBSY.
    pub(super) fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let (src, path) = (dir.join(format!("{name}.src")), dir.join(name));
        std::fs::write(&src, body).unwrap();
        let ok = Command::new("install")
            .arg("-m755")
            .args([&src, &path])
            .status();
        assert!(ok.unwrap().success(), "install {}", path.display());
        path
    }

    pub(super) fn vendor(name: &str) -> Option<&'static ReviewVendor> {
        Some(review_vendor(name).unwrap())
    }

    pub(super) fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    thread_local! {
        /// The keyring helper the next staging on this thread runs instead of python3.
        pub(super) static KEYRING_HELPER: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
        /// Every key notice printed on this thread.
        pub(super) static NOTICES: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A login that wins names the withheld key once; a keyring marker whose
    /// token cannot be read is no login, so the key is passed on with the
    /// API-key settings, and that is said too. Values never appear.
    // trace:TASK-3972 | ai:claude
    #[test]
    fn task3972_withheld_key_is_named_and_unreadable_keyring_login_does_not_count() {
        let [bin, checkout, home] = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let (b, h) = (bin.path(), home.path());
        script(b, "codex", DUMP);
        script(b, "agy", DUMP);
        passthrough_bwrap(b);
        let file = |rel: &str| {
            std::fs::create_dir_all(h.join(rel).parent().unwrap()).unwrap();
            std::fs::write(h.join(rel), "login").unwrap();
        };
        let (openai, gemini, token) = ("marker-oa-7f3a", "marker-gm-9c1d", "marker-tk-4e2b");
        let path = format!("{}:/usr/bin:/bin", b.display());
        let env = vars(&[("PATH", &path), ("HOME", h.to_str().unwrap())]);
        let env = [
            env,
            vars(&[("OPENAI_API_KEY", openai), ("GEMINI_API_KEY", gemini)]),
        ]
        .concat();
        let run = |name: &str, helper: Option<PathBuf>| {
            KEYRING_HELPER.with(|k| *k.borrow_mut() = helper);
            NOTICES.with(|n| n.borrow_mut().clear());
            let out = (RunnerCall {
                agent: vendor(name),
                ..call(checkout.path(), &env)
            })
            .run("hi");
            let said = NOTICES.with(|n| n.borrow_mut().split_off(0));
            let leaked = [openai, gemini, token]
                .iter()
                .any(|v| format!("{said:?}").contains(v));
            assert!(!leaked, "{said:?}");
            (out, said)
        };
        // b. No login: no line, key passed.
        let (out, said) = run("codex", None);
        assert!(
            out.unwrap()
                .contains(&format!("env=OPENAI_API_KEY={openai}"))
                && said.is_empty()
        );
        // a. A login file and a key: one line naming the key, the key withheld.
        file(".codex/auth.json");
        let (out, said) = run("codex", None);
        assert!(
            !out.unwrap().contains("OPENAI_API_KEY") && said.len() == 1,
            "{said:?}"
        );
        assert!(said[0].contains("OPENAI_API_KEY") && said[0].contains("codex"));
        // e. A quota failure ends with the same hint, no value anywhere.
        let quota = format!(
            "#!/bin/sh\necho 'ERROR: You have hit your usage limit {openai}' >&2\nexit 1\n"
        );
        script(b, "codex", &quota);
        let (out, said) = run("codex", None);
        let text = format!("{:#}", out.unwrap_err());
        assert!(text.ends_with(&said[0]) && !text.contains(openai), "{text}");
        // c. agy with only the keyring marker and a failing helper: no login.
        file(".config/antigravity/credential-user-scope");
        let fails = script(b, "helper-fails", "#!/bin/sh\nexit 1\n");
        let (out, said) = run("agy", Some(fails));
        let out = out.unwrap();
        assert!(
            out.contains(&format!("env=GEMINI_API_KEY={gemini}")),
            "{out}"
        );
        assert!(
            out.contains(AGY_GEMINI_API_KEY_SETTINGS) && said.len() == 1,
            "{said:?}"
        );
        assert!(said[0].contains("GEMINI_API_KEY") && said[0].contains("could not be read"));
        // d. The same marker with a working helper: staged, key withheld.
        let works = script(b, "helper-works", &format!("#!/bin/sh\nprintf {token}\n"));
        let (out, said) = run("agy", Some(works));
        let all = format!("{out:?} {said:?}");
        assert!(
            ![openai, gemini, token].iter().any(|v| all.contains(v)),
            "{all}"
        );
        assert!(
            !all.contains(AGY_GEMINI_API_KEY_SETTINGS) && said.len() == 1,
            "{all}"
        );
        assert!(said[0].contains("GEMINI_API_KEY") && said[0].contains("subscription login"));
        // The token file is bound from the per-call stage, not from HOME.
        let argv = std::fs::read_to_string(b.join("bwrap.argv")).unwrap();
        assert!(argv
            .lines()
            .collect::<Vec<_>>()
            .windows(3)
            .any(|w| w[0] == "--ro-bind-try"
                && w[2].ends_with("antigravity-oauth-token")
                && !w[1].starts_with(h.to_str().unwrap())));
    }

    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_a_started_vendor_is_ended_only_where_the_run_did_not() {
        use aida_core::liveness::process_start_identity_exact as identity;
        for killed in [false, true] {
            let mut sleep = Command::new("sleep");
            let child = sleep.arg("30").process_group(0).spawn().unwrap();
            let (pid, dropped) = (child.id(), Instant::now());
            let began = identity(pid);
            assert!(began.is_some());
            drop(Started { child, killed });
            if !killed {
                // Without the kill the drop would wait for the whole sleep.
                assert!(dropped.elapsed() < Duration::from_secs(15), "not killed");
                assert_ne!(identity(pid), began, "the vendor lives on");
                continue;
            }
            // Still ours to reap, and ended by this TERM: nothing came before it.
            let (pid, mut status) = (pid as libc::pid_t, 0);
            // SAFETY: kill(2) and waitpid(2) on our own, still unreaped, child.
            unsafe {
                assert_eq!(libc::waitpid(pid, &mut status, libc::WNOHANG), 0);
                assert_eq!(libc::kill(pid, libc::SIGTERM), 0);
                assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
            }
            assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGTERM);
        }
    }

    /// A successful reviewer reply passes through byte for byte, even with a
    /// staged sign-in value and a JSON metadata word of 8+ bytes in it.
    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_v3a_reviewer_success_reply_passes_through_unchanged() {
        let [bin, checkout, home] = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let (b, h) = (bin.path(), home.path());
        passthrough_bwrap(b);
        std::fs::create_dir_all(h.join(".codex")).unwrap();
        let auth = r#"{"tokens":{"access_token":"sk-staged-5d1e7c9a"},"severity":"warning"}"#;
        std::fs::write(h.join(".codex/auth.json"), auth).unwrap();
        let path = format!("{}:/usr/bin:/bin", b.display());
        let env = vars(&[("PATH", &path), ("HOME", h.to_str().unwrap())]);
        let said = r#"[{"severity":"warning","message":"sk-staged-5d1e7c9a"}]"#;
        let body = format!("#!/bin/sh\ncat >/dev/null\nprintf '%s' '{said}'\n");
        script(b, "codex", &body);
        let codex = RunnerCall {
            agent: vendor("codex"),
            ..call(checkout.path(), &env)
        };
        assert_eq!(codex.run("hi").unwrap().as_bytes(), said.as_bytes());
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
            let mut expected_argv: Vec<&str> = agent.unwrap().argv.to_vec();
            if own == "gemini" {
                if let Some(slot) = expected_argv
                    .iter_mut()
                    .find(|a| **a == AGY_DENY_ALL_SETTINGS)
                {
                    *slot = AGY_GEMINI_API_KEY_SETTINGS;
                }
            }
            assert_eq!(argv, expected_argv, "prompt or extra args in argv");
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
                assert_eq!(settings["modelProvider"], "gemini");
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
        want.extend(agent.argv.iter().map(|&a| {
            if own == "gemini" && a == AGY_DENY_ALL_SETTINGS {
                AGY_GEMINI_API_KEY_SETTINGS
            } else {
                a
            }
        }));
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

    /// Reuses `codex_auth::resolve_native_program` so an npm `@openai/codex/bin/codex.js`
    /// wrapper resolves deterministically to its bundled native ELF binary before
    /// bubblewrap binds it, skips planted checkout-resident or world-writable shims
    /// earlier on `PATH`, attests the resolved binary path in the review receipt,
    /// enforces the exact per-vendor credential set, and redacts sentinel credential
    /// values from all error and quota messages.
    // trace:TASK-3972 TASK-3686 | ai:antigravity
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn task3972_codex_npm_wrapper_resolves_shared_native_binary_and_maps_api_keys_and_quota() {
        use std::collections::BTreeSet;
        use std::os::unix::fs::PermissionsExt;

        let (root, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let bin_dir = root.path().join("bin");
        let pkg_root = root.path().join("lib/node_modules/@openai/codex");
        let js_dir = pkg_root.join("bin");
        let native_dir = pkg_root
            .join("node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&js_dir).unwrap();
        std::fs::create_dir_all(&native_dir).unwrap();

        let js_file = script(&js_dir, "codex.js", "#!/usr/bin/env node\nexit 99\n");
        let native_bin = script(&native_dir, "codex", DUMP);
        std::os::unix::fs::symlink(&js_file, bin_dir.join("codex")).unwrap();
        script(&bin_dir, "claude", DUMP);
        // TASK-3686 fixture: agy defines --print/-p as a Go flag.String, so passing
        // --print= or bare --print fails; print mode is entered from piped non-TTY stdin.
        let agy_fixture = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do\n\
               case \"$a\" in\n\
                 --print|--print=*|-p|-p=*) echo 'Error: empty prompt' >&2; exit 2 ;;\n\
               esac\n\
             done\n\
             {}",
            DUMP.trim_start_matches("#!/bin/sh\n")
        );
        script(&bin_dir, "agy", &agy_fixture);
        passthrough_bwrap(&bin_dir);

        // AC3: Planted codex shims earlier on PATH (one in checkout/bin, one in a
        // world-writable 0o777 directory) must be skipped and never executed.
        let checkout_shim_dir = checkout.path().join("bin");
        std::fs::create_dir_all(&checkout_shim_dir).unwrap();
        let checkout_marker = root.path().join("checkout-shim-ran");
        script(
            &checkout_shim_dir,
            "codex",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexit 88\n",
                checkout_marker.display()
            ),
        );
        let writable_shim_dir = root.path().join("world-writable");
        std::fs::create_dir_all(&writable_shim_dir).unwrap();
        let writable_marker = root.path().join("writable-shim-ran");
        script(
            &writable_shim_dir,
            "codex",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexit 77\n",
                writable_marker.display()
            ),
        );
        std::fs::set_permissions(&writable_shim_dir, std::fs::Permissions::from_mode(0o777))
            .unwrap();

        let path_with_shims = format!(
            "{}:{}:{}:/usr/bin:/bin",
            checkout_shim_dir.display(),
            writable_shim_dir.display(),
            bin_dir.display()
        );
        let env = vars(&[
            ("PATH", &path_with_shims),
            ("HOME", "/nonexistent"),
            ("CODEX_API_KEY", "sk-codex-synonym"),
            ("GOOGLE_API_KEY", "gem-google-synonym"),
        ]);
        let mut runner = RunnerCall {
            agent: vendor("codex"),
            ..call(checkout.path(), &env)
        };
        // AC1/AC2/AC3: skips both planted shims earlier on PATH, resolves to the
        // canonical native binary, leaves challenger_program None until the
        // challenger actually runs, and returns the exact executed path from
        // `run_with_program`.
        let resolved_prog = runner.program().unwrap();
        let canonical_native = native_bin.canonicalize().unwrap();
        assert_eq!(resolved_prog, canonical_native);
        let (chall_call, adv_receipt) = super::super::review_challenger::challenger_call(
            &RunnerCall {
                agent: vendor("claude"),
                ..call(checkout.path(), &env)
            },
            &BTreeSet::from(["claude"]),
            vendor("codex"),
            None,
            &super::super::review_tuning::TrustedBase::default(),
        )
        .unwrap();
        assert!(
            adv_receipt.challenger_program.is_none(),
            "challenger_program must not be attested before execution: {:?}",
            adv_receipt.challenger_program
        );
        let (_, ran_chall_prog) = chall_call.run_with_program("hello").unwrap();
        assert_eq!(ran_chall_prog, canonical_native);
        // Sign-in check passes when CODEX_API_KEY is present.
        runner.sign_in_check(Duration::from_secs(2)).unwrap();
        let (out, ran_prog) = runner.run_with_program("hello").unwrap();
        assert_eq!(ran_prog, canonical_native);
        assert!(!checkout_marker.exists(), "checkout PATH shim executed");
        assert!(!writable_marker.exists(), "writable PATH shim executed");
        assert!(out.contains("stdin=5"), "{out}");
        assert!(out.contains("env=OPENAI_API_KEY=sk-codex-synonym"), "{out}");
        // The bwrap wrapper bound the resolved native ELF binary, never codex.js.
        let bwrap_argv = std::fs::read_to_string(bin_dir.join("bwrap.argv")).unwrap();
        assert!(
            bwrap_argv.contains(canonical_native.to_str().unwrap())
                && !bwrap_argv.contains("codex.js"),
            "{bwrap_argv}"
        );

        // AC1/AC3: also refuse shared group-writable directories, replaceable
        // non-sticky ancestors (0o777 parent above a clean 0o755 child dir), and
        // owner-writable lane roots outside the checkout (e.g. CARGO_TARGET_DIR).
        assert!(check_owner_and_mode(
            "ancestor directory",
            Path::new("/shared/bin"),
            1000,
            100,
            0o770,
            1000,
            0,
            Some(1000),
            false,
        )
        .unwrap_err()
        .to_string()
        .contains("group-writable"));
        assert!(check_owner_and_mode(
            "ancestor directory",
            Path::new("/usr/local/bin"),
            0,
            50,
            0o775,
            1000,
            0,
            Some(1000),
            true,
        )
        .unwrap_err()
        .to_string()
        .contains("group-writable"));
        assert!(check_owner_and_mode(
            "ancestor directory",
            Path::new("/sticky-root"),
            0,
            0,
            0o1777,
            1000,
            0,
            Some(1000),
            false,
        )
        .unwrap_err()
        .to_string()
        .contains("world-writable"));
        assert!(check_owner_and_mode(
            "ancestor directory",
            Path::new("/sticky-root"),
            0,
            0,
            0o1777,
            1000,
            0,
            Some(1000),
            true,
        )
        .is_ok());
        assert!(check_owner_and_mode(
            "ancestor directory",
            Path::new("/other/bin"),
            2000,
            2000,
            0o755,
            1000,
            0,
            Some(1000),
            true,
        )
        .unwrap_err()
        .to_string()
        .contains("untrusted owner"));
        let bad_ancestor = root.path().join("replaceable-ancestor");
        let nested_clean = bad_ancestor.join("clean-bin");
        std::fs::create_dir_all(&nested_clean).unwrap();
        script(&nested_clean, "codex", "#!/bin/sh\nexit 72\n");
        std::fs::set_permissions(&nested_clean, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&bad_ancestor, std::fs::Permissions::from_mode(0o777)).unwrap();
        let lane_root = tempfile::tempdir().unwrap();
        let lane_bin = lane_root.path().join("bin");
        std::fs::create_dir_all(&lane_bin).unwrap();
        script(&lane_bin, "codex", "#!/bin/sh\nexit 73\n");
        std::fs::set_permissions(&lane_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let all_bad_then_good_path = format!(
            "{}:{}:{}:/usr/bin:/bin",
            nested_clean.display(),
            lane_bin.display(),
            bin_dir.display()
        );
        let lane_env = vars(&[
            ("PATH", &all_bad_then_good_path),
            ("HOME", "/nonexistent"),
            (
                "CARGO_TARGET_DIR",
                lane_root.path().to_str().expect("utf8 lane root"),
            ),
        ]);
        assert_eq!(
            RunnerCall {
                agent: vendor("codex"),
                ..call(checkout.path(), &lane_env)
            }
            .program()
            .unwrap(),
            canonical_native
        );
        for (bad_dir, expected_substr, extra_env) in [
            (&nested_clean, "world-writable", Vec::new()),
            (
                &lane_bin,
                "writable root",
                vec![(
                    "CARGO_TARGET_DIR",
                    lane_root.path().to_str().expect("utf8 lane root"),
                )],
            ),
        ] {
            let p = format!("{}:/usr/bin:/bin", bad_dir.display());
            let mut pairs = vec![("PATH", p.as_str()), ("HOME", "/nonexistent")];
            pairs.extend(extra_env);
            let bad_env = vars(&pairs);
            let err = RunnerCall {
                agent: vendor("codex"),
                ..call(checkout.path(), &bad_env)
            }
            .program()
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(expected_substr),
                "expected {expected_substr:?} in: {err}"
            );
        }

        // When ONLY a planted shim in checkout or world-writable dir is on PATH, program() fails closed.
        let only_checkout_env = vars(&[
            (
                "PATH",
                &format!("{}:/usr/bin:/bin", checkout_shim_dir.display()),
            ),
            ("HOME", "/nonexistent"),
        ]);
        let err = RunnerCall {
            agent: vendor("codex"),
            ..call(checkout.path(), &only_checkout_env)
        }
        .program()
        .unwrap_err()
        .to_string();
        assert!(err.contains("outside the checkout"), "{err}");
        let only_writable_env = vars(&[
            (
                "PATH",
                &format!("{}:/usr/bin:/bin", writable_shim_dir.display()),
            ),
            ("HOME", "/nonexistent"),
        ]);
        let err = RunnerCall {
            agent: vendor("codex"),
            ..call(checkout.path(), &only_writable_env)
        }
        .program()
        .unwrap_err()
        .to_string();
        assert!(err.contains("world-writable"), "{err}");

        // AC5 / STRICT check (a): Exact per-vendor credential set passed into the runner.
        let path = format!("{}:/usr/bin:/bin", bin_dir.display());
        let all_creds_env = vars(&[
            ("PATH", &path),
            ("HOME", "/nonexistent"),
            ("ANTHROPIC_API_KEY", "sentinel-secret-anth-key"),
            ("ANTHROPIC_AUTH_TOKEN", "sentinel-secret-anth-auth"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "sentinel-secret-claude-oauth"),
            ("OPENAI_API_KEY", "sentinel-secret-openai-key"),
            ("CODEX_API_KEY", "sentinel-secret-codex-key"),
            ("GEMINI_API_KEY", "sentinel-secret-gemini-key"),
            ("GOOGLE_API_KEY", "sentinel-secret-google-key"),
            ("GH_TOKEN", "sentinel-secret-gh-token"),
            ("AIDA_SESSION_GRANT", "sentinel-secret-grant"),
        ]);
        let all_cred_names = BTreeSet::from([
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GH_TOKEN",
            "AIDA_SESSION_GRANT",
        ]);
        let seen_cred_keys = |output: &str| -> BTreeSet<String> {
            output
                .lines()
                .filter_map(|l| l.strip_prefix("env="))
                .filter_map(|kv| kv.split('=').next())
                .filter(|k| all_cred_names.contains(k))
                .map(str::to_owned)
                .collect()
        };
        for (vendor_name, expected_keys) in [
            (
                "claude",
                BTreeSet::from([
                    "ANTHROPIC_API_KEY".to_owned(),
                    "ANTHROPIC_AUTH_TOKEN".to_owned(),
                    "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
                ]),
            ),
            ("codex", BTreeSet::from(["OPENAI_API_KEY".to_owned()])),
            ("agy", BTreeSet::from(["GEMINI_API_KEY".to_owned()])),
        ] {
            let v_out = RunnerCall {
                agent: vendor(vendor_name),
                ..call(checkout.path(), &all_creds_env)
            }
            .run("hello")
            .unwrap();
            assert_eq!(
                seen_cred_keys(&v_out),
                expected_keys,
                "exact credential set mismatch for {vendor_name}:\n{v_out}"
            );
        }
        // When subscription login files exist on disk under HOME, pay-per-token
        // API keys (ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, OPENAI_API_KEY,
        // CODEX_API_KEY, GEMINI_API_KEY, GOOGLE_API_KEY) are never forwarded.
        let sub_home = tempfile::tempdir().unwrap();
        for rel in [
            ".claude/.credentials.json",
            ".codex/auth.json",
            ".gemini/antigravity-cli/antigravity-oauth-token",
        ] {
            let p = sub_home.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "subscription-login").unwrap();
        }
        let mut sub_env = all_creds_env.clone();
        for (k, v) in &mut sub_env {
            if k == "HOME" {
                *v = sub_home.path().as_os_str().to_owned();
            }
        }
        for (vendor_name, expected_keys) in [
            (
                "claude",
                BTreeSet::from(["CLAUDE_CODE_OAUTH_TOKEN".to_owned()]),
            ),
            ("codex", BTreeSet::new()),
            ("agy", BTreeSet::new()),
        ] {
            let v_out = RunnerCall {
                agent: vendor(vendor_name),
                ..call(checkout.path(), &sub_env)
            }
            .run("hello")
            .unwrap();
            assert_eq!(
                seen_cred_keys(&v_out),
                expected_keys,
                "subscription must suppress billed API keys for {vendor_name}:\n{v_out}"
            );
            if vendor_name == "agy" {
                assert!(
                    !v_out.contains(r#""modelProvider":"gemini""#),
                    "subscription agy must not switch modelProvider to gemini:\n{v_out}"
                );
            }
        }
        // Synonym-only environment also yields the exact canonical key per vendor.
        let agy_runner = RunnerCall {
            agent: vendor("agy"),
            ..call(checkout.path(), &env)
        };
        let agy_out = agy_runner.run("hello").unwrap();
        assert_eq!(
            seen_cred_keys(&agy_out),
            BTreeSet::from(["GEMINI_API_KEY".to_owned()])
        );
        assert!(
            agy_out.contains("env=GEMINI_API_KEY=gem-google-synonym")
                && agy_out.contains(r#""modelProvider":"gemini""#)
                && !agy_out.contains("arg=--print="),
            "{agy_out}"
        );

        // AC3: a native binary symlinked into the checkout under review is refused.
        let inside_bin = script(checkout.path(), "planted-codex", DUMP);
        std::fs::remove_file(&native_bin).unwrap();
        std::os::unix::fs::symlink(&inside_bin, &native_bin).unwrap();
        let err = runner.program().unwrap_err().to_string();
        assert!(err.contains("outside the checkout"), "{err}");

        // AC3: a missing native binary fails closed with a named next step.
        std::fs::remove_file(&native_bin).unwrap();
        let err = format!("{:#}", runner.program().unwrap_err());
        assert!(
            err.contains("native executable missing")
                && err.contains("reinstall the Codex package"),
            "{err}"
        );

        // Clean QuotaExceeded message when codex hits its usage limit.
        script(
            &native_dir,
            "codex",
            "#!/bin/sh\ncat >/dev/null\n\
             echo 'WARN codex_core: failed to spawn code-mode host' >&2\n\
             echo 'ERROR: You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at 5:41 PM.' >&2\n\
             exit 1\n",
        );
        let err = runner.run("hello").unwrap_err();
        let quota = err
            .downcast_ref::<QuotaExceeded>()
            .expect("typed quota cause");
        assert_eq!(quota.vendor, "codex");
        let msg = err.to_string();
        assert_eq!(
            msg,
            "codex hit its usage or rate limit (You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at 5:41 PM.); pick another agent with --agent claude, or retry after the limit resets"
        );
        assert!(!msg.contains("code-mode"), "{msg}");

        // Clean QuotaExceeded message when agy hits Gemini API RESOURCE_EXHAUSTED / depleted prepayment credits.
        script(
            &bin_dir,
            "agy",
            "#!/bin/sh\ncat >/dev/null\n\
             echo 'AGY_ERROR: {\"short_error\":\"agent executor error: generating and executing: Error 402, Message: Your prepayment credits are depleted. Please go to AI Studio at https://ai.studio/projects to manage your project and billing. , Status: RESOURCE_EXHAUSTED, Details: []\",\"status\":\"RESOURCE_EXHAUSTED\"}' >&2\n\
             exit 3\n",
        );
        let agy_err = agy_runner.run("hello").unwrap_err();
        let agy_quota = agy_err
            .downcast_ref::<QuotaExceeded>()
            .expect("typed agy quota cause");
        assert_eq!(agy_quota.vendor, "agy");
        assert_eq!(
            agy_err.to_string(),
            "agy hit its usage or rate limit (Your prepayment credits are depleted. Please go to AI Studio at https://ai.studio/projects to manage your project and billing.); pick another agent with --agent claude or --agent codex, or retry after the limit resets"
        );

        // AC7 / STRICT check (b): Sentinel credential values never appear in argv,
        // bwrap.argv, QuotaExceeded (detail or Display), AuthRequired, or general error messages.
        let sentinels = [
            "sentinel-secret-anth-key",
            "sentinel-secret-anth-auth",
            "sentinel-secret-claude-oauth",
            "sentinel-secret-openai-key",
            "sentinel-secret-codex-key",
            "sentinel-secret-gemini-key",
            "sentinel-secret-google-key",
            "sentinel-secret-gh-token",
            "sentinel-secret-grant",
        ];
        let leak_line = sentinels.join(" ");
        for (stderr_line, kind) in [
            (
                format!("ERROR: You have hit your usage limit ({leak_line})"),
                "quota",
            ),
            (format!("ERROR: 401 unauthorized ({leak_line})"), "auth"),
            (
                format!("ERROR: unexpected upstream failure ({leak_line})"),
                "general",
            ),
        ] {
            script(
                &native_dir,
                "codex",
                &format!("#!/bin/sh\ncat >/dev/null\necho '{stderr_line}' >&2\nexit 1\n"),
            );
            let err = RunnerCall {
                agent: vendor("codex"),
                ..call(checkout.path(), &all_creds_env)
            }
            .run("hello")
            .unwrap_err();
            let rendered = format!("{err:#}");
            for s in sentinels {
                assert!(
                    !rendered.contains(s),
                    "sentinel {s} leaked in {kind} error: {rendered}"
                );
            }
            assert!(rendered.contains("[REDACTED]"), "{rendered}");
            if kind == "quota" {
                let q = err.downcast_ref::<QuotaExceeded>().unwrap();
                for s in sentinels {
                    assert!(
                        !q.detail.contains(s),
                        "sentinel {s} leaked in QuotaExceeded.detail: {}",
                        q.detail
                    );
                }
            }
        }

        // Redaction runs BEFORE STDERR_TAIL truncation (so a secret split across
        // the 600-byte cut boundary cannot leak), and QuotaExceeded detail is
        // capped to a bounded length even on a huge stderr line.
        let pad_after = "x".repeat(STDERR_TAIL - 15);
        script(
            &native_dir,
            "codex",
            &format!(
                "#!/bin/sh\ncat >/dev/null\necho 'prefix sentinel-secret-openai-key {pad_after}' >&2\nexit 1\n"
            ),
        );
        let split_err = format!(
            "{:#}",
            RunnerCall {
                agent: vendor("codex"),
                ..call(checkout.path(), &all_creds_env)
            }
            .run("hello")
            .unwrap_err()
        );
        assert!(
            !split_err.contains("openai-key") && !split_err.contains("sentinel-secret"),
            "split boundary leaked credential fragment: {split_err}"
        );
        assert!(split_err.contains("[REDACTED]"), "{split_err}");

        let huge_tail = "z".repeat(4096);
        script(
            &native_dir,
            "codex",
            &format!(
                "#!/bin/sh\ncat >/dev/null\necho 'ERROR: You have hit your usage limit sentinel-secret-openai-key {huge_tail}' >&2\nexit 1\n"
            ),
        );
        let huge_quota_err = RunnerCall {
            agent: vendor("codex"),
            ..call(checkout.path(), &all_creds_env)
        }
        .run("hello")
        .unwrap_err();
        let huge_q = huge_quota_err
            .downcast_ref::<QuotaExceeded>()
            .expect("bounded quota error");
        assert!(
            huge_q.detail.len() <= 245,
            "quota detail not bounded: {} bytes",
            huge_q.detail.len()
        );
        assert!(
            !huge_q.detail.contains("sentinel-secret-openai-key"),
            "quota detail leaked secret: {}",
            huge_q.detail
        );

        // Keyring helper boundary: isolated mode (-I) + private stage_dir cwd,
        // bounded deadline, and bounded output cap.
        let stage_dir = tempfile::tempdir().unwrap();
        let slow_helper = script(
            &bin_dir,
            "slow-py",
            "#!/bin/sh\nsleep 10\necho should-not-stage\n",
        );
        assert!(
            run_keyring_helper(
                &slow_helper,
                stage_dir.path(),
                &[],
                "svc",
                "user",
                Duration::from_millis(120),
                KEYRING_SECRET_CAP,
            )
            .is_none(),
            "hanging keyring helper must fail closed at deadline"
        );
        let huge_helper = script(
            &bin_dir,
            "huge-py",
            "#!/bin/sh\nhead -c 2048 /dev/zero | tr '\\0' 'A'\n",
        );
        assert!(
            run_keyring_helper(
                &huge_helper,
                stage_dir.path(),
                &[],
                "svc",
                "user",
                Duration::from_secs(2),
                256,
            )
            .is_none(),
            "oversized keyring output must fail closed without staging partial data"
        );
        let arg_check_helper = script(
            &bin_dir,
            "argcheck-py",
            "#!/bin/sh\nprintf '%s|%s' \"$1\" \"$PWD\"\n",
        );
        let arg_out = run_keyring_helper(
            &arg_check_helper,
            stage_dir.path(),
            &[],
            "svc",
            "user",
            Duration::from_secs(2),
            1024,
        )
        .expect("helper output");
        let arg_str = String::from_utf8(arg_out).unwrap();
        assert_eq!(
            arg_str,
            format!("-I|{}", stage_dir.path().display()),
            "keyring helper must pass -I and run in private stage_dir cwd"
        );
    }

    // trace:BUG-b6b1278890774ef993d2ebc327862470-632 | ai:antigravity
    #[test]
    fn bug2901_ac1_owner_and_mode_diagnostics_report_exact_path_mode_owner_and_keep_decisions() {
        use std::os::unix::fs::PermissionsExt;
        let chk = |kind, p, uid, gid, mode, sticky| {
            check_owner_and_mode(
                kind,
                Path::new(p),
                uid,
                gid,
                mode,
                1000,
                0,
                Some(1000),
                sticky,
            )
        };
        // Refusal messages include lossless path, 4-digit octal mode, owner uid, gid, and effective uid.
        let e_own = chk("executable", "/opt/bin/codex", 2000, 2001, 0o100755, false)
            .unwrap_err()
            .to_string();
        assert!(e_own.contains("untrusted owner") && e_own.contains("/opt/bin/codex"));
        assert!(e_own.contains(
            "owner uid 2000, gid 2001, effective uid 1000, expected 1000 or 0, mode 0o0755"
        ));

        let e_world = chk("executable", "/opt/bin/codex", 0, 50, 0o100777, false)
            .unwrap_err()
            .to_string();
        assert!(e_world.contains("world-writable") && e_world.contains("/opt/bin/codex"));
        assert!(e_world.contains("mode 0o0777, owner uid 0, gid 50, effective uid 1000"));

        let e_grp = chk("ancestor directory", "/shared/tools", 0, 50, 0o40775, true)
            .unwrap_err()
            .to_string();
        assert!(e_grp.contains("group-writable") && e_grp.contains("/shared/tools"));
        assert!(e_grp.contains("mode 0o0775, owner uid 0, gid 50, effective uid 1000"));

        // Non-UTF-8 Unix path bytes are escaped losslessly.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = std::ffi::OsStr::from_bytes(b"/opt/bin/bad\xffcodex");
            let e_bin = check_owner_and_mode(
                "executable",
                Path::new(raw),
                1000,
                1000,
                0o100757,
                1000,
                0,
                Some(1000),
                false,
            )
            .unwrap_err()
            .to_string();
            assert!(
                !e_bin.contains('\u{fffd}') && e_bin.contains("\\xFF"),
                "{e_bin}"
            );
        }
        let (co, bad_dir, ok_dir) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        script(bad_dir.path(), "codex", "#!/bin/sh\n");
        std::fs::set_permissions(bad_dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let bad_only = vars(&[("PATH", &bad_dir.path().display().to_string())]);
        let r_bad = RunnerCall {
            agent: vendor("codex"),
            ..call(co.path(), &bad_only)
        };
        assert!(r_bad
            .resolve_vendor_on_path(vendor("codex").unwrap())
            .unwrap_err()
            .to_string()
            .contains("world-writable"));
        let trusted_candidate = script(ok_dir.path(), "codex", "#!/bin/sh\n");
        let both = vars(&[(
            "PATH",
            &format!("{}:{}", bad_dir.path().display(), ok_dir.path().display()),
        )]);
        let r_both = RunnerCall {
            agent: vendor("codex"),
            ..call(co.path(), &both)
        };
        assert!(r_both
            .resolve_vendor_on_path(vendor("codex").unwrap())
            .unwrap()
            .is_some());
        std::fs::set_permissions(&trusted_candidate, std::fs::Permissions::from_mode(0o777))
            .unwrap();
        let err = r_both
            .resolve_vendor_on_path(vendor("codex").unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("executable must not be world-writable"),
            "{err}"
        );

        let e_sticky_parent = chk("ancestor directory", "/var/shared", 0, 0, 0o41777, false)
            .unwrap_err()
            .to_string();
        assert!(e_sticky_parent.contains("world-writable") && e_sticky_parent.contains("0o1777"));

        // Acceptance decisions stay identical to main.
        assert!(chk("executable", "/usr/bin/codex", 0, 0, 0o100755, false).is_ok());
        assert!(chk("executable", "/home/u/codex", 1000, 1000, 0o100775, false).is_ok());
        assert!(chk("ancestor directory", "/var/shared", 0, 0, 0o41777, true).is_ok());
        assert!(chk(
            "ancestor directory",
            "/home/u/bin",
            1000,
            100,
            0o40775,
            false
        )
        .is_err());
    }
}
