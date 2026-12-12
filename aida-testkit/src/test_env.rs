//! Test-only env var guard — RAII pattern that serialises process-global
//! env-var swaps so parallel tests within the same process don't trample
//! each other's state. The BUG-371 anti-pattern this module exists to
//! prevent: a test mutates `std::env::set_var("FOO", "x")` without a
//! lock, a sibling test running in parallel reads `FOO`, and the two
//! collide intermittently — symptoms are flaky CI, NotFound at file
//! unwraps, and tests that pass in serial but fail under `--test-threads`.
//!
//! See `.aida/discipline/test-isolation.md` for the full pattern and
//! the per-test temp-path variant (Codex's BUG-371 fix) used when the
//! state crosses a subprocess boundary instead of staying in-process.
//!
//! BUG-697: module-local mutexes (`with_env_vars` in `advisor.rs`, the
//! `with_env` helpers in `glyphs.rs` / `first_run.rs`, `user_alias.rs`,
//! `workflow_hints`, the `OS_WRAP` / `HEADLESS_VENDOR` / `PATH` locks in
//! `session.rs` / `main.rs`) predate this helper. The old claim that they
//! "guard a distinct key so they don't race" was WRONG: `std::env::set_var`
//! mutates the process-global `environ` and is not thread-safe *across keys*
//! (a `setenv` can realloc `environ` while another thread `getenv`s an
//! unrelated key), so a swap under one lock genuinely data-races a read
//! under another. They now all acquire the SAME [`env_lock`] so every
//! env-touching test — whatever helper it uses — serialises against every
//! other. New tests should reach for `EnvVarGuard` rather than coining a
//! local mutex. trace:TASK-521 trace:BUG-697 | ai:claude

// trace:TASK-3784 | ai:codex

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Set by the live-bwrap CI gate: a test that cannot get bwrap fails rather
/// than skipping.
pub const REQUIRE_BWRAP_LIVE_ENV: &str = "AIDA_REQUIRE_BWRAP_LIVE";

/// Set by the live Codex containment suite: same contract as
/// [`REQUIRE_BWRAP_LIVE_ENV`].
// trace:BUG-2858 | ai:claude
pub const REQUIRE_CODEX_CONTAINMENT_LIVE_ENV: &str = "AIDA_REQUIRE_CODEX_CONTAINMENT_LIVE";

// trace:TASK-3838 | ai:codex
pub const BWRAP_FIXTURE_PREFIX: &str = "aida-bwrap-fixture-";

/// Prefer scratch outside Cargo's target and the private /tmp mount.
/// Use the workspace target as the legacy parent when no override is supplied.
pub fn bwrap_fixture_scratch(previous: Option<PathBuf>) -> anyhow::Result<BwrapFixtureScratch> {
    let env = aida_core::exec_context::Environment::capture();
    let targets = bwrap_fixture_cargo_targets(&env)?;
    let previous = previous.as_deref().unwrap_or(&targets[0]);
    let path = |key: &str| env.get(key).filter(|p| !p.is_empty()).map(Path::new);
    let parents = [
        path("AIDA_TEST_SCRATCH"),
        Some(Path::new("/var/tmp")),
        path("XDG_RUNTIME_DIR"),
    ];
    let ci = env.get("CI") == Some(OsStr::new("true"));
    // The workspace's legacy target may differ from the active build cache.
    let active = if path("CARGO_TARGET_DIR").is_some() {
        &targets[1..]
    } else {
        &targets
    };
    let dir = select_bwrap_scratch(parents, previous, active, ci)?;
    eprintln!(
        "bwrap fixture scratch parent: {}",
        dir.path().parent().unwrap().display()
    );
    Ok(BwrapFixtureScratch {
        dir: Some(dir),
        targets,
    })
}

fn select_bwrap_scratch(
    parents: [Option<&Path>; 3],
    previous: &Path,
    targets: &[PathBuf],
    ci: bool,
) -> anyhow::Result<tempfile::TempDir> {
    for parent in parents.into_iter().flatten().chain([previous]) {
        if let Ok(dir) = create_bwrap_fixture_scratch(parent, targets, None) {
            return Ok(dir);
        }
    }
    create_bwrap_fixture_scratch(previous, targets, Some(ci))
}

/// Owns fixture cleanup and checks this fixture's unique name in each target.
pub struct BwrapFixtureScratch {
    dir: Option<tempfile::TempDir>,
    targets: Vec<PathBuf>,
}

impl BwrapFixtureScratch {
    pub fn path(&self) -> &Path {
        self.dir.as_ref().unwrap().path()
    }
}

impl Drop for BwrapFixtureScratch {
    fn drop(&mut self) {
        let name = self.path().file_name().unwrap().to_owned();
        let cleanup = self.dir.take().unwrap().close();
        let check = self.targets.iter().try_for_each(|target| {
            let path = target.join(&name);
            match path.symlink_metadata() {
                Ok(_) => anyhow::bail!("fixture scratch under Cargo target: {}", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
            }
        });
        if let Err(err) = check.and(cleanup.map_err(Into::into)) {
            eprintln!("bwrap fixture teardown: {err:#}");
            assert!(std::thread::panicking(), "bwrap fixture teardown: {err:#}");
        }
    }
}

fn bwrap_fixture_cargo_targets(
    env: &aida_core::exec_context::Environment,
) -> anyhow::Result<Vec<PathBuf>> {
    use anyhow::Context;

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut targets = Vec::new();
    // Cargo can start from the workspace while libtest runs from a member.
    let configured = env
        .get("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    for target in [workspace.join("target")]
        .into_iter()
        .chain(configured.map(|path| workspace.join(path)))
    {
        match target.canonicalize() {
            Ok(path) => targets.push(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => targets.push(target),
            Err(err) => return Err(err).with_context(|| format!("resolve {}", target.display())),
        }
    }
    Ok(targets)
}

fn create_bwrap_fixture_scratch(
    parent: &Path,
    cargo_targets: &[PathBuf],
    fallback_ci: Option<bool>, // None probes; Some uses the legacy parent after probes fail.
) -> anyhow::Result<tempfile::TempDir> {
    use anyhow::{ensure, Context};

    let parent = match parent.canonicalize() {
        Err(err) if fallback_ci.is_some() && err.kind() == std::io::ErrorKind::NotFound => {
            parent.to_owned()
        }
        result => result.with_context(|| format!("resolve {}", parent.display()))?,
    };
    if fallback_ci.is_none() {
        let tmp = Path::new("/tmp").canonicalize().context("resolve /tmp")?;
        ensure!(!parent.starts_with(tmp), "scratch is under /tmp");
    }
    ensure!(!parent.starts_with("/dev/shm"), "scratch is under /dev/shm");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;

        // A legacy parent may not exist yet. Check its filesystem before mkdir.
        let ancestor = parent.ancestors().find(|p| p.is_dir());
        let ancestor = ancestor.context("no scratch ancestor")?;
        let path = std::ffi::CString::new(ancestor.as_os_str().as_bytes())?;
        let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: statfs fills info on success, and path is NUL-terminated.
        let status = unsafe { libc::statfs(path.as_ptr(), info.as_mut_ptr()) };
        ensure!(status == 0, "statfs: {}", std::io::Error::last_os_error());
        let info = unsafe { info.assume_init() };
        let fs_type = info.f_type;
        // The legacy BUG-2169 caller binds its private TMPDIR fixture back in.
        let restored =
            fallback_ci.is_some() && parent.starts_with("/tmp") && parent == std::env::temp_dir();
        let private_tmpfs = if fs_type == libc::TMPFS_MAGIC && parent.starts_with("/var/tmp") {
            let mut mount = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: statvfs writes the result for the same checked filesystem path.
            let status = unsafe { libc::statvfs(path.as_ptr(), mount.as_mut_ptr()) };
            ensure!(status == 0, "statvfs: {}", std::io::Error::last_os_error());
            let flags = unsafe { mount.assume_init() }.f_flag as u64;
            // A missing parent is still unresolved, so resolve what was measured.
            let measured = ancestor.canonicalize().context("resolve ancestor")?;
            bounded_private_fixture_tmpfs(&parent, &measured, &info, flags)
        } else {
            false
        };
        ensure!(
            fs_type != libc::TMPFS_MAGIC || restored || private_tmpfs,
            "tmpfs parent"
        );
    }
    if let Some(target) = cargo_targets
        .iter()
        .find(|target| fallback_ci != Some(false) && parent.starts_with(target))
    {
        anyhow::bail!(
            "{} is inside Cargo target {}",
            parent.display(),
            target.display()
        );
    }
    if fallback_ci.is_some() {
        std::fs::create_dir_all(&parent)?;
    }
    tempfile::Builder::new()
        .prefix(BWRAP_FIXTURE_PREFIX)
        .tempdir_in(&parent)
        .with_context(|| format!("create fixture scratch in {}", parent.display()))
}

// A CI runner can have a small private tmpfs at /var/tmp. `measured` is the
// resolved ancestor that `info` and `flags` describe: above /var/tmp it says
// nothing about a mount there, and a link can lead it elsewhere.
// trace:TASK-HOME-2174 | ai:claude
#[cfg(target_os = "linux")]
fn bounded_private_fixture_tmpfs(
    parent: &Path,
    measured: &Path,
    info: &libc::statfs,
    flags: u64,
) -> bool {
    let required = (libc::ST_NOSUID | libc::ST_NODEV) as u64;
    let capacity = (info.f_blocks as u128).checked_mul(info.f_bsize as u128);
    [parent, measured].iter().all(|p| p.starts_with("/var/tmp"))
        && info.f_type == libc::TMPFS_MAGIC
        && flags & required == required
        && flags & (libc::ST_NOEXEC as u64) == 0
        // A tmpfs without a size limit reports zero blocks.
        && capacity.is_some_and(|bytes| (1..=2 * 1024 * 1024 * 1024).contains(&bytes))
}

#[cfg(test)]
mod bwrap_scratch_tests;

/// PATH readers in production code do not take ENV_LOCK. Run a PATH-changing
/// test as one exact test in its own process, before constructing any fixture.
/// Returns true in the parent after the child passed, so the caller returns.
// trace:BUG-1994 trace:TASK-2189 | ai:codex
pub fn run_path_isolated_test() -> bool {
    run_path_isolated_test_output().is_some()
}

/// [`run_path_isolated_test`] that hands the parent the passed child's
/// output, so a test can assert what the code under test never printed.
/// Returns None in the child.
// trace:BUG-2119 | ai:claude
pub fn run_path_isolated_test_output() -> Option<std::process::Output> {
    run_path_isolated_test_output_with_cwd(false, &[], false)
}

/// [`run_path_isolated_test`] in a PID namespace of its own with its own
/// `/proc`, for tests that run a real process scan: in a user namespace (the
/// lane sandbox) the kernel hides other processes of this user, so a scan of
/// the host answers "unknown". Without a namespace, one stderr line says so.
// trace:BUG-2842 | ai:claude
pub fn run_pid_isolated_test() -> bool {
    pid_isolated_test_output().is_some()
}

// The passed child's output and whether it ran in its own PID namespace.
// trace:BUG-2842 | ai:claude
fn pid_isolated_test_output() -> Option<(std::process::Output, bool)> {
    use std::io::Write as _;
    let mut namespace = false;
    if !is_path_isolated_process() {
        let probe = std::process::Command::new("unshare")
            .args(PID_NAMESPACE.split(' '))
            .arg("true")
            .output();
        namespace = matches!(&probe, Ok(out) if out.status.success());
        if !namespace {
            let name = std::thread::current().name().unwrap_or("?").to_string();
            // Not `eprintln!`: libtest hides that when the test passes.
            let _ = writeln!(std::io::stderr(), "{}", no_pid_ns_line(&name, &probe));
        }
    }
    run_path_isolated_test_output_with_cwd(false, &[], namespace).map(|out| (out, namespace))
}

/// The test's name, and the exit status with `unshare`'s first error line.
// trace:BUG-2842 | ai:claude
fn no_pid_ns_line(test: &str, probe: &std::io::Result<std::process::Output>) -> String {
    let cause = match probe {
        Ok(out) => match String::from_utf8_lossy(&out.stderr).lines().next() {
            Some(first) if !first.trim().is_empty() => format!("{}: {}", out.status, first.trim()),
            _ => out.status.to_string(),
        },
        Err(err) => format!("unshare: {err}"),
    };
    format!("NO PID NAMESPACE {test}: it scans the host's processes ({cause})")
}

const PID_NAMESPACE: &str = "--user --map-current-user --pid --fork --kill-child --mount-proc --";

/// Isolate a test that does not need the invoking repository, with a scratch cwd
/// that remains alive even if a sibling removes the parent process's cwd.
// trace:BUG-2623 | ai:codex
pub fn run_path_isolated_test_in_scratch() -> bool {
    run_path_isolated_test_output_with_cwd(true, &[], false).is_some()
}

/// Preserve the scratch choices and target in isolated bwrap fixture tests.
pub fn run_path_isolated_bwrap_fixture_test() -> bool {
    let keys = [
        "CI",
        "CARGO_TARGET_DIR",
        "AIDA_TEST_SCRATCH",
        "XDG_RUNTIME_DIR",
    ];
    run_path_isolated_test_output_with_cwd(false, &keys, false).is_some()
}

fn run_path_isolated_test_output_with_cwd(
    scratch_cwd: bool,
    keys: &[&str],
    pid_namespace: bool,
) -> Option<std::process::Output> {
    let thread = std::thread::current();
    let name = thread.name().expect("libtest thread name");
    if is_path_isolated_process() {
        assert_eq!(std::env::var("AIDA_TEST_PATH_CHILD").unwrap(), name);
        return None;
    }
    assert!(
        !holds_env_lock(),
        "isolate before taking an environment guard"
    );
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".gitconfig"),
        "[user]\nname = AIDA Test\nemail = test@example.invalid\n[init]\ndefaultBranch = main\n",
    )
    .unwrap();
    let exe = std::env::current_exe().expect("resolve current test executable");
    let mut command = std::process::Command::new(&exe);
    if pid_namespace {
        // The shell is PID 1 and reaps orphans; the test is its child.
        let shell = ["sh", "-c", "\"$0\" \"$@\"; exit $?"];
        command = std::process::Command::new("unshare");
        command.args(PID_NAMESPACE.split(' ')).args(shell).arg(&exe);
    }
    // Repository-dependent tests retain the invoking cwd by default.
    // trace:BUG-2623 | ai:codex
    if scratch_cwd {
        command.current_dir(home.path());
    }
    let env = aida_core::exec_context::Environment::capture();
    command
        .env_clear()
        .envs(
            keys.iter()
                .filter_map(|&key| env.get(key).map(|value| (key, value))),
        )
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        // The pre-main test-home constructor uses PID-based names and sweeps
        // stale homes. Native seats have separate PID namespaces but share
        // /tmp, so their equal PIDs must never share that constructor's root.
        // Keep every child's scratch files inside this parent's unique dir.
        // trace:TASK-2861 | ai:codex
        .env("TMPDIR", home.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("AIDA_TEST_PATH_CHILD", name)
        .args(["--exact", "--nocapture", "--test-threads=1", name]);
    // Keep the constructor's real-home fence across env_clear. Without it the
    // child treats its assigned HOME as an operator home, replaces it with a
    // PID-named directory and sweeps sibling homes. PID namespaces can share
    // those names while their liveness probes cannot see each other's owners.
    // trace:TASK-2841 | ai:codex
    command.env(
        crate::test_home::REAL_HOMES_ENV,
        std::env::var_os(crate::test_home::REAL_HOMES_ENV)
            .expect("test constructor exports the real-home fence"),
    );
    // Some test binaries are linked against Rust libraries in cargo's search path.
    if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", path);
    }
    // The live-bwrap CI gate turns a bwrap skip into a failure; the child must
    // see it too, or an isolated live test skips silently under the gate.
    // trace:TASK-2161 trace:BUG-2858 | ai:claude
    for flag in [REQUIRE_BWRAP_LIVE_ENV, REQUIRE_CODEX_CONTAINMENT_LIVE_ENV] {
        if let Some(live) = env.get(flag) {
            command.env(flag, live);
        }
    }
    let output = command.output().expect("spawn isolated test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The child's output is captured, so re-emit its skip notices. Not with
    // `eprintln!`: libtest hides that when the parent passes.
    // trace:BUG-2858 | ai:claude
    for line in String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("SKIP"))
    {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "{line}");
    }
    assert!(
        output.status.success(),
        "isolated test {name} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
        "isolated test must actually run one test: {name}\n{stdout}"
    );
    Some(output)
}

// trace:BUG-1994 | ai:codex
pub fn is_path_isolated_process() -> bool {
    let Ok(name) = std::env::var("AIDA_TEST_PATH_CHILD") else {
        return false;
    };
    let args: Vec<_> = std::env::args().skip(1).collect();
    !name.is_empty()
        && args.len() == 4
        && args[0] == "--exact"
        && args[1] == "--nocapture"
        && args[2] == "--test-threads=1"
        && args[3] == name
}

// trace:BUG-1994 | ai:codex
// trace:TASK-1748 | ai:antigravity
pub fn require_path_mutation_scope(key: &str) {
    if key == "PATH" || key == "HOME" {
        assert!(
            is_path_isolated_process(),
            "{key} mutation requires run_path_isolated_test() before any fixture or env guard"
        );
    }
}

/// Global mutex serialising every env-var swap that routes through
/// `EnvVarGuard`. Coarse-grained on purpose: one lock for all vars
/// matches the underlying constraint (`std::env::set_var` is
/// process-global and not thread-safe across keys on most platforms),
/// and parallel tests don't need finer-grained locking — env-var
/// mutations are not hot.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Process-unique token for the calling thread. `ThreadId::as_u64` is
/// unstable, so [`env_lock`] mints its own monotonic token per thread to
/// detect same-thread reentrance. Tokens are never reused, so a finished
/// thread's token can never be mistaken for a live one. 0 means "unowned".
static NEXT_THREAD_TOKEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static THREAD_TOKEN: u64 = NEXT_THREAD_TOKEN.fetch_add(1, Ordering::Relaxed);
}

/// Token of the thread currently holding the env lock, or 0 when unheld.
static ENV_LOCK_OWNER: AtomicU64 = AtomicU64::new(0);

fn thread_token() -> u64 {
    THREAD_TOKEN.with(|t| *t)
}

/// TASK-1559: RAII wrapper around the env-lock guard that publishes the
/// owning thread on acquire and clears it on release. `Drop` for this struct
/// runs BEFORE its fields drop, so ownership is cleared while the mutex is
/// still held — a waiter that acquires next can never observe a stale owner.
/// It also runs on unwind, so a holder that panics does not leave ownership
/// pointing at a dead thread (which would wedge that thread's later
/// acquisitions into a spurious panic instead of succeeding).
pub struct EnvLockGuard {
    _inner: MutexGuard<'static, ()>,
}

impl Drop for EnvLockGuard {
    fn drop(&mut self) {
        ENV_LOCK_OWNER.store(0, Ordering::Release);
    }
}

/// BUG-697: the ONE process-global env lock. Every test helper that mutates
/// or reads env-derived state must serialise on this — the module-local
/// mutexes that used to guard individual keys now delegate here so a swap
/// under one helper can never overlap a read/swap under another (the
/// `setenv` realloc race). Poison-tolerant like the guards. Hold the returned
/// guard for the whole mutate→read→restore window; do NOT nest a second
/// acquisition (incl. an `EnvVarGuard`) under it — the lock is not reentrant,
/// and TASK-1559 makes nesting panic immediately rather than hang.
pub fn env_lock() -> EnvLockGuard {
    let me = thread_token();
    // TASK-1559: nesting is a hang, not an error, because the lock is not
    // reentrant — so detect it BEFORE blocking and report it instead. A
    // different thread's token here is ordinary contention: fall through and
    // block. Only this thread ever writes or clears its own token, so a
    // match cannot be a false positive.
    if ENV_LOCK_OWNER.load(Ordering::Acquire) == me {
        // A plain `panic!` rather than `assert_ne!`: the token values are an
        // implementation detail, and `assert_ne!` would append a confusing
        // "left: 1, right: 1" to the one message that has to be legible.
        panic!(
            "ENV_LOCK already held by this thread — do not nest env_lock() or \
             construct an EnvVarGuard/EnvVarsGuard inside an env_lock() scope. \
             Scope the guard to the window that needs it, or use EnvVarsGuard \
             to set several keys under a single acquisition. This panic \
             replaces the self-deadlock that nesting used to cause (TASK-1559)."
        );
    }
    let inner = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    ENV_LOCK_OWNER.store(me, Ordering::Release);
    EnvLockGuard { _inner: inner }
}

/// True when THIS thread is currently holding [`env_lock`] — i.e. whatever
/// the ambient env says right now, this test put it there on purpose and no
/// sibling can change it underneath.
///
/// BUG-1743: that distinction is what separates a test that *deliberately*
/// points an env-derived anchor somewhere (and is therefore serialised
/// against every other setter) from one that merely *inherited* a sibling's
/// pin and is about to write into a temp tree it does not own and cannot
/// keep alive. Only the second is a bug, and only this predicate can tell
/// them apart: the paths themselves are indistinguishable, since both are
/// `tempfile` roots under `/tmp`.
// trace:BUG-1743 | ai:claude
pub fn holds_env_lock() -> bool {
    ENV_LOCK_OWNER.load(Ordering::Acquire) == thread_token()
}

/// RAII guard that sets (or unsets) an env var for the guard's lifetime
/// and restores the prior value on drop. Holds `ENV_LOCK` for the whole
/// lifetime — drop the guard before constructing another for a
/// dependent test step, or the next `set`/`unset` will deadlock.
pub struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
    // _guard holds ENV_LOCK; field-ordered last so it drops after
    // `prev` is read by `Drop` — Rust drops fields in declaration order,
    // so the lock is the last thing released.
    _guard: EnvLockGuard,
}

/// Multi-key variant of [`EnvVarGuard`] for tests that need SEVERAL env
/// vars set simultaneously. `EnvVarGuard` holds `ENV_LOCK` for its whole
/// lifetime, so two `EnvVarGuard::set` calls deadlock — this acquires the
/// lock ONCE and sets/restores every key under it. trace:TASK-818
pub struct EnvVarsGuard {
    prev: Vec<(&'static str, Option<OsString>)>,
    _guard: EnvLockGuard,
    cleanup: Option<fn(&[(&'static str, Option<OsString>)])>,
}

impl EnvVarsGuard {
    /// Install an owner-specific cleanup, run before releasing the env lock.
    pub fn with_cleanup(mut self, cleanup: fn(&[(&'static str, Option<OsString>)])) -> Self {
        self.cleanup = Some(cleanup);
        self
    }

    /// Set each `(key, value)` for the guard's lifetime; restore prior
    /// values on drop. Same lock-poisoning tolerance as [`EnvVarGuard::set`].
    pub fn set(pairs: &[(&'static str, &str)]) -> Self {
        let owned: Vec<(&'static str, Option<&str>)> =
            pairs.iter().map(|(k, v)| (*k, Some(*v))).collect();
        Self::apply(&owned)
    }

    /// General form of [`Self::set`]: `Some(value)` sets the key, `None`
    /// REMOVES it, for the guard's lifetime. The removal case is what lets a
    /// test assert the *absent-env* behaviour hermetically — it both clears an
    /// ambient value and (because the guard holds `ENV_LOCK` for its whole
    /// lifetime) serialises against every sibling test that sets those same
    /// keys. A test that merely *reads* env-derived state through the code
    /// under test must hold one of these guards too, or it races the setters.
    // trace:TASK-148 | ai:claude
    pub fn apply(pairs: &[(&'static str, Option<&str>)]) -> Self {
        for (key, _) in pairs {
            require_path_mutation_scope(key);
        }
        let guard = env_lock();
        let mut prev = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            require_path_mutation_scope(key);
            prev.push((*key, std::env::var_os(key)));
            // SAFETY: serialised by ENV_LOCK.
            #[allow(unused_unsafe)]
            unsafe {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
        Self {
            prev,
            _guard: guard,
            cleanup: None,
        }
    }
}

impl EnvVarsGuard {
    /// Hold [`env_lock`] and remember each key's current value WITHOUT
    /// changing it; on drop every key is restored. For a test whose code
    /// under test may mutate the env (or would, if a guard regressed), so a
    /// failure cannot leave `PATH` / `LD_PRELOAD` poisoned for the rest of
    /// the test process.
    // trace:BUG-1627 | ai:claude
    pub fn snapshot(keys: &[&'static str]) -> Self {
        for key in keys {
            require_path_mutation_scope(key);
        }
        let guard = env_lock();
        let prev = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        Self {
            prev,
            _guard: guard,
            cleanup: None,
        }
    }

    pub fn set_key(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        require_path_mutation_scope(key);
        if !self.prev.iter().any(|(k, _)| *k == key) {
            self.prev.push((key, std::env::var_os(key)));
        }
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var(key, value);
        }
    }

    pub fn unset_key(&mut self, key: &'static str) {
        require_path_mutation_scope(key);
        if !self.prev.iter().any(|(k, _)| *k == key) {
            self.prev.push((key, std::env::var_os(key)));
        }
        #[allow(unused_unsafe)]
        unsafe {
            std::env::remove_var(key);
        }
    }
}

impl Drop for EnvVarsGuard {
    fn drop(&mut self) {
        // Reverse order, so a var applied after the ones it depends on (a
        // GIT_CONFIG_COUNT after its pairs) is removed before them.
        // trace:TASK-1979 | ai:claude
        for (key, prev) in self.prev.iter().rev() {
            // SAFETY: still holding ENV_LOCK via self._guard.
            #[allow(unused_unsafe)]
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
        if let Some(cleanup) = self.cleanup {
            cleanup(&self.prev);
        }
    }
}

impl EnvVarGuard {
    /// Set `key` to `value` for the guard's lifetime. Lock poisoning is
    /// tolerated (`into_inner` on a poisoned lock) so a panic in one
    /// test doesn't cascade into "every later test panics on lock
    /// acquisition" and mask the real failure.
    pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        require_path_mutation_scope(key);
        let guard = env_lock();
        let prev = std::env::var_os(key);
        // SAFETY: serialised by ENV_LOCK; no other test routed through
        // this helper mutates env vars without acquiring the same lock.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var(key, value);
        }
        Self {
            key,
            prev,
            _guard: guard,
        }
    }

    /// Remove `key` for the guard's lifetime. Same locking + restoration
    /// discipline as [`Self::set`].
    pub fn unset(key: &'static str) -> Self {
        require_path_mutation_scope(key);
        let guard = env_lock();
        let prev = std::env::var_os(key);
        // SAFETY: serialised by ENV_LOCK.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::remove_var(key);
        }
        Self {
            key,
            prev,
            _guard: guard,
        }
    }

    /// Mutate `key` to `value` while still holding the lock — equivalent
    /// to dropping and re-acquiring, but without the round trip. Used
    /// for tests that iterate over many values for the same key
    /// (`auto_bump_env_flag_respects_opt_out` is the canonical case).
    pub fn reset(&mut self, value: impl AsRef<OsStr>) {
        require_path_mutation_scope(self.key);
        // SAFETY: still holding ENV_LOCK via self._guard.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var(self.key, value);
        }
    }

    /// Companion to [`Self::reset`] for the unset case.
    pub fn reset_unset(&mut self) {
        require_path_mutation_scope(self.key);
        // SAFETY: still holding ENV_LOCK via self._guard.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::remove_var(self.key);
        }
    }

    /// Acquire the crate-wide env lock, prepend `dir` to `PATH`, and restore
    /// the previous `PATH` on drop. Allowed only in a one-test child process;
    /// a writer-only mutex cannot protect concurrent unlocked readers.
    // trace:TASK-1532 | ai:agy
    pub fn prepend_path(dir: impl AsRef<Path>) -> Self {
        require_path_mutation_scope("PATH");
        let guard = env_lock();
        let prev = std::env::var_os("PATH");
        let new = match &prev {
            Some(v) => {
                let mut s = std::ffi::OsString::from(dir.as_ref().as_os_str());
                s.push(":");
                s.push(v);
                s
            }
            None => dir.as_ref().as_os_str().to_os_string(),
        };
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var("PATH", &new);
        }
        Self {
            key: "PATH",
            prev,
            _guard: guard,
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: still holding ENV_LOCK via self._guard.
        #[allow(unused_unsafe)]
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

/// Pin the queue identity (`current_user_id` reads `AIDA_USER`) for a
/// queue-asserting test, holding the process-wide env lock for the guard's
/// lifetime. Without it, a parallel test that sets `AIDA_USER` under its own
/// guard can flip the identity between a fixture's queue writes, the code
/// under test, and the final `queue_list`, so the test reads (or writes) a
/// different user's queue file. Hold the guard for the whole test; do not
/// take another env guard under it.
// trace:BUG-1658 trace:BUG-1666 | ai:claude
pub fn pin_queue_user() -> EnvVarGuard {
    EnvVarGuard::set("AIDA_USER", "queue-fixture-user")
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-3784 | ai:codex
    #[test]
    fn owner_cleanup_runs_before_unlock_and_sees_added_keys() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static CALLED: AtomicBool = AtomicBool::new(false);
        fn cleanup(keys: &[(&'static str, Option<OsString>)]) {
            assert!(holds_env_lock());
            assert!(keys.iter().any(|(key, _)| *key == "AIDA_TESTKIT_CLEANUP"));
            CALLED.store(true, Ordering::SeqCst);
        }
        let mut guard = EnvVarsGuard::snapshot(&[]).with_cleanup(cleanup);
        guard.unset_key("AIDA_TESTKIT_CLEANUP");
        drop(guard);
        assert!(CALLED.load(Ordering::SeqCst));
        assert!(!holds_env_lock());
    }

    // Repository-dependent tests must keep the cwd from which they were invoked.
    // trace:BUG-2623 | ai:codex
    #[test]
    fn path_isolated_child_inherits_cwd_by_default() {
        if let Some(output) = run_path_isolated_test_output() {
            let expected = format!("inherited cwd: {:?}", std::env::current_dir().unwrap());
            assert!(String::from_utf8_lossy(&output.stdout).contains(&expected));
            return;
        }
        println!("inherited cwd: {:?}", std::env::current_dir().unwrap());
    }

    // The child constructor must keep the home supplied by this helper,
    // including its Git config, and must not add it to the real-home fence.
    // trace:TASK-2841 | ai:codex
    #[test]
    fn path_isolated_child_retains_assigned_home_and_fence() {
        if run_path_isolated_test_in_scratch() {
            return;
        }
        let home = crate::test_home::home_dir().unwrap();
        // A stable cwd must be assigned rather than inherited from the parent.
        // trace:BUG-2623 | ai:codex
        assert_eq!(
            std::env::current_dir().unwrap(),
            home.canonicalize().unwrap()
        );
        let config = std::fs::read_to_string(home.join(".gitconfig")).unwrap();
        assert!(config.contains("email = test@example.invalid"), "{config}");
        let fence = std::env::var_os(crate::test_home::REAL_HOMES_ENV).unwrap();
        assert!(
            !std::env::split_paths(&fence).any(|real| real == home),
            "the assigned temporary home must not become a fenced operator home"
        );
    }

    /// BUG-2858: with only the Codex live flag set, the isolated child sees
    /// it, so a keyring skip there fails instead of passing. The guard lives
    /// on a helper thread: this thread must isolate without holding the lock.
    // trace:BUG-2858 | ai:claude
    #[test]
    fn isolated_child_sees_the_codex_live_flag() {
        if is_path_isolated_process() {
            let env = aida_core::exec_context::Environment::capture();
            let flag = env.get(REQUIRE_CODEX_CONTAINMENT_LIVE_ENV);
            assert_eq!(flag, Some(OsStr::new("1")));
            assert_eq!(env.get(REQUIRE_BWRAP_LIVE_ENV), None);
            return;
        }
        let (set, is_set) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _env = EnvVarsGuard::apply(&[
                (REQUIRE_CODEX_CONTAINMENT_LIVE_ENV, Some("1")),
                (REQUIRE_BWRAP_LIVE_ENV, None),
            ]);
            set.send(()).unwrap();
            let _ = released.recv();
        });
        is_set.recv().unwrap();
        let output = run_path_isolated_test_output();
        drop(release);
        holder.join().unwrap();
        assert!(output.is_some());
    }

    /// TASK-1559 AC1: a second `env_lock()` on a thread that already holds it
    /// panics immediately instead of self-deadlocking.
    // trace:TASK-1559 | ai:claude
    #[test]
    #[should_panic(expected = "ENV_LOCK already held by this thread")]
    fn nested_env_lock_panics_instead_of_deadlocking() {
        let _outer = env_lock();
        let _inner = env_lock();
    }

    /// TASK-1559 AC2: constructing an `EnvVarGuard` inside an `env_lock()`
    /// scope panics. This is the exact shape that shipped in TASK-1532 —
    /// `publish_fixture_receipt` held the lock and then set a guard under it —
    /// so it is the case the tripwire exists for.
    // trace:TASK-1559 | ai:claude
    #[test]
    #[should_panic(expected = "ENV_LOCK already held by this thread")]
    fn env_var_guard_inside_env_lock_scope_panics() {
        let _outer = env_lock();
        let _guard = EnvVarGuard::set("AIDA_TEST_GUARD_REENTRANCE", "x");
    }

    /// TASK-1559 AC2: the multi-key guard is covered too — it acquires the
    /// same lock, so nesting it is the same defect.
    // trace:TASK-1559 | ai:claude
    #[test]
    #[should_panic(expected = "ENV_LOCK already held by this thread")]
    fn env_vars_guard_inside_env_lock_scope_panics() {
        let _outer = env_lock();
        let _guard = EnvVarsGuard::set(&[("AIDA_TEST_GUARD_REENTRANCE_MULTI", "x")]);
    }

    /// TASK-1559 AC3 + AC4: the tripwire must not fire on legitimate use.
    /// Sequential same-thread acquisitions, a hand-off to another thread, and
    /// genuine cross-thread contention all still succeed.
    // trace:TASK-1559 | ai:claude
    #[test]
    fn sequential_and_cross_thread_acquisition_still_work() {
        // AC4: acquire/release/acquire on one thread.
        drop(env_lock());
        drop(env_lock());

        // AC4: released here, acquired on a different thread — ownership must
        // not be left behind pointing at this thread.
        std::thread::spawn(|| drop(env_lock())).join().unwrap();
        // ...and back again, so the other thread left nothing behind either.
        drop(env_lock());

        // AC3: cross-thread contention. The waiter signals before it tries to
        // acquire and this thread only releases afterwards. That ordering does
        // not *guarantee* the waiter is parked in the mutex when the release
        // happens, but either interleaving must complete without panicking,
        // which is the property under test — a stale or cross-thread owner
        // would trip the assert instead.
        let held = env_lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            tx.send(()).unwrap();
            let _g = env_lock();
            "acquired"
        });
        rx.recv().unwrap();
        drop(held);
        assert_eq!(waiter.join().unwrap(), "acquired");

        // The lock is free and unowned again.
        drop(env_lock());
    }

    /// TASK-1559 AC5: a holder that panics must clear ownership on unwind.
    /// If it did not, this thread's next acquisition would hit the reentrance
    /// tripwire instead of succeeding — trading the old deadlock for a new
    /// spurious panic.
    // trace:TASK-1559 | ai:claude
    #[test]
    fn env_lock_ownership_is_cleared_when_a_holder_panics() {
        let outcome = std::panic::catch_unwind(|| {
            let _g = env_lock();
            panic!("poisoning the env lock intentionally");
        });
        assert!(outcome.is_err());
        drop(env_lock());
    }

    /// Setting then dropping restores the prior value (when one existed).
    #[test]
    fn set_then_drop_restores_prior_value() {
        const KEY: &str = "AIDA_TEST_GUARD_RESTORE";
        // Establish a prior value via a first guard.
        let outer = EnvVarGuard::set(KEY, "outer");
        assert_eq!(std::env::var(KEY).unwrap(), "outer");
        drop(outer);
        // Outer was the first to touch KEY, so drop should remove it
        // (no prior value existed when the guard was created).
        assert!(std::env::var(KEY).is_err());
    }

    /// Nested guards stack: dropping the inner restores the outer's
    /// value. (Not actually nested at runtime — each `set` takes the
    /// lock — but verifies the prev-capture is correct.)
    #[test]
    fn set_captures_existing_value_for_restore() {
        const KEY: &str = "AIDA_TEST_GUARD_NESTED";
        let outer = EnvVarGuard::set(KEY, "outer");
        drop(outer);
        let _outer = EnvVarGuard::set(KEY, "outer");
        // Drop the outer to release the lock before re-acquiring.
        drop(_outer);
        let inner = EnvVarGuard::set(KEY, "inner");
        assert_eq!(std::env::var(KEY).unwrap(), "inner");
        drop(inner);
        // No prior value at inner's set time → KEY is gone.
        assert!(std::env::var(KEY).is_err());
    }

    /// `unset` removes the var for the guard's lifetime and restores
    /// the prior value on drop.
    #[test]
    fn unset_removes_and_restores() {
        const KEY: &str = "AIDA_TEST_GUARD_UNSET";
        let seeded = EnvVarGuard::set(KEY, "seeded");
        drop(seeded);
        let g = EnvVarGuard::set(KEY, "live");
        assert_eq!(std::env::var(KEY).unwrap(), "live");
        drop(g);
        // KEY had no prior value when the first `set` happened, so it's
        // unset now.
        assert!(std::env::var(KEY).is_err());
    }

    /// `reset` mutates the value without releasing the lock — used by
    /// tests that loop over many spellings for a single key.
    #[test]
    fn reset_swaps_value_under_held_lock() {
        const KEY: &str = "AIDA_TEST_GUARD_RESET";
        let mut g = EnvVarGuard::set(KEY, "first");
        assert_eq!(std::env::var(KEY).unwrap(), "first");
        g.reset("second");
        assert_eq!(std::env::var(KEY).unwrap(), "second");
        g.reset_unset();
        assert!(std::env::var(KEY).is_err());
        drop(g);
        assert!(std::env::var(KEY).is_err());
    }

    // trace:TASK-1970 | ai:antigravity
    #[test]
    fn scan_block_for_unisolated_cwd_flags_seeded_offenders_across_fn_visibilities() {
        let sample = r#"
#[test]
fn isolated_caller() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    std::env::set_current_dir("fixture-isolated").unwrap();
}

pub fn pub_helper_without_guard() {
    std::env::set_current_dir("fixture-pub").unwrap();
}

#[test]
fn guarded_middle() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    std::env::set_current_dir("fixture-mid").unwrap();
}

pub fn pub_crate_helper_without_guard() {
    std::env::set_current_dir("fixture-pub-crate").unwrap();
}

pub(super) async fn async_helper_without_guard() {
    std::env::set_current_dir("fixture-async").unwrap();
}

#[test]
fn guarded_by_output_variant() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        return;
    }
    std::env::set_current_dir("fixture-output").unwrap();
}

#[test]
fn inverted_guard_returns_in_the_child() {
    if !crate::test_env::run_path_isolated_test() {
        return;
    }
    std::env::set_current_dir("fixture-inverted").unwrap();
}

#[test]
fn negated_guard_with_the_body_in_the_block() {
    if !crate::test_env::run_path_isolated_test() {
        std::env::set_current_dir("fixture-negated-body").unwrap();
    }
}

#[test]
fn pid_guarded() {
    if crate::test_env::run_pid_isolated_test() {
        return;
    }
    std::env::set_current_dir("fixture-pid").unwrap();
}

#[test]
fn inverted_pid_guard() {
    if !crate::test_env::run_pid_isolated_test() {
        return;
    }
    std::env::set_current_dir("fixture-pid-inverted").unwrap();
}
"#;
        let mut offenders = Vec::new();
        scan_block_for_unisolated_cwd(Path::new("seeded.rs"), sample, 1, &mut offenders);
        assert_eq!(
            offenders,
            vec![
                "seeded.rs:11: std::env::set_current_dir(\"fixture-pub\").unwrap();",
                "seeded.rs:23: std::env::set_current_dir(\"fixture-pub-crate\").unwrap();",
                "seeded.rs:27: std::env::set_current_dir(\"fixture-async\").unwrap();",
                // trace:BUG-2842 | ai:claude
                "seeded.rs:43: std::env::set_current_dir(\"fixture-inverted\").unwrap();",
                "seeded.rs:66: std::env::set_current_dir(\"fixture-pid-inverted\").unwrap();",
            ]
        );
    }

    // AC1: in its own PID namespace the child's process 1 is the guard's shell.
    // Without one the guard's stderr line says so; the child only runs alone.
    // trace:BUG-2842 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn pid_isolated_child_sees_its_own_shell_as_process_one() {
        let name = std::thread::current().name().unwrap().to_string();
        if let Some((output, namespace)) = pid_isolated_test_output() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            // libtest prints the test's own header before it on the line.
            let own_shell = stdout
                .lines()
                .any(|l| l.contains("pid 1: sh -c ") && l.ends_with(&format!(" {name}")));
            assert!(!namespace || own_shell, "{stdout}");
            return;
        }
        assert!(is_path_isolated_process());
        let cmdline = std::fs::read("/proc/1/cmdline").unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        println!("pid 1: {}", cmdline.trim_end());
    }

    // AC2: the line about a missing namespace is one short line.
    // trace:BUG-2842 | ai:claude
    #[cfg(unix)]
    #[test]
    fn no_pid_namespace_line_names_test_and_cause() {
        let failed = Ok(std::process::Output {
            status: std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: b"unshare: unshare failed: Operation not permitted\nmore\n".to_vec(),
        });
        assert_eq!(
            no_pid_ns_line("t::a", &failed),
            "NO PID NAMESPACE t::a: it scans the host's processes \
             (exit status: 1: unshare: unshare failed: Operation not permitted)"
        );
        let missing = std::process::Command::new("/nonexistent/aida-no-unshare").output();
        assert_eq!(
            no_pid_ns_line("t::b", &missing),
            "NO PID NAMESPACE t::b: it scans the host's processes \
             (unshare: No such file or directory (os error 2))"
        );
    }
}

/// Scan `src_dir` for direct `set_current_dir(` calls in test code whose
/// enclosing function does not call `run_path_isolated_test()`, or calls it
/// inverted (`if !run_path_isolated_test() { return; }`).
///
/// Limitation: only literal `set_current_dir(` calls in test modules/files are
/// inspected; indirect cwd mutation through production code
/// (`queue_cmd/work.rs::handle_queue_work`,
/// `session_start.rs:2516`, ...) is not detected.
// trace:TASK-1970 | ai:antigravity
pub fn scan_unisolated_set_current_dir_in_dir(src_dir: &Path) -> Vec<String> {
    let mut offenders = Vec::new();
    let mut stack = vec![src_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "rs") {
                let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if file_name == "test_env.rs" {
                    continue;
                }
                let is_test_file = p.components().any(|c| c.as_os_str() == "tests");
                let content = match std::fs::read_to_string(&p) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if is_test_file {
                    scan_block_for_unisolated_cwd(&p, &content, 1, &mut offenders);
                } else {
                    let mut idx = 0;
                    while idx < content.len() {
                        let rest = &content[idx..];
                        let pos = match rest.find("#[cfg(") {
                            Some(p) => idx + p,
                            None => break,
                        };
                        let bracket_close = match content[pos..].find(']') {
                            Some(b) => pos + b,
                            None => {
                                idx = pos + "#[cfg(".len();
                                continue;
                            }
                        };
                        let attr = &content[pos..=bracket_close];
                        if !attr.contains("test") {
                            idx = bracket_close + 1;
                            continue;
                        }
                        let after_cfg = bracket_close + 1;
                        if let Some(brace_at) = find_mod_block_brace(&content, after_cfg) {
                            if let Some(end_brace) = find_matching_brace(&content, brace_at) {
                                let block = &content[brace_at..end_brace];
                                let start_line = content[..brace_at].matches('\n').count() + 1;
                                scan_block_for_unisolated_cwd(
                                    &p,
                                    block,
                                    start_line,
                                    &mut offenders,
                                );
                                idx = end_brace;
                                continue;
                            }
                        }
                        idx = after_cfg;
                    }
                }
            }
        }
    }
    offenders
}

// trace:TASK-1970 | ai:antigravity
fn is_fn_item_start(trimmed: &str) -> bool {
    let mut s = trimmed.trim_start();
    if let Some(after_pub) = s.strip_prefix("pub") {
        let trimmed_after = after_pub.trim_start();
        if let Some(in_parens) = trimmed_after.strip_prefix('(') {
            let Some(close_idx) = in_parens.find(')') else {
                return false;
            };
            s = in_parens[close_idx + 1..].trim_start();
        } else if after_pub.starts_with(char::is_whitespace) {
            s = trimmed_after;
        } else {
            return false;
        }
    }
    loop {
        let mut progressed = false;
        for kw in ["const", "async", "unsafe"] {
            if let Some(rest) = s.strip_prefix(kw) {
                if rest.starts_with(char::is_whitespace) {
                    s = rest.trim_start();
                    progressed = true;
                }
            }
        }
        if let Some(rest) = s.strip_prefix("extern") {
            let rest_trimmed = rest.trim_start();
            if let Some(after_quote) = rest_trimmed.strip_prefix('"') {
                if let Some(end_quote) = after_quote.find('"') {
                    s = after_quote[end_quote + 1..].trim_start();
                    progressed = true;
                }
            } else if rest.starts_with(char::is_whitespace) {
                s = rest_trimmed;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    s.starts_with("fn ") || s.starts_with("fn\t") || s.starts_with("fn<")
}

const ISOLATED_GUARD_CALLS: [&str; 5] = [
    "run_path_isolated_test()",
    "run_path_isolated_test_output()",
    "run_path_isolated_test_in_scratch()",
    "run_path_isolated_bwrap_fixture_test()",
    "run_pid_isolated_test()",
];

/// `if !<guard>() { return ...`: the guards are true in the parent, so this
/// leaves the isolated child and runs the body in the shared test process.
/// `lines` starts at the line with `call`.
// trace:BUG-2842 | ai:claude
fn is_inverted_guard(lines: &[&str], call: &str) -> bool {
    let Some((before, after)) = lines[0].split_once(call) else {
        return false;
    };
    let path_start = before.trim_end_matches(|c: char| c.is_alphanumeric() || "_:".contains(c));
    let negated = path_start
        .trim_end()
        .strip_suffix('!')
        .is_some_and(|s| s.split_whitespace().next_back() == Some("if"));
    if !negated {
        return false;
    }
    let code = std::iter::once(after)
        .chain(lines[1..].iter().copied())
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    code.split_once('{')
        .and_then(|(_, body)| body.trim_start().strip_prefix("return"))
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

// trace:TASK-1970 | ai:antigravity
fn scan_block_for_unisolated_cwd(
    path: &Path,
    block: &str,
    start_line: usize,
    offenders: &mut Vec<String>,
) {
    let lines: Vec<&str> = block.lines().collect();
    let mut current_fn_has_isolated_guard = false;
    for (j, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        if trimmed.starts_with("#[test]") || is_fn_item_start(trimmed) {
            current_fn_has_isolated_guard = false;
        }
        // trace:TASK-2270 | ai:claude
        if ISOLATED_GUARD_CALLS
            .iter()
            .any(|call| line.contains(call) && !is_inverted_guard(&lines[j..], call))
        {
            current_fn_has_isolated_guard = true;
        }
        if line.contains("set_current_dir(") && !current_fn_has_isolated_guard {
            offenders.push(format!(
                "{}:{}: {}",
                path.display(),
                start_line + j,
                line.trim()
            ));
        }
    }
}

/// Scan `src_dir` for raw `env::set_var` / `env::remove_var` in test code.
pub fn scan_raw_env_writes_in_dir(src_dir: &Path) -> Vec<String> {
    let mut offenders = Vec::new();
    let mut stack = vec![src_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "rs") {
                let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if file_name == "test_env.rs" || file_name == "test_home.rs" {
                    continue;
                }
                let is_test_file = p.components().any(|c| c.as_os_str() == "tests");
                let content = match std::fs::read_to_string(&p) {
                    Ok(c) => c,
                    Err(_) => continue,
                };

                let lines: Vec<&str> = content.lines().collect();
                if is_test_file {
                    for (i, line) in lines.iter().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//")
                            || trimmed.starts_with("*")
                            || trimmed.starts_with("/*")
                        {
                            continue;
                        }
                        if line.contains("allow-raw-env-write:") {
                            continue;
                        }
                        if line.contains("env::set_var(") || line.contains("env::remove_var(") {
                            offenders.push(format!("{}:{}: {}", p.display(), i + 1, line.trim()));
                        }
                    }
                } else {
                    // Scan #[cfg(...test...)] mod blocks
                    let mut idx = 0;
                    while idx < content.len() {
                        let rest = &content[idx..];
                        let pos = match rest.find("#[cfg(") {
                            Some(p) => idx + p,
                            None => break,
                        };
                        let bracket_close = match content[pos..].find(']') {
                            Some(b) => pos + b,
                            None => {
                                idx = pos + "#[cfg(".len();
                                continue;
                            }
                        };
                        let attr = &content[pos..=bracket_close];
                        if !attr.contains("test") {
                            idx = bracket_close + 1;
                            continue;
                        }
                        let after_cfg = bracket_close + 1;
                        if let Some(brace_at) = find_mod_block_brace(&content, after_cfg) {
                            if let Some(end_brace) = find_matching_brace(&content, brace_at) {
                                let block = &content[brace_at..end_brace];
                                let start_line = content[..brace_at].matches('\n').count() + 1;
                                for (j, line) in block.lines().enumerate() {
                                    let trimmed = line.trim_start();
                                    if trimmed.starts_with("//")
                                        || trimmed.starts_with("*")
                                        || trimmed.starts_with("/*")
                                    {
                                        continue;
                                    }
                                    if line.contains("allow-raw-env-write:") {
                                        continue;
                                    }
                                    if line.contains("env::set_var(")
                                        || line.contains("env::remove_var(")
                                    {
                                        offenders.push(format!(
                                            "{}:{}: {}",
                                            p.display(),
                                            start_line + j,
                                            line.trim()
                                        ));
                                    }
                                }
                                idx = end_brace;
                                continue;
                            }
                        }
                        idx = after_cfg;
                    }
                }
            }
        }
    }

    offenders
}

fn find_mod_block_brace(source: &str, start: usize) -> Option<usize> {
    let mut i = start;
    let len = source.len();
    while i < len {
        let rest = &source[i..];
        if let Some(c) = rest.chars().next() {
            if c.is_whitespace() {
                i += c.len_utf8();
                continue;
            }
        }
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(len, |p| i + p);
            continue;
        }
        if rest.starts_with("/*") {
            if let Some(p) = rest.find("*/") {
                i += p + 2;
                continue;
            } else {
                return None;
            }
        }
        if rest.starts_with('#') {
            if let Some(bracket_open) = rest.find('[') {
                if let Some(bracket_close) = rest[bracket_open..].find(']') {
                    i += bracket_open + bracket_close + 1;
                    continue;
                }
            }
            return None;
        }
        if rest.starts_with("mod ") || rest.starts_with("mod\t") || rest.starts_with("mod\n") {
            let semi = rest.find(';');
            let brace = rest.find('{');
            match (semi, brace) {
                (Some(s), Some(b)) if b < s => return Some(i + b),
                (None, Some(b)) => return Some(i + b),
                _ => return None,
            }
        }
        break;
    }
    None
}

fn find_matching_brace(source: &str, open_brace: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open_brace;
    let len = source.len();

    while i < len {
        let rest = &source[i..];
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(len, |p| i + p);
            continue;
        }
        if rest.starts_with("/*") {
            if let Some(p) = rest.find("*/") {
                i += p + 2;
                continue;
            } else {
                return None;
            }
        }
        if rest.starts_with('"') {
            i += 1;
            while i < len {
                if source.as_bytes()[i] == b'\\' {
                    i += 2;
                } else if source.as_bytes()[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if rest.starts_with('\'') {
            i += 1;
            while i < len {
                if source.as_bytes()[i] == b'\\' {
                    i += 2;
                } else if source.as_bytes()[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let c = rest.chars().next().unwrap();
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += c.len_utf8();
    }
    None
}

/// Explicit HOME mode for legacy global-ID fixtures, never a production clone.
// trace:BUG-2017 | ai:codex
pub fn enroll_synthetic_home(root: &Path) -> anyhow::Result<()> {
    let resolved = root.canonicalize()?;
    // A nested store may already belong to its fixture project's repository.
    // Preserve that identity so pre-existing review evidence stays visible.
    // Never adopt the shared temp directory itself or a bare stray `.git`.
    // trace:BUG-2560 | ai:codex
    let temporary = std::env::temp_dir().canonicalize()?;
    let enclosing = resolved
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(&temporary) && **p != temporary)
        .find(|p| p.join(".git/HEAD").is_file() && p.join(".git/objects").is_dir());
    let resolved = if !resolved.join(".git").try_exists()? {
        enclosing.unwrap_or(&resolved).to_path_buf()
    } else {
        resolved
    };
    anyhow::ensure!(
        resolved.starts_with(std::env::temp_dir().canonicalize()?),
        "fixture authority requires a temporary repository"
    );
    // Require an explicit root-local identity before discovering shared authority.
    // Linked worktrees deliberately name a temporary common directory.
    // trace:BUG-2560 | ai:codex
    if !resolved.join(".git").try_exists()? {
        aida_core::git_ops::init(&resolved)?;
    }
    let common = aida_core::allocation_authority::common_dir(&resolved)?;
    anyhow::ensure!(
        common.starts_with(&resolved)
            || (resolved.join(".git").is_file()
                && common.starts_with(std::env::temp_dir().canonicalize()?)),
        "fixture authority requires a local or explicitly linked temporary Git directory"
    );
    let setting = common.join(aida_core::allocation_authority::CONFIG_FILE);
    if setting.exists() {
        aida_core::allocation_authority::require_global(&resolved)?;
    } else {
        // BUG-2555 (#4056): the authority setting is written with an explicit
        // mode; ported here when the fixture moved into aida-testkit.
        // trace:BUG-2555 | ai:claude
        aida_core::write_atomic_mode(
            &setting,
            "version=1\nauthoritative=true\n",
            aida_core::OWNER_WRITABLE_MODE,
        )?;
        // The allocation reader refuses shared writes. Synthetic authority must
        // satisfy that contract even under a collaborative host's umask 0002.
        // Match the core fixture: shared-write umasks must not invalidate authority.
        // trace:STORY-2640 | ai:codex
        // trace:TASK-3420 trace:TASK-3749 trace:BUG-2502 | ai:codex
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&setting, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

/// Positive global-ID fixture opt-in; unlike production constructors this
/// explicitly initializes and enrolls only a temporary synthetic HOME clone.
// trace:BUG-2017 | ai:codex
pub fn home_fixture_backend(root: &Path) -> anyhow::Result<aida_core::GitBackend> {
    let backend = aida_core::GitBackend::new(root)?;
    enroll_synthetic_home(root)?;
    Ok(backend)
}

// trace:BUG-2017 | ai:codex
pub fn home_fixture_cached_backend(
    root: &Path,
    cache: &Path,
) -> anyhow::Result<aida_core::CachedGitBackend> {
    let backend = home_fixture_backend(root)?;
    aida_core::CachedGitBackend::with_inner(backend, cache)
}

/// Positive Storage adapter fixture with directory-backed global IDs.
// trace:BUG-2017 | ai:codex
pub fn home_fixture_storage(root: impl AsRef<Path>) -> aida_core::Storage {
    let root = root.as_ref();
    home_fixture_backend(root).expect("temporary synthetic HOME store");
    aida_core::Storage::new(root)
}

/// Write a fixture project's `.aida` config under `project` (a temp dir)
/// through the adoption write guard, so a fixture names no config path
/// literal of its own (BUG-1723's site inventory stays production-only).
// trace:STORY-2324 | ai:claude
#[cfg(unix)]
pub fn write_project_config_fixture(project: &Path, content: &str) {
    let path = project.join(aida_core::adoption_projection::CONFIG);
    std::fs::create_dir_all(path.parent().expect("config has a parent dir")).unwrap();
    aida_core::write_config_atomic(&path, content).unwrap();
}

// trace:BUG-2560 | ai:codex
#[test]
fn bug_2560_testkit_fixture_ignores_ancestor_git_identity() {
    let parent = tempfile::tempdir().unwrap();
    std::fs::create_dir(parent.path().join(".git")).unwrap();
    let root = parent.path().join("fixture");
    std::fs::create_dir(&root).unwrap();
    enroll_synthetic_home(&root).unwrap();
    let config = aida_core::allocation_authority::CONFIG_FILE;
    assert!(root.join(".git").join(config).is_file());
    assert!(!parent.path().join(".git").join(config).exists());
}

// trace:BUG-2560 | ai:codex
#[test]
fn bug_2560_testkit_nested_store_preserves_project_identity() {
    let project = tempfile::tempdir().unwrap();
    aida_core::git_ops::init(project.path()).unwrap();
    let root = project.path().join(".aida-store");
    home_fixture_backend(&root).unwrap();
    assert!(!root.join(".git").exists());
    assert_eq!(
        aida_core::allocation_authority::common_dir(&root).unwrap(),
        project.path().join(".git").canonicalize().unwrap()
    );
    aida_core::allocation_authority::require_global(&root).unwrap();
}
