//! BUG-2383: the lane job runner. A headless implementer seat cannot run a
//! cargo test to completion itself: each tool call is capped at 60 seconds,
//! and anything it detaches dies with the call's sandbox. So the seat hands
//! the run to its launcher.
//!
//! The protocol has two directories:
//!
//! - the **inbox**, `<seat>/.aida/lane-jobs/`, which the seat writes. A job
//!   is `<id>.job`, a JSON [`JobRequest`], written to a temporary name and
//!   renamed into place.
//! - the **results** directory, `<main>/.aida/lane-jobs/<lease id>/`, which
//!   only the host writes. The runner puts the run's output in `<id>.out`
//!   and, when it ends, its exit code in `<id>.rc`. It also appends one line
//!   per job to `jobs.log` there.
//!
//! The launcher of a headless implementer (a standalone `aida queue work
//! <SPEC> --no-human`, or the `--auto-complete --no-human` drain's phase-1
//! implementer, see [`offer`]) runs [`Runner`] on a thread for as long as it
//! waits for the lane. The runner takes one job at a time and runs it in the seat's
//! directory, with the seat's build environment (its own cargo target, no
//! compiler wrapper), and through the host `cargo` on `PATH`, which is the
//! cargo slot-limiting wrapper on a configured host. Each job's output names
//! the `cargo` it resolved to. The run carries the lane marker, so a seat that
//! ends its turn while a job runs is waited for and resumed by the existing
//! background-work loop.
//!
//! Containment (advisor rulings on BUG-2383, rounds 1 and 2):
//!
//! - Only an allow-listed argv runs: `cargo test|check|build --profile
//!   agent ...`, with no option that points cargo at other code, config or
//!   output, or the exact `make check-ci-fast` job used by the host gate.
//! - A job still runs code the seat wrote (build scripts, tests, a
//!   seat-written `.cargo/config.toml` runner), so it always runs inside its
//!   own minimal bubblewrap profile
//!   ([`crate::session::lane_job_wrapped_program_and_args`]): the filesystem
//!   is read-only except the seat, its cargo target and the slot limiter's
//!   state. All of cargo home is read-only, including `registry/src/` and
//!   `git/checkouts/` (the extracted dependency sources whose `build.rs` the
//!   host's next cargo runs unsandboxed), and the job runs offline
//!   (`CARGO_NET_OFFLINE=true`) against the dependencies the host already
//!   fetched (advisor ruling, round 3). When `[contained] os_wrap` is off or bubblewrap cannot
//!   run, the job is refused and nothing runs; the lane reports
//!   `untested=true`.
//! - A job starts from a cleared environment plus [`HOST_ENV_ALLOWED`], the
//!   seat's build environment and the job's own [`ALLOWED_ENV`]. No grant,
//!   session variable, credential or launcher-only signal file reaches it.
//! - The inbox is opened without following symlinks, component by component,
//!   and each job file is opened and removed through that directory handle,
//!   so a seat that turns its inbox or a job file into a symlink cannot make
//!   the host read or remove anything outside the inbox. Results are written
//!   only into the host's directory.
//!
//! The seat side is `aida lane job run -- cargo test ...` and `aida lane job
//! wait <id>`, both of which return within one tool call.
//!
//! Discovery (advisor signoff 2026-11-02, transport sketch part 1): no
//! lane-job variable reaches the seat. A Codex tool shell under
//! `shell_environment_policy.inherit = "core"` keeps only the public seat
//! context of [`crate::codex_tool_env`] (BUG-2398), so every vendor finds
//! its runner the same way, through one selector that whitelist already
//! carries: the lease id in `AIDA_SESSION_ID`, scoped by
//! `AIDA_PROJECT_ROOT`. While a [`Runner`] serves the lane, the host stamps a
//! typed [`RunnerRecord`] on that lease ([`LEASE_FIELD`]); the seat side
//! ([`resolve_seat_dirs`]) reads the lease without following a symlink,
//! requires its cwd to be inside the lease's own worktree and a fresh
//! [`Heartbeat`] from the recorded runner in the host-only results directory,
//! and derives both directories from the lease. A seat tool shell (Claude's
//! and Codex's alike) runs in a private PID namespace and cannot see the
//! runner's pid, so the pid check stays host-side only. The lease id is a name, not a capability: no
//! token, path or grant travels in env or argv, and any failure means
//! `untested=true`, never a direct cargo run.
// trace:BUG-2383 | ai:claude

use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The lease field the host stamps while a runner serves the lane.
// trace:BUG-2383 | ai:claude
pub(crate) const LEASE_FIELD: &str = "lane_jobs";
/// The lane-job protocol version a [`RunnerRecord`] names.
pub(crate) const PROTOCOL: u32 = 1;

/// The typed record on a lease saying a lane job runner serves it. It names
/// the host process the runner thread lives in and that process's kernel
/// start identity (so a recycled pid is not a live runner); it carries no
/// path, token or grant.
// trace:BUG-2383 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RunnerRecord {
    pub(crate) protocol: u32,
    pub(crate) runner_pid: u32,
    pub(crate) runner_started_at: String,
}

/// The heartbeat file in a lane's results directory.
pub(crate) const HEARTBEAT_FILE: &str = "heartbeat.json";
/// How often a published runner rewrites its heartbeat.
pub(crate) const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// How old a heartbeat may be for the seat to treat the runner as live.
pub(crate) const HEARTBEAT_FRESH: Duration = Duration::from_secs(30);

/// The runner's liveness proof, rewritten every [`HEARTBEAT_EVERY`] by the
/// host in the lane's results directory, which no seat can write (advisor
/// ruling on fork 1, 2026-11-02 06:36). It names the record it belongs to by
/// protocol and runner start identity, so a heartbeat left by an earlier
/// runner never vouches for a later record.
// trace:BUG-2383 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Heartbeat {
    pub(crate) protocol: u32,
    pub(crate) runner_started_at: String,
    /// Increases by one with every rewrite.
    pub(crate) counter: u64,
    /// Wall time of the rewrite, milliseconds since the Unix epoch.
    pub(crate) written_at_ms: u64,
}

/// `<results>/heartbeat.json`.
pub(crate) fn heartbeat_path(results: &Path) -> PathBuf {
    results.join(HEARTBEAT_FILE)
}

fn unix_ms(at: std::time::SystemTime) -> u64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Write `beat` atomically (a temporary file renamed into place).
// trace:BUG-2383 | ai:claude
pub(crate) fn write_heartbeat(results: &Path, beat: &Heartbeat) -> Result<()> {
    let tmp = results.join(format!(".{HEARTBEAT_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(beat)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, heartbeat_path(results))
        .with_context(|| format!("publish {}", heartbeat_path(results).display()))
}

/// Whether `results` holds a heartbeat from `record`'s runner younger than
/// [`HEARTBEAT_FRESH`] at `now`. Missing, unreadable, symlinked, foreign or
/// stale means not live, so the seat reports `untested=true` rather than
/// waiting on a runner that is gone. A heartbeat stamped in the future (more
/// than [`HEARTBEAT_EVERY`] ahead) is not trusted either.
// trace:BUG-2383 | ai:claude
pub(crate) fn heartbeat_fresh(
    results: &Path,
    record: &RunnerRecord,
    now: std::time::SystemTime,
) -> bool {
    let path = heartbeat_path(results);
    if std::fs::symlink_metadata(&path).map_or(true, |m| !m.file_type().is_file()) {
        return false;
    }
    let Ok(body) = std::fs::read(&path) else {
        return false;
    };
    let Ok(beat) = serde_json::from_slice::<Heartbeat>(&body) else {
        return false;
    };
    let now = unix_ms(now);
    beat.protocol == record.protocol
        && beat.runner_started_at == record.runner_started_at
        && beat.written_at_ms <= now + HEARTBEAT_EVERY.as_millis() as u64
        && now.saturating_sub(beat.written_at_ms) < HEARTBEAT_FRESH.as_millis() as u64
}

/// The seat side's liveness check: a fresh heartbeat in `results`.
pub(crate) fn seat_runner_alive(record: &RunnerRecord, results: &Path) -> bool {
    heartbeat_fresh(results, record, std::time::SystemTime::now())
}

/// The inbox, relative to the seat root.
pub(crate) const INBOX_RELATIVE: &str = ".aida/lane-jobs";

/// The exit code a job reports when the runner refused it.
pub(crate) const REFUSED_RC: i32 = 126;
/// The exit code a job reports when it ran past its timeout.
pub(crate) const TIMEOUT_RC: i32 = 124;
/// The exit code a job reports when the lane ended while it ran.
pub(crate) const STOPPED_RC: i32 = 137;
/// The exit code `aida lane job run|wait` returns while the job still runs.
pub(crate) const STILL_RUNNING_EXIT: i32 = 75;

/// The default and largest job timeout, in seconds. A job's
/// `AIDA_CARGO_TIMEOUT` sets it within these bounds.
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 900;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 3600;

/// The largest job file the runner reads.
const MAX_JOB_BYTES: u64 = 64 * 1024;

/// The environment variables a job may set.
pub(crate) const ALLOWED_ENV: &[&str] = &[
    "AIDA_CARGO_TIMEOUT",
    "RUST_BACKTRACE",
    "RUST_TEST_THREADS",
    "AIDA_UPDATE_SNAPSHOTS",
];

/// The launcher's environment variables a job inherits; `LC_*` is also kept.
/// Everything else (grants, `AIDA_SESSION_*`, `AIDA_HANDLE`, `SSH_AUTH_SOCK`,
/// `GH_TOKEN`, the launcher-only signal files, `AIDA_CARGO_NO_SLOT`,
/// `AIDA_CARGO_SLOT_HELD`) is dropped. `XDG_RUNTIME_DIR` and
/// `AIDA_CARGO_SLOTS` carry no authority: the host cargo wrapper keeps its
/// slot locks under `XDG_RUNTIME_DIR`, so without it a job would queue on a
/// sandbox-private `/tmp` and skip the host's slot limit.
pub(crate) const HOST_ENV_ALLOWED: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TERM_COLOR",
    "XDG_RUNTIME_DIR",
    "AIDA_CARGO_SLOTS",
];

/// The seat build-environment variables a job gets (from
/// [`crate::seat_clone::seat_build_env`]).
pub(crate) const BUILD_ENV_ALLOWED: &[&str] = &[
    "CARGO_TARGET_DIR",
    "RUSTC_WRAPPER",
    "SCCACHE_DIR",
    "SCCACHE_CONF",
    "SCCACHE_SERVER_UDS",
    "SCCACHE_SERVER_PORT",
    "SCCACHE_IDLE_TIMEOUT",
];

/// Host cargo config opts jobs into a lane-only cache. Never inherit the
/// operator's wrapper/cache/server environment or consult seat cargo config.
// trace:STORY-2641 | ai:codex
fn lane_sccache_env(parent: &aida_core::exec_context::Environment) -> Vec<(String, String)> {
    let Some(home) = parent.get("HOME").map(PathBuf::from) else {
        return vec![];
    };
    let cargo = parent
        .get("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cargo"));
    let config = std::fs::read_to_string(cargo.join("config"))
        .or_else(|_| std::fs::read_to_string(cargo.join("config.toml")));
    let Some(wrapper) = config
        .ok()
        .and_then(|text| text.parse::<toml::Value>().ok())
        .and_then(|config| {
            config
                .get("build")?
                .get("rustc-wrapper")?
                .as_str()
                .map(str::to_owned)
        })
    else {
        return vec![];
    };
    let wrapper_path = Path::new(&wrapper);
    if (wrapper != "sccache" && !wrapper_path.is_absolute())
        || wrapper_path.file_name().and_then(|s| s.to_str()) != Some("sccache")
    {
        return vec![];
    }
    let cache = home.join(".cache/aida/lane-sccache");
    // Each job's bubblewrap mounts a fresh private /tmp. Keep the socket
    // outside the shared writable cache, avoiding stale or lane-planted endpoints.
    let socket = PathBuf::from("/tmp/aida-lane-sccache.sock");
    crate::launch::resources::Sccache::Lane {
        wrapper,
        cache,
        socket,
    }
    .env()
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_string_lossy().into_owned()))
    .collect()
}

/// Keep the foreground cache server inside the sandbox until its pending
/// disk writes finish. Cargo's exit code survives statistics/cleanup failures.
/// All paths/argv are positional arguments, never interpolated shell source.
// trace:STORY-2641 | ai:codex
// trace:BUG-3071 | ai:codex
const SCCACHE_JOB_SCRIPT: &str = r#"
# Bound orphan lifetime if the launcher dies, while allowing a full cold job.
idle_timeout=$1
shift
# Split only the fixed guard words. Keep the wrapper path a single argument.
guard=; setpriv --pdeathsig KILL true 2>/dev/null && guard='setpriv --pdeathsig KILL'
TMPDIR=/tmp SCCACHE_NO_DAEMON=1 SCCACHE_START_SERVER=1 SCCACHE_IDLE_TIMEOUT="$idle_timeout" $guard "$RUSTC_WRAPPER" &
server=$!
ready=0
while [ ! -S "$SCCACHE_SERVER_UDS" ]; do
    if ! kill -0 "$server" 2>/dev/null || [ "$ready" -ge 10 ]; then
        echo 'lane sccache: server startup failed; running without cache' >&2
        kill "$server" 2>/dev/null
        wait "$server"
        RUSTC_WRAPPER= AIDA_SCCACHE_PIDS= "$@"
        exit $?
    fi
    ready=$((ready + 1))
    sleep 1
done
# Restrict host-wrapper health checks to this job-owned server.
AIDA_SCCACHE_PIDS="$server" "$@"
rc=$?
echo 'lane sccache: final job statistics'
"$RUSTC_WRAPPER" --show-stats || { [ "$rc" -ne 0 ] || rc=1; }
if ! "$RUSTC_WRAPPER" --stop-server; then
    [ "$rc" -ne 0 ] || rc=1
    kill "$server" 2>/dev/null
fi
wait "$server" || { [ "$rc" -ne 0 ] || rc=1; }
echo 'lane sccache: server exited before sandbox teardown'
exit "$rc"
"#;

fn cargo_with_cache_lifecycle(
    cargo: &Path,
    args: Vec<String>,
    env: &BTreeMap<String, String>,
) -> (String, Vec<String>) {
    if env.contains_key("SCCACHE_DIR") && env.contains_key("SCCACHE_SERVER_UDS") {
        let mut shell_args = vec![
            "-c".into(),
            SCCACHE_JOB_SCRIPT.into(),
            "lane-sccache".into(),
            MAX_TIMEOUT_SECS.to_string(),
            cargo.to_string_lossy().into_owned(),
        ];
        shell_args.extend(args);
        ("/bin/sh".into(), shell_args)
    } else {
        (cargo.to_string_lossy().into_owned(), args)
    }
}

// Exercise the production lane environment, mount policy and server lifecycle.
// No Cargo build or seat-job submission is needed for this bounded diagnostic.
// trace:STORY-2642 | ai:codex
pub(crate) fn probe_cache(root: &Path) -> Result<()> {
    probe_cache_script(root, CACHE_PROBE_SCRIPT)
}

// Connectivity alone cannot establish reuse between independent lane targets.
// trace:BUG-2519 | ai:codex
pub(crate) fn probe_cache_reuse(root: &Path) -> Result<()> {
    probe_cache_script(root, CACHE_REUSE_PROBE_SCRIPT)
}

fn probe_cache_script(root: &Path, script: &str) -> Result<()> {
    anyhow::ensure!(
        crate::session::os_wrap_explicit(root) != Some(false),
        "OS wrapping is disabled; enable the lane sandbox before probing cache reachability"
    );
    let parent = aida_core::exec_context::Environment::capture();
    let lane = LaneJobs {
        seat: root.into(),
        inbox: PathBuf::new(),
        results: PathBuf::new(),
        lease_id: "doctor-cache".into(),
        build_env: lane_sccache_env(&parent),
        host_env: HOST_ENV_ALLOWED
            .iter()
            .filter_map(|key| Some(((*key).to_owned(), parent.get(*key)?.to_str()?.to_owned())))
            .collect(),
        program: "cargo".into(),
        sandbox: Sandbox::Bwrap,
    };
    let env = lane.job_env(&JobRequest {
        argv: vec!["cargo".into()],
        env: BTreeMap::new(),
    });
    anyhow::ensure!(
        env.contains_key("SCCACHE_DIR"),
        "host Cargo has no supported sccache configuration"
    );
    lane.prepare_cache()?;
    let (program, args) =
        cargo_with_cache_lifecycle(Path::new("/bin/sh"), vec!["-c".into(), script.into()], &env);
    let (program, args) = crate::session::lane_job_wrapped_program_and_args(
        root,
        true,
        &lane.sandbox_rw_paths(&env),
        &program,
        args,
    )?;
    let mut cmd = lane_command(&program);
    cmd.args(args).current_dir(root).envs(env);
    let (status, _, stderr) = aida_core::transport_policy::bounded_with_stderr(
        cmd,
        &[],
        65536,
        Instant::now() + Duration::from_secs(25),
    )?;
    anyhow::ensure!(
        status.success(),
        "sandbox cache transport/write probe exited {status}: {}",
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(())
}

// Refuse the lifecycle's uncached fallback and test disk access from the sandbox.
const CACHE_PROBE_SCRIPT: &str = r#"
[ -n "$AIDA_SCCACHE_PIDS" ] || exit 1
"$RUSTC_WRAPPER" --show-stats >/dev/null || exit 1
probe=$(mktemp "$SCCACHE_DIR/doctor-XXXXXXXX") || exit 1
trap 'rm -f -- "$probe"' EXIT
printf lane-cache-probe >"$probe" && [ "$(cat "$probe")" = lane-cache-probe ]
"#;

// Hold source, output, compiler and flags constant: only the working directory
// changes. The final same-directory control distinguishes path-key misses from
// an unavailable or non-caching compiler. A fresh crate name and source path
// prevent older doctor probes from supplying a false hit. Each sandbox has its own server statistics.
// trace:BUG-2519 | ai:codex
const CACHE_REUSE_PROBE_SCRIPT: &str = r#"
set -eu
[ -n "$AIDA_SCCACHE_PIDS" ] || exit 1
probe=$(mktemp -d /tmp/aida-cache-reuse-XXXXXXXX)
trap 'rm -rf -- "$probe"' EXIT
mkdir "$probe/a" "$probe/b" "$probe/out"
printf 'pub fn answer() -> u32 { 42 }\n' >"$probe/lib.rs"
# The server already owns its cache configuration, so isolate the key with a
# fresh crate name rather than attempting to change SCCACHE_DIR on the client.
crate_name=$(basename "$probe" | tr 'A-Z-' 'a-z_')
compile() {
    (cd "$probe/$1" && "$RUSTC_WRAPPER" rustc --crate-name "$crate_name" \
        --crate-type rlib --emit=dep-info,link "$probe/lib.rs" --out-dir "$probe/out")
}
hits() {
    "$RUSTC_WRAPPER" --show-stats | awk '/^Cache hits / { valid=1 } /^Cache hits \(Rust\)/ { hits=$NF } END { if (!valid) exit 1; print hits+0 }'
}
before=$(hits)
compile a
compile b
after=$(hits)
if [ "$after" -gt "$before" ]; then
    exit 0
fi
compile a
control=$(hits)
if [ "$control" -gt "$after" ]; then
    echo 'Rust cache reuses the same working directory but misses across lane directories' >&2
else
    echo 'Rust cache did not reuse even the same-directory positive control' >&2
fi
exit 1
"#;

// Both the diagnostic and job runner start with an empty environment: no grant,
// session, launcher-only variable or credential may leak into a build tool.
// trace:STORY-2642 | ai:codex
fn lane_command(program: &str) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.env_clear();
    command
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn doctor_cache_probe_refuses_uncached_fallback_and_checks_writes() {
    let dir = tempfile::tempdir().unwrap();
    let run = |pid: &str, wrapper: &str| {
        std::process::Command::new("/bin/sh")
            .args(["-c", CACHE_PROBE_SCRIPT])
            .env("AIDA_SCCACHE_PIDS", pid)
            .env("RUSTC_WRAPPER", wrapper)
            .env("SCCACHE_DIR", dir.path())
            .status()
            .unwrap()
            .success()
    };
    assert!(!run("", "/bin/true"));
    assert!(!run("123", "/bin/false"));
    assert!(run("123", "/bin/true"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
// trace:STORY-2642 | ai:codex
fn doctor_cache_probe_refuses_disabled_sandbox_before_cache_setup() {
    let root = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_OS_WRAP", "0")]);
    let error = probe_cache(root.path()).unwrap_err();
    assert!(error.to_string().contains("OS wrapping is disabled"));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
// trace:BUG-2519 | ai:codex
fn doctor_cache_reuse_probe_distinguishes_path_misses_and_uncached_compiles() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, expected, diagnostic) in [
        ("cross", true, ""),
        ("same", false, "misses across lane directories"),
        ("none", false, "same-directory positive control"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wrapper = dir.path().join("sccache");
        std::fs::write(dir.path().join("mode"), mode).unwrap();
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
set -eu
state=$(dirname "$0")
hits=0
[ ! -f "$state/hits" ] || hits=$(cat "$state/hits")
if [ "$1" = --show-stats ]; then
    if [ ! -f "$state/hits" ]; then
        printf 'Cache hits  0\n'
        exit 0
    fi
    printf 'Cache hits (Rust)  %s\n' "$hits"
    exit 0
fi
mode=$(cat "$state/mode")
key=$PWD
[ "$mode" != cross ] || key=shared
if [ "$mode" != none ] && [ -f "$state/keys" ] && grep -Fxq "$key" "$state/keys"; then
    hits=$((hits + 1))
fi
printf '%s\n' "$key" >>"$state/keys"
printf '%s\n' "$hits" >"$state/hits"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", CACHE_REUSE_PROBE_SCRIPT])
            .env("AIDA_SCCACHE_PIDS", "123")
            .env("RUSTC_WRAPPER", &wrapper)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), expected, "{mode}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
    }
}

/// Whether the launcher's `key` reaches a job.
pub(crate) fn host_key_allowed(key: &str) -> bool {
    HOST_ENV_ALLOWED.contains(&key) || key.starts_with("LC_")
}

/// The launcher environment `vars`, cut down to [`host_key_allowed`] keys.
pub(crate) fn scrub_host_env(
    vars: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    vars.into_iter()
        .filter(|(k, _)| host_key_allowed(k))
        .collect()
}

/// Set on every job: cargo must not download. Cargo home is read-only in
/// the sandbox, so a job builds only against dependencies the host already
/// fetched and extracted, and a missing one fails with cargo's own offline
/// error instead of a write into the host's cache.
pub(crate) const OFFLINE_ENV: (&str, &str) = ("CARGO_NET_OFFLINE", "true");

/// The cargo subcommands a job may run.
pub(crate) const ALLOWED_SUBCOMMANDS: &[&str] = &["test", "check", "build"];

/// The only profile a job may build.
pub(crate) const REQUIRED_PROFILE: &str = "agent";

/// One job, as the seat writes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct JobRequest {
    /// The full argv, starting with `cargo` or exact `make check-ci-fast`.
    pub(crate) argv: Vec<String>,
    /// Extra environment, only [`ALLOWED_ENV`] names.
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
}

/// Whether `id` is a job id: 1-64 of `[A-Za-z0-9_-]`.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Options before `--` that would point cargo at other code, config, a
/// toolchain or an output location.
const REFUSED_OPTIONS: &[&str] = &[
    "--config",
    "--manifest-path",
    "--target-dir",
    "--artifact-dir",
    "--out-dir",
    "-Z",
    "-C",
];

/// Check a job against the allow-list. `Err` names the reason.
pub(crate) fn validate(job: &JobRequest) -> std::result::Result<(), String> {
    let argv = &job.argv;
    // trace:STORY-2640 | ai:codex — one exact additional job kind.
    if job.argv == ["make", "check-ci-fast"] {
        return if job.env.is_empty() {
            Ok(())
        } else {
            Err("the fast gate accepts no environment overrides".into())
        };
    }
    if argv.first().map(String::as_str) != Some("cargo") {
        return Err("a lane job must start with `cargo`".into());
    }
    let sub = argv.get(1).map(String::as_str).unwrap_or("");
    if !ALLOWED_SUBCOMMANDS.contains(&sub) {
        return Err(format!(
            "a lane job runs only `cargo {}`, not `cargo {sub}`",
            ALLOWED_SUBCOMMANDS.join("|")
        ));
    }
    let mut profile = None;
    let mut prev: Option<&str> = None;
    for arg in &argv[2..] {
        if arg == "--" {
            break;
        }
        if arg.starts_with('+') {
            return Err(format!("`{arg}` (a toolchain override) is not allowed"));
        }
        for refused in REFUSED_OPTIONS {
            let attached = refused.len() == 2 && arg.len() > 2 && arg.starts_with(refused);
            if arg == refused || arg.starts_with(&format!("{refused}=")) || attached {
                return Err(format!("`{refused}` is not allowed in a lane job"));
            }
        }
        if let Some(p) = arg.strip_prefix("--profile=") {
            profile = Some(p.to_string());
        } else if prev == Some("--profile") {
            profile = Some(arg.clone());
        }
        prev = Some(arg.as_str());
    }
    if profile.as_deref() != Some(REQUIRED_PROFILE) {
        return Err(format!(
            "a lane job must build `--profile {REQUIRED_PROFILE}`"
        ));
    }
    for key in job.env.keys() {
        if !ALLOWED_ENV.contains(&key.as_str()) {
            return Err(format!("the environment variable `{key}` is not allowed"));
        }
    }
    Ok(())
}

/// The job's timeout: its `AIDA_CARGO_TIMEOUT` (seconds) bounded by
/// [`MAX_TIMEOUT_SECS`], else [`DEFAULT_TIMEOUT_SECS`] on a seeded target
/// and [`MAX_TIMEOUT_SECS`] on a `cold` (unseeded) one.
/// Fast gates use the same maximum bound, independently of Cargo overrides.
/// A cold build of aida-cli-lib alone takes about 27 minutes, so without reflinks
/// (ext4) the default would time every first job out (round-3 finding 7).
// trace:BUG-2383 | ai:claude
pub(crate) fn timeout_for(job: &JobRequest, cold: bool) -> Duration {
    if fast_gate_job(job) {
        // Full LIGHT validation can exceed ten minutes on the shared host.
        // Keep a bounded host policy independent of seat Cargo overrides.
        // trace:TASK-3100 | ai:codex
        return Duration::from_secs(MAX_TIMEOUT_SECS);
    }
    let default = if cold {
        MAX_TIMEOUT_SECS
    } else {
        DEFAULT_TIMEOUT_SECS
    };
    let secs = job
        .env
        .get("AIDA_CARGO_TIMEOUT")
        .and_then(|v| v.trim().trim_end_matches('s').parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(default)
        .min(MAX_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// The results directory for lease `lease_id`.
pub(crate) fn results_dir(main_root: &Path, lease_id: &str) -> PathBuf {
    main_root.join(".aida").join("lane-jobs").join(lease_id)
}

/// The marker a lane's launcher leaves in its results directory when the
/// lane ran no local test to completion, for a launcher above it (the
/// `--auto-complete` drain) to report.
pub(crate) const UNTESTED_MARKER: &str = "untested";

/// The lane job runner for `lease_id`'s seat at `seat`, when it can be
/// offered: its directories are ready and `[contained] os_wrap` is on (a job
/// runs only inside bubblewrap, so with it off the runner would refuse every
/// job). An unset os_wrap defaults on for this lane's runner when bubblewrap
/// works here (BUG-2434). Otherwise warns why and returns `None`; the lane
/// then reports `untested=true` and records [`OS_WRAP_OFF_MARKER`]. Shared by
/// the standalone implementer and the drain's phase-1 implementer.
// trace:BUG-2383 | ai:claude
pub(crate) fn offer(main_root: &Path, seat: &Path, lease_id: &str) -> Option<LaneJobs> {
    offer_with(main_root, seat, lease_id, || {
        crate::session::bwrap_availability() == crate::session::BwrapAvailability::Ok
    })
}

/// [`offer`] with the host's bubblewrap probe injected. The lane default is
/// scoped to the returned runner ([`Sandbox::BwrapDefaultOn`]): nothing here
/// touches this process's environment, so the seat launch itself and every
/// other launch in the process keep their own os_wrap resolution.
// trace:BUG-2434 | ai:claude
pub(crate) fn offer_with(
    main_root: &Path,
    seat: &Path,
    lease_id: &str,
    bwrap_live: impl FnOnce() -> bool,
) -> Option<LaneJobs> {
    use colored::Colorize;
    let os_wrap = crate::session::implementer_lane_os_wrap(seat, bwrap_live);
    record_os_wrap_off(main_root, lease_id, !os_wrap.on());
    if os_wrap == crate::session::LaneOsWrap::DefaultOn {
        eprintln!(
            "  {} bubblewrap works on this host, so this lane's test runner is on and runs \
             each job inside bubblewrap (AIDA_OS_WRAP=0 opts out)",
            crate::glyph(crate::glyphs::Glyph::InfoAlt).cyan()
        );
    }
    let mut lane_jobs = LaneJobs::for_lease(main_root, seat, lease_id);
    if let Err(e) = clear_last_test(&lane_jobs) {
        eprintln!("Warning: could not reset lane test evidence: {e}");
        return None;
    }
    if os_wrap == crate::session::LaneOsWrap::DefaultOn {
        lane_jobs.sandbox = Sandbox::BwrapDefaultOn;
    }
    match lane_jobs.prepare() {
        Ok(()) if !os_wrap.on() => {
            eprintln!(
                "{} {}",
                "Warning:".yellow().bold(),
                no_runner_reason(os_wrap)
            );
            None
        }
        Ok(()) => Some(lane_jobs),
        Err(e) => {
            eprintln!(
                "{} the lane job runner is unavailable, so the implementer cannot run tests: {e:#}",
                "Warning:".yellow().bold()
            );
            None
        }
    }
}

/// Why the lane gets no job runner when os_wrap stays off: an explicit
/// opt-out or a host whose bubblewrap does not work, each with its fix.
// trace:BUG-2434 | ai:claude
pub(crate) fn no_runner_reason(os_wrap: crate::session::LaneOsWrap) -> String {
    let why = match os_wrap {
        crate::session::LaneOsWrap::Explicit(_) => {
            "`[contained] os_wrap` is set off (AIDA_OS_WRAP or .aida/config.toml); unset it or \
             set it on"
        }
        _ => "bubblewrap does not work on this host; run `aida doctor --fix-sandbox`",
    };
    format!(
        "the lane job runner needs `[contained] os_wrap` (jobs run only inside bubblewrap), so \
         the implementer cannot run tests and its result says untested=true: {why}"
    )
}

/// The marker a lane's launcher leaves in its results directory when the
/// lane ran without `[contained] os_wrap`, so it had no job runner at all
/// (BUG-2434): the advisor-visible cause behind its `untested=true`.
pub(crate) const OS_WRAP_OFF_MARKER: &str = "os-wrap-off";

/// Record whether `lease_id`'s lane runs without os_wrap; a lane that has it
/// clears a stale marker from an earlier round. trace:BUG-2434 | ai:claude
pub(crate) fn record_os_wrap_off(main_root: &Path, lease_id: &str, off: bool) {
    let dir = results_dir(main_root, lease_id);
    let marker = dir.join(OS_WRAP_OFF_MARKER);
    if off {
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = std::fs::write(&marker, "os_wrap=off\n");
        }
    } else {
        let _ = std::fs::remove_file(&marker);
    }
}

/// Whether `lease_id`'s lane ran without os_wrap (no job runner).
// trace:BUG-2434 | ai:claude
pub(crate) fn lane_ran_without_os_wrap(main_root: &Path, lease_id: &str) -> bool {
    results_dir(main_root, lease_id)
        .join(OS_WRAP_OFF_MARKER)
        .exists()
}

/// Record whether `lease_id`'s lane ran a local test: leave
/// explicit true/false evidence in [`UNTESTED_MARKER`]. Missing evidence is untested.
// trace:BUG-2383 | ai:claude
// trace:BUG-2383 | ai:codex
pub(crate) fn record_untested(main_root: &Path, lease_id: &str, untested: bool) {
    let dir = results_dir(main_root, lease_id);
    let marker = dir.join(UNTESTED_MARKER);
    if untested {
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = std::fs::write(&marker, "untested=true\n");
        }
    } else {
        let _ = std::fs::write(&marker, "untested=false\n");
    }
}

/// Only an explicit tested result clears untested; absence/read failure refuses.
pub(crate) fn lane_was_untested(main_root: &Path, lease_id: &str) -> bool {
    std::fs::read_to_string(results_dir(main_root, lease_id).join(UNTESTED_MARKER))
        .map(|value| value != "untested=false\n")
        .unwrap_or(true)
}

/// Phase output fails closed on absent/unreadable evidence or lease discovery.
// trace:BUG-2383 | ai:codex
/// BUG-2434: a lane that ran without os_wrap says so, so the advisor reading
/// the phase output sees why it had no test runner.
// trace:BUG-2434 | ai:claude
pub(crate) fn phase_test_warning(main_root: &Path, lease: Option<&str>) -> Option<String> {
    if lease
        .map(|lease| lane_was_untested(main_root, lease))
        .unwrap_or(true)
    {
        let line = "the implementer has no completed local test evidence (untested=true); its push reaches CI untested";
        Some(with_os_wrap_off(
            line.to_string(),
            lease.is_some_and(|lease| lane_ran_without_os_wrap(main_root, lease)),
        ))
    } else {
        None
    }
}

/// Append the advisor-visible `os_wrap=off` token to a lane's result or
/// phase line when the lane ran without os_wrap, so no job runner existed:
/// the fix is the host's bubblewrap or its os_wrap setting, not the lane.
// trace:BUG-2434 | ai:claude
pub(crate) fn with_os_wrap_off(line: String, off: bool) -> String {
    if off {
        format!("{line} os_wrap=off")
    } else {
        line
    }
}

/// The output and exit-code files of job `id`.
pub(crate) fn out_path(results: &Path, id: &str) -> PathBuf {
    results.join(format!("{id}.out"))
}
pub(crate) fn rc_path(results: &Path, id: &str) -> PathBuf {
    results.join(format!("{id}.rc"))
}

/// Present while the runner records every job it takes ([`record_taken`]).
/// A runner of an older binary writes no such file.
// trace:TASK-4370 | ai:claude
const RECORDS_TAKEN: &str = "records-taken";

fn taken_path(results: &Path, id: &str) -> PathBuf {
    results.join(format!("{id}.taken"))
}

/// Record that the runner takes job `id`. The caller removes the job file
/// only afterwards, so a job is always in the inbox or on record. When the
/// record fails, [`RECORDS_TAKEN`] goes: no waiter then calls a job unknown.
// trace:TASK-4370 | ai:claude
#[cfg(unix)]
fn record_taken(lane: &LaneJobs, id: &str) {
    if let Err(e) = std::fs::write(taken_path(&lane.results, id), "") {
        let gone = std::fs::remove_file(lane.results.join(RECORDS_TAKEN));
        lane.log(&format!(
            "could not record that job {id} was taken: {e} ({RECORDS_TAKEN} removed: {gone:?})"
        ));
    }
}

/// Whether nothing is at `path`. An unreadable path does not count as absent.
// trace:TASK-4370 | ai:claude
fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Read job `id`'s exit code, when the job has ended.
pub(crate) fn read_rc(results: &Path, id: &str) -> Option<i32> {
    std::fs::read_to_string(rc_path(results, id))
        .ok()?
        .trim()
        .parse()
        .ok()
}

// trace:BUG-2821 | ai:codex
const LAST_TEST: &str = "last-test";

fn clear_last_test(lane: &LaneJobs) -> std::io::Result<()> {
    match std::fs::remove_file(lane.results.join(LAST_TEST)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// trace:BUG-2821 | ai:codex
// Commit the pending tree privately, then materialize its blobs outside the seat.
fn freeze_test_tree(lane: &LaneJobs) -> Option<(tempfile::TempDir, String)> {
    let script = r#"export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_NO_REPLACE_OBJECTS=1
export GIT_ATTR_NOSYSTEM=1
tmp=$1
objects=$(git rev-parse --path-format=absolute --git-path objects)
index=$(git rev-parse --path-format=absolute --git-path index)
exclude=$(git rev-parse --path-format=absolute --git-path info/exclude)
head=$(git rev-parse --verify HEAD)
git init -q --bare --template= --object-format="$(git rev-parse --show-object-format)" "$tmp/git"
mkdir "$tmp/source" "$tmp/git/info"
if [ -f "$exclude" ]; then cp -- "$exclude" "$tmp/git/info/exclude"; fi
export GIT_DIR="$tmp/git" GIT_WORK_TREE="$PWD" GIT_INDEX_FILE="$tmp/index"
export GIT_ALTERNATE_OBJECT_DIRECTORIES="$objects"
if [ -f "$index" ]; then cp -- "$index" "$GIT_INDEX_FILE"; else git read-tree "$head"; fi
git ls-files -v > "$tmp/files"
if grep -q '^[a-zS] ' "$tmp/files"; then exit 1; fi
git -c core.fsmonitor=false -c core.hooksPath=/dev/null -c core.splitIndex=false add -A -- .
git ls-files -s > "$tmp/files"
if grep -q '^160000 ' "$tmp/files"; then exit 1; fi
tree=$(git write-tree)
commit=$(git -c user.name=AIDA -c user.email=aida@localhost commit-tree "$tree" -m 'Lane test snapshot')
export GIT_WORK_TREE="$tmp/source"
printf '%s\n' '* -text -eol -crlf -ident -filter -working-tree-encoding' > "$GIT_DIR/info/attributes"
git read-tree "$commit"
git checkout-index --all --prefix="$tmp/source/"
git rev-parse "$commit^{tree}""#;
    use crate::session::lane_job_wrapped_program_and_args as wrap;
    let scratch = tempfile::tempdir_in(&lane.results).ok()?;
    let args = vec![
        "-ec".into(),
        script.into(),
        "freeze-test-tree".into(),
        scratch.path().to_str()?.into(),
    ];
    let (program, args) = match lane.sandbox {
        #[cfg(test)]
        Sandbox::TestUnwrapped => ("sh".into(), args),
        _ => {
            let os_wrap_on = lane.sandbox == Sandbox::BwrapDefaultOn
                || crate::session::os_wrap_enabled(&lane.seat);
            let (program, mut wrapped) =
                wrap(&lane.seat, os_wrap_on, &[scratch.path().into()], "sh", args).ok()?;
            let bind = seat_bind(&wrapped, &lane.seat)?;
            wrapped[bind] = "--ro-bind".into();
            (program, wrapped)
        }
    };
    let mut cmd = lane_command(&program);
    cmd.current_dir(&lane.seat).args(args);
    let out = crate::command_output_with_timeout(cmd, Duration::from_secs(60))?;
    let tree = std::str::from_utf8(&out.stdout).ok()?.trim();
    (out.status.success() && is_oid(tree)).then(|| (scratch, tree.into()))
}

fn seat_bind(args: &[String], seat: &Path) -> Option<usize> {
    args.windows(3)
        .position(|w| w[0] == "--bind" && w[1] == w[2] && seat.starts_with(Path::new(&w[1])))
}

fn record_test(lane: &LaneJobs, id: &str, rc: i32, tree: Option<&str>) {
    let path = lane.results.join(LAST_TEST);
    let evidence = format!("{id} {rc} frozen:{}\n", tree.unwrap_or("-"));
    if aida_core::fs_atomic::write_atomic(&path, evidence).is_err() {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) fn test_result(main: &Path, lease: &str, tip: Option<&str>) -> (bool, String) {
    let evidence =
        std::fs::read_to_string(results_dir(main, lease).join(LAST_TEST)).unwrap_or_default();
    let fields: Vec<_> = evidence.split_whitespace().collect();
    let [id, rc, tree] = fields.as_slice() else {
        return (true, String::new());
    };
    let Ok(rc) = rc.parse::<i32>() else {
        return (true, String::new());
    };
    if !valid_id(id) {
        return (true, String::new());
    }
    let published = tip.filter(|oid| is_oid(oid)).and_then(|oid| {
        crate::ship_from_seat::git_text(
            main,
            &["rev-parse", "--verify", &format!("{oid}^{{tree}}")],
        )
        .ok()
    });
    let tree = tree.strip_prefix("frozen:").filter(|tree| is_oid(tree));
    let untested = rc != 0 || tree.is_none() || published.as_deref() != tree;
    let failed = if rc == 0 { "" } else { " failed" };
    (
        untested,
        format!("last targeted test{failed}: job {id}, rc={rc}"),
    )
}

/// How a lane's jobs went, for its result line.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    /// Jobs that ran to an exit code of their own (pass or fail).
    pub(crate) completed: AtomicU32,
    /// Of those, the `cargo test` jobs: a check or build tests nothing.
    pub(crate) tested: AtomicU32,
    /// Jobs refused, timed out or stopped.
    pub(crate) incomplete: AtomicU32,
}

impl Tally {
    /// Historical executed-test count, used by runner fixture assertions.
    #[cfg(test)]
    pub(crate) fn untested(&self) -> bool {
        self.tested.load(Ordering::Relaxed) == 0
    }

    /// Count a job that exited with an exit code of its own.
    pub(crate) fn record_exit(&self, job: &JobRequest, output: impl std::io::Read) {
        self.completed.fetch_add(1, Ordering::Relaxed);
        if runs_tests(job) && executed_tests(output) {
            self.tested.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Require a libtest result with at least one executed test, passing or failing.
/// Cargo errors and zero-match/ignored-only runs supply no such evidence. Read
/// at most 16 MiB; missing, unreadable or truncated evidence stays untested.
// trace:BUG-2383 | ai:codex
fn executed_tests(output: impl std::io::Read) -> bool {
    use std::io::{BufRead, BufReader, Read};
    BufReader::new(output.take(16 * 1024 * 1024))
        .lines()
        .map_while(Result::ok)
        .any(|line| {
            let Some(summary) = line.strip_prefix("test result: ") else {
                return false;
            };
            let Some((verdict, counts)) = summary.split_once(". ") else {
                return false;
            };
            if !matches!(verdict, "ok" | "FAILED") {
                return false;
            }
            counts.split(';').any(|field| {
                let mut words = field.split_whitespace();
                matches!((words.next().and_then(|n| n.parse::<u64>().ok()), words.next()),
                    (Some(n), Some("passed" | "failed")) if n > 0)
            })
        })
}

/// Whether `job` runs tests: a `cargo test` without `--no-run` (cargo's
/// option, before `--`) or `--list` (the test harness's, after it). Both
/// build and exit without running a test (round-3 finding 6).
// trace:BUG-2383 | ai:claude
pub(crate) fn runs_tests(job: &JobRequest) -> bool {
    if job.argv.get(1).map(String::as_str) != Some("test") {
        return false;
    }
    let mut harness = false;
    for arg in &job.argv[2..] {
        if arg == "--" && !harness {
            harness = true;
            continue;
        }
        if (!harness && arg == "--no-run") || (harness && arg == "--list") {
            return false;
        }
    }
    true
}

/// How a job is sandboxed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sandbox {
    /// The job's own bubblewrap profile; refused when it cannot run or the
    /// seat's `[contained] os_wrap` is off.
    Bwrap,
    /// The same profile for a lane whose unset os_wrap defaulted on because
    /// bubblewrap works here (BUG-2434). The default lives on this runner
    /// only, never in the process environment. trace:BUG-2434 | ai:claude
    BwrapDefaultOn,
    /// Tests only: run the fixture program directly.
    #[cfg(test)]
    TestUnwrapped,
}

/// Where one lane's jobs run.
#[derive(Debug, Clone)]
pub(crate) struct LaneJobs {
    /// The seat root: jobs run here.
    pub(crate) seat: PathBuf,
    /// `<seat>/.aida/lane-jobs`.
    pub(crate) inbox: PathBuf,
    /// The host-only results directory.
    pub(crate) results: PathBuf,
    /// The lease id, carried as the lane marker on every job.
    pub(crate) lease_id: String,
    /// The seat's build environment (its cargo target, no compiler wrapper).
    pub(crate) build_env: Vec<(String, String)>,
    /// The launcher environment a job inherits, already cut down by
    /// [`scrub_host_env`].
    pub(crate) host_env: Vec<(String, String)>,
    /// The program a job's `cargo` resolves to, looked up on the job's
    /// `PATH`: there, the slot-limiting wrapper on a configured host. Tests
    /// point it at a fixture.
    pub(crate) program: String,
    /// How each job is sandboxed.
    pub(crate) sandbox: Sandbox,
}

impl LaneJobs {
    /// The lane for `lease_id`'s seat at `seat`, with results under
    /// `main_root`. The seat's build environment comes from its host-recorded
    /// clone record, else from the lease's cargo target directory.
    pub(crate) fn for_lease(main_root: &Path, seat: &Path, lease_id: &str) -> Self {
        let mut build_env: Vec<(String, String)> =
            if let Some(clone) = crate::seat_clone::host_recorded_clone(main_root, seat) {
                crate::seat_clone::seat_build_env(&clone)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect()
            } else {
                crate::list_leases(main_root)
                    .into_iter()
                    .find(|l| l.id == lease_id)
                    .and_then(|l| l.cargo_target_dir)
                    .map(|dir| vec![("CARGO_TARGET_DIR".to_string(), dir.display().to_string())])
                    .unwrap_or_default()
            };
        // trace:STORY-2641 | ai:codex
        let parent = aida_core::exec_context::Environment::capture();
        for (key, value) in lane_sccache_env(&parent) {
            build_env.retain(|(existing, _)| existing != &key);
            build_env.push((key, value));
        }
        Self {
            seat: seat.to_path_buf(),
            inbox: seat.join(INBOX_RELATIVE),
            results: results_dir(main_root, lease_id),
            lease_id: lease_id.to_string(),
            build_env,
            // vars_os: a non-UTF-8 variable is dropped, never a panic.
            host_env: scrub_host_env(
                std::env::vars_os()
                    .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
            ),
            program: "cargo".to_string(),
            sandbox: Sandbox::Bwrap,
        }
    }

    /// The whole environment of a job: the scrubbed launcher environment,
    /// the seat's build environment, the job's own allow-listed variables and
    /// the lane marker. Each source is filtered again here, so nothing outside
    /// the allow-lists reaches a job whatever a caller put in `self`.
    pub(crate) fn job_env(&self, job: &JobRequest) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in &self.host_env {
            if host_key_allowed(k) {
                env.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in &self.build_env {
            if BUILD_ENV_ALLOWED.contains(&k.as_str()) {
                env.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in &job.env {
            if ALLOWED_ENV.contains(&k.as_str()) {
                env.insert(k.clone(), v.clone());
            }
        }
        // Gates run arbitrary fixtures, which must not write the host HOME or
        // inherit a launcher/test temporary directory hidden by the namespace.
        // Keep toolchains explicitly located before replacing HOME.
        // trace:STORY-2640 | ai:codex
        if fast_gate_job(job) {
            if let Some(home) = env.get("HOME").cloned() {
                env.entry("CARGO_HOME".into())
                    .or_insert_with(|| format!("{home}/.cargo"));
                env.entry("RUSTUP_HOME".into())
                    .or_insert_with(|| format!("{home}/.rustup"));
            }
            env.insert(
                "HOME".into(),
                fast_gate_home(&self.seat).display().to_string(),
            );
        }
        // Bubblewrap replaces /dev and /tmp. A launcher's TMPDIR (including
        // an outer lane's /dev/shm directory) may not exist in this namespace.
        // trace:TASK-3099 | ai:codex
        env.insert("TMPDIR".into(), "/tmp".into());
        env.insert(
            crate::headless_background::LANE_MARKER_ENV.to_string(),
            self.lease_id.clone(),
        );
        // trace:BUG-2383 | ai:claude
        env.insert(OFFLINE_ENV.0.to_string(), OFFLINE_ENV.1.to_string());
        env
    }

    /// The paths a job's sandbox may write besides the seat: its cargo
    /// target, the optional lane-only sccache directory, and the host cargo
    /// wrapper's slot locks and slot log, so the job queues for a slot with
    /// every other cargo on the host and its run is recorded.
    ///
    /// Nothing in cargo home is writable. `bin/` holds the rustup proxies
    /// (`cargo`, `rustc`), `config.toml` can name a `build.rustc-wrapper`,
    /// and `registry/src/` and `git/checkouts/` hold the extracted
    /// dependency sources, `build.rs` included, that the host's next cargo
    /// compiles and runs. A job that could write any of them would run its
    /// code on the host, unsandboxed. The download caches are not writable
    /// either: cargo does not re-verify a cached `.crate` before extracting
    /// it. Jobs run offline instead ([`OFFLINE_ENV`]).
    // trace:BUG-2383 | ai:claude
    pub(crate) fn sandbox_rw_paths(&self, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
        let mut rw = Vec::new();
        if let Some(target) = self.target_dir() {
            rw.push(target);
        }
        // trace:STORY-2641 | ai:codex
        if let Some(cache) = env.get("SCCACHE_DIR") {
            rw.push(PathBuf::from(cache));
        }
        let home = env.get("HOME").map(PathBuf::from);
        let runtime = env
            .get("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        rw.push(runtime.join(format!("cargo-slots-{}", current_uid())));
        if let Some(home) = home {
            rw.push(home.join(".local/state/cargo-slots"));
        }
        rw
    }

    /// The seat's cargo target directory, from its build environment.
    fn target_dir(&self) -> Option<PathBuf> {
        self.build_env
            .iter()
            .find(|(k, _)| k == "CARGO_TARGET_DIR")
            .map(|(_, v)| PathBuf::from(v))
    }

    /// Create the inbox and the results directory. Refuses an inbox path
    /// the seat turned into a symlink, so the host never creates a directory
    /// outside the seat.
    pub(crate) fn prepare(&self) -> Result<()> {
        #[cfg(not(unix))]
        anyhow::bail!("the lane job runner needs a unix host");
        let mut path = self.seat.clone();
        for part in Path::new(INBOX_RELATIVE).components() {
            path.push(part);
            if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_dir()) {
                anyhow::bail!(
                    "{} is not a directory (a symlink?); the lane job runner will not use it",
                    path.display()
                );
            }
        }
        std::fs::create_dir_all(&self.inbox)
            .with_context(|| format!("create {}", self.inbox.display()))?;
        self.prepare_cache()?;
        std::fs::create_dir_all(&self.results)
            .with_context(|| format!("create {}", self.results.display()))?;
        Ok(())
    }

    fn prepare_cache(&self) -> Result<()> {
        // Only the host-selected lane cache is made writable; cargo home stays read-only.
        // trace:STORY-2641 | ai:codex
        if let Some((_, cache)) = self.build_env.iter().find(|(key, _)| key == "SCCACHE_DIR") {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700).create(cache)?;
            let metadata = std::fs::symlink_metadata(cache)?;
            anyhow::ensure!(
                metadata.is_dir()
                    && metadata.uid() == current_uid()
                    && metadata.mode() & 0o7777 == 0o700,
                "lane sccache directory {} must be owned by uid {} with mode 0700; \
                 if you own it, run chmod 700 -- {}; otherwise ask its owner to repair or remove it",
                cache,
                current_uid(),
                crate::shell_quote(cache)
            );
        }
        Ok(())
    }

    /// Append one line to the lane's `jobs.log` and the launcher's stderr.
    fn log(&self, line: &str) {
        eprintln!("  lane job: {line}");
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.results.join("jobs.log"))
        {
            let _ = writeln!(f, "{} {line}", chrono::Utc::now().to_rfc3339());
        }
    }
}

/// A running job runner. Dropping it (or [`Runner::stop`]) stops the thread,
/// stopping any job still running.
pub(crate) struct Runner {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// The heartbeat thread of a published runner.
    heartbeat: Option<std::thread::JoinHandle<()>>,
    /// The results directory the heartbeat is written to.
    results: PathBuf,
    pub(crate) tally: Arc<Tally>,
    /// The main root and lease id whose [`RunnerRecord`] this runner
    /// stamped, cleared again when it stops.
    published: Option<(PathBuf, String)>,
}

impl Runner {
    /// Start the runner for `lane` and publish it on the lane's lease under
    /// `main_root`, so the seat finds it through [`resolve_seat_dirs`]
    /// whatever its vendor strips from a tool shell's environment. When the
    /// record cannot be written the runner still starts, but the seat cannot
    /// find it and the lane reports `untested=true`.
    // trace:BUG-2383 | ai:claude
    pub(crate) fn start_published(
        lane: LaneJobs,
        main_root: &Path,
        startup: Option<crate::lane_admission::Release>,
    ) -> Self {
        let lease_id = lane.lease_id.clone();
        crate::signal_log::init(main_root);
        let mut runner = Self::start_with_admission(lane, startup);
        match publish(main_root, &lease_id) {
            Ok(record) => {
                runner.heartbeat = start_heartbeat(&runner.results, record, runner.stop.clone());
                runner.published = Some((main_root.to_path_buf(), lease_id));
            }
            Err(e) => eprintln!(
                "  lane job: could not publish the runner on lease {lease_id}, so the \
                 implementer cannot find it and its result says untested=true: {e:#}"
            ),
        }
        runner
    }

    /// Start the runner for `lane` on its own thread, unpublished.
    #[cfg(test)]
    pub(crate) fn start(lane: LaneJobs) -> Self {
        Self::start_with_admission(lane, None)
    }

    fn start_with_admission(
        lane: LaneJobs,
        startup: Option<crate::lane_admission::Release>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let tally = Arc::new(Tally::default());
        let results = lane.results.clone();
        // Before the first job is taken. trace:TASK-4370 | ai:claude
        if let Err(e) = std::fs::write(results.join(RECORDS_TAKEN), "") {
            lane.log(&format!("could not write {RECORDS_TAKEN}: {e}"));
        }
        let handle = {
            let stop = stop.clone();
            let tally = tally.clone();
            std::thread::Builder::new()
                .name("lane-job-runner".into())
                .spawn(move || run_loop(&lane, &stop, &tally, startup))
                .ok()
        };
        Self {
            stop,
            handle,
            heartbeat: None,
            results,
            tally,
            published: None,
        }
    }

    /// Stop the runner and wait for its thread.
    pub(crate) fn stop(mut self) -> Arc<Tally> {
        self.halt();
        self.tally.clone()
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
            let _ = std::fs::remove_file(heartbeat_path(&self.results));
        }
        if let Some((main_root, lease_id)) = self.published.take() {
            let _ = unpublish(main_root.as_path(), &lease_id);
        }
    }
}

/// Write the first heartbeat for `record` now, then rewrite it every
/// [`HEARTBEAT_EVERY`] on its own thread until `stop`. Writing the first one
/// before returning means a seat launched right after publication already
/// finds the runner live. `None` when the first write fails: the seat then
/// never sees the runner as live and the lane reports `untested=true`.
// trace:BUG-2383 | ai:claude
fn start_heartbeat(
    results: &Path,
    record: RunnerRecord,
    stop: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let beat = move |counter: u64| Heartbeat {
        protocol: record.protocol,
        runner_started_at: record.runner_started_at.clone(),
        counter,
        written_at_ms: unix_ms(std::time::SystemTime::now()),
    };
    if let Err(e) = write_heartbeat(results, &beat(0)) {
        eprintln!(
            "  lane job: could not write the runner heartbeat, so the implementer cannot \
             find the runner and its result says untested=true: {e:#}"
        );
        return None;
    }
    let results = results.to_path_buf();
    std::thread::Builder::new()
        .name("lane-job-heartbeat".into())
        .spawn(move || {
            let mut counter = 0;
            let mut last = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                if last.elapsed() >= HEARTBEAT_EVERY {
                    counter += 1;
                    let _ = write_heartbeat(&results, &beat(counter));
                    last = Instant::now();
                }
            }
        })
        .ok()
}

/// The lease file of `lease_id` under `main_root`.
fn lease_path(main_root: &Path, lease_id: &str) -> PathBuf {
    main_root
        .join(".aida")
        .join("sessions")
        .join(format!("{lease_id}.toml"))
}

/// Rewrite `lease_id`'s [`LEASE_FIELD`] under the lease write lock: set it to
/// `record`, or remove it.
// trace:BUG-2383 | ai:claude
fn rewrite_record(main_root: &Path, lease_id: &str, record: Option<&RunnerRecord>) -> Result<()> {
    use toml_edit::{value, DocumentMut, Item, Table};
    if !valid_lease_id(lease_id) {
        anyhow::bail!("`{lease_id}` is not a lease id");
    }
    let path = lease_path(main_root, lease_id);
    crate::session::with_lease_write_lock(main_root, || {
        let body = std::fs::read_to_string(&path)
            .with_context(|| format!("reading lease {}", path.display()))?;
        let mut doc = body
            .parse::<DocumentMut>()
            .with_context(|| format!("parsing lease {}", path.display()))?;
        match record {
            Some(record) => {
                let mut table = Table::new();
                table["protocol"] = value(i64::from(record.protocol));
                table["runner_pid"] = value(i64::from(record.runner_pid));
                table["runner_started_at"] = value(record.runner_started_at.clone());
                doc[LEASE_FIELD] = Item::Table(table);
            }
            None => {
                doc.remove(LEASE_FIELD);
            }
        }
        aida_core::write_atomic(&path, doc.to_string())
            .with_context(|| format!("writing lease {}", path.display()))
    })
}

/// Stamp this process as `lease_id`'s lane job runner, returning the record.
// trace:BUG-2383 | ai:claude
pub(crate) fn publish(main_root: &Path, lease_id: &str) -> Result<RunnerRecord> {
    let pid = std::process::id();
    let started = crate::process_probe::process_start_identity(pid)
        .context("this process has no readable start identity")?;
    let record = RunnerRecord {
        protocol: PROTOCOL,
        runner_pid: pid,
        runner_started_at: started,
    };
    rewrite_record(main_root, lease_id, Some(&record))?;
    Ok(record)
}

/// Clear `lease_id`'s runner record.
pub(crate) fn unpublish(main_root: &Path, lease_id: &str) -> Result<()> {
    rewrite_record(main_root, lease_id, None)
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.halt();
    }
}

const POLL: Duration = Duration::from_millis(500);

#[cfg(unix)]
fn run_loop(
    lane: &LaneJobs,
    stop: &AtomicBool,
    tally: &Tally,
    mut startup: Option<crate::lane_admission::Release>,
) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut seed_note: Option<SeedNote> = None;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let inbox = match inbox::InboxDir::open(lane) {
            Ok(inbox) => inbox,
            Err(e) => {
                if !warned {
                    warned = true;
                    lane.log(&format!(
                        "cannot open the inbox {} without following a symlink: {e}",
                        lane.inbox.display()
                    ));
                }
                std::thread::sleep(POLL);
                continue;
            }
        };
        match next_job(lane, &inbox, &mut seen) {
            Some((id, job)) => {
                let note = seed_note.get_or_insert_with(|| seed_lane_target(lane));
                // Only a job whose cargo actually built ends the cold start:
                // a `--help` run or a refusal leaves the lane cold.
                // trace:BUG-2682 | ai:claude
                if run_one(lane, &id, job, stop, tally, note) {
                    if let Some(startup) = startup.take() {
                        lane.log("first build finished: host cold-start slot released");
                        startup.first_build_finished();
                    }
                }
            }
            None => std::thread::sleep(POLL),
        }
    }
}

#[cfg(not(unix))]
fn run_loop(
    _lane: &LaneJobs,
    _stop: &AtomicBool,
    _tally: &Tally,
    _startup: Option<crate::lane_admission::Release>,
) {
}

/// What the seed before the first job found.
#[derive(Debug, Clone)]
pub(crate) struct SeedNote {
    /// Which path ran, for the lane log and every job's output: `seed:
    /// reflink`, `seed: warm`, `seed: overlay gen=<id>` or `seed: cold
    /// (<reason>)`.
    pub(crate) note: String,
    // trace:BUG-3112 | ai:codex
    lost: Option<String>,
    /// Nothing was seeded or already warm: the first build is cold, so a job
    /// gets [`MAX_TIMEOUT_SECS`] by default ([`timeout_for`]).
    pub(crate) cold: bool,
    /// The overlay every job of this lane mounts its profile directory on.
    #[cfg(unix)]
    pub(crate) overlay: Option<crate::seat_target_overlay::LaneOverlay>,
}

impl SeedNote {
    fn cold(target: Option<&Path>, why: &str) -> Self {
        Self::new(target, format!("seed: cold ({why})"), true)
    }

    fn new(target: Option<&Path>, note: String, cold: bool) -> Self {
        let note = match target {
            Some(t) => format!("seat target {}: {note}", t.display()),
            None => note,
        };
        Self {
            note,
            lost: None,
            cold,
            #[cfg(unix)]
            overlay: None,
        }
    }
}

/// The main checkout of `lane`, from its results directory
/// (`<main>/.aida/lane-jobs/<lease>`).
fn lane_main_root(lane: &LaneJobs) -> Option<&Path> {
    lane.results.ancestors().nth(3)
}

// trace:BUG-3112 | ai:codex
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_UNSHARE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Seed the seat's cargo target from the primary's before the first job, and
/// say which path ran.
fn seed_lane_target(lane: &LaneJobs) -> SeedNote {
    let note = seed_lane_target_with(lane, "unshare");
    if note.lost.is_none() {
        lane.log(&note.note);
    }
    note
}

/// [`seed_lane_target`] with the `unshare` program to use. Order: a lane
/// with a record reuses its complete generation, goes cold if changed, or
/// snapshots if gone. Without a record try a reflink seed (or an already warm
/// target); else a generation overlay (BUG-2383 part 2); else cold. A cold
/// fallback only reports `seed: cold (<reason>)`: it never fails the lane.
// trace:BUG-2383 | ai:claude
pub(crate) fn seed_lane_target_with(lane: &LaneJobs, unshare: &str) -> SeedNote {
    let Some(target) = lane.target_dir() else {
        return SeedNote::cold(None, "the seat has no cargo target of its own");
    };
    let Some(main_target) = target
        .parent()
        .and_then(Path::parent)
        .filter(|t| t.file_name() == Some(std::ffi::OsStr::new("target")))
    else {
        return SeedNote::cold(Some(&target), "not under the primary's target");
    };
    #[cfg(unix)]
    let on_overlay = crate::seat_target_overlay::lane_has_overlay(main_target, &lane.lease_id);
    #[cfg(not(unix))]
    let on_overlay = false;
    let reflink_why = if on_overlay {
        "the lane runs on an overlay".to_string()
    } else {
        use crate::seat_target_seed::{seed_seat_target, Seeded, LOCK_WAIT};
        let results = seed_seat_target(main_target, &target, LOCK_WAIT);
        if results.iter().any(|(_, s)| *s == Seeded::Reflinked) {
            return SeedNote::new(Some(&target), "seed: reflink".into(), false);
        }
        if results.iter().any(|(_, s)| *s == Seeded::AlreadyWarm) {
            return SeedNote::new(Some(&target), "seed: warm".into(), false);
        }
        crate::seat_target_seed::describe(&results)
    };
    #[cfg(unix)]
    {
        let mut report = String::new();
        let mut lost = None;
        #[cfg(test)]
        let unshare = if lane.sandbox == Sandbox::TestUnwrapped {
            "true"
        } else {
            unshare
        };
        let selected = overlay_for(lane, main_target, &target, unshare, &mut report, &mut lost);
        let mut seed = match selected {
            Ok(overlay) => {
                let mut note = SeedNote::new(
                    Some(&target),
                    format!("seed: overlay gen={}", overlay.generation),
                    false,
                );
                note.overlay = Some(overlay);
                note
            }
            Err(why) => SeedNote::cold(Some(&target), &format!("{reflink_why}; overlay: {why}")),
        };
        seed.lost = lost;
        seed.note.push_str(&report);
        seed
    }
    #[cfg(not(unix))]
    {
        let _ = unshare;
        SeedNote::cold(Some(&target), &reflink_why)
    }
}

/// Reuse the recorded generation or snapshot the primary and pin it for this
/// lane (one step, under the lane-base lock), collect unpinned ones, ready
/// the lane's host-only overlay and prove it mounts.
#[cfg(unix)]
fn overlay_for(
    lane: &LaneJobs,
    main_target: &Path,
    target: &Path,
    unshare: &str,
    report: &mut String,
    lost: &mut Option<String>,
) -> std::result::Result<crate::seat_target_overlay::LaneOverlay, String> {
    use crate::seat_target_overlay as ov;
    use crate::seat_target_seed::{LOCK_WAIT, SEED_PROFILES};
    let profile = SEED_PROFILES[0];
    // trace:BUG-3112 | ai:codex
    // The lane-base lock stays held even while snapshot waits for the primary's build.
    let lock = ov::base_lock(main_target, LOCK_WAIT)?;
    let generation = match ov::recorded(main_target, &lane.lease_id, lost)? {
        Some(saved) => saved,
        None => ov::snapshot_locked(main_target, profile, &lane.lease_id, LOCK_WAIT)?,
    };
    let overlay = ov::prepare_lane(main_target, target, profile, &lane.lease_id, &generation)?;
    drop(lock);
    if let Some(root) = lane_main_root(lane) {
        let keep = Some(generation.dir.as_path());
        ov::gc(main_target, root, keep, LOCK_WAIT, ov::GC_LIMIT, report);
    }
    ov::probe(unshare, &overlay)?;
    Ok(overlay)
}

/// The next job in the inbox, oldest name first, taken out of the inbox
/// through the inbox's directory handle. A file that is not a regular file
/// (a symlink included), is too large, or does not parse is answered with a
/// refusal.
#[cfg(unix)]
fn next_job(
    lane: &LaneJobs,
    inbox: &inbox::InboxDir,
    seen: &mut HashSet<String>,
) -> Option<(String, std::result::Result<JobRequest, String>)> {
    let mut names: Vec<String> = inbox
        .names(&lane.inbox)
        .into_iter()
        .filter_map(|n| n.strip_suffix(".job").map(String::from))
        .filter(|id| !seen.contains(id))
        .collect();
    names.sort();
    let id = names.into_iter().next()?;
    seen.insert(id.clone());
    let name = format!("{id}.job");
    let parsed = inbox.read_job(&name);
    // The record first, the removal second. trace:TASK-4370 | ai:claude
    if valid_id(&id) {
        record_taken(lane, &id);
    }
    inbox.remove(&name);
    if !valid_id(&id) {
        lane.log(&format!("ignored a job file with an invalid id {id:?}"));
        return None;
    }
    Some((id, parsed))
}

/// The inbox, held as a directory handle opened with `O_NOFOLLOW` at every
/// component below the seat root (finding 9 of the BUG-2383 review).
#[cfg(unix)]
mod inbox {
    use super::{JobRequest, LaneJobs, INBOX_RELATIVE, MAX_JOB_BYTES};
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::Path;

    pub(super) struct InboxDir {
        dir: File,
    }

    /// `openat(dir, name, flags | O_NOFOLLOW | O_CLOEXEC)`.
    fn openat_nofollow(dir: &File, name: &OsStr, flags: libc::c_int) -> std::io::Result<File> {
        let c = CString::new(name.as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: `c` is NUL-terminated and `dir` stays open for the call.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by openat and nothing else owns it.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    impl InboxDir {
        /// Open `<seat>/.aida/lane-jobs` without following a symlink at
        /// `.aida` or `lane-jobs`.
        pub(super) fn open(lane: &LaneJobs) -> std::io::Result<Self> {
            let mut dir = File::open(&lane.seat)?;
            for part in Path::new(INBOX_RELATIVE).components() {
                dir = openat_nofollow(&dir, part.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY)?;
            }
            Ok(Self { dir })
        }

        /// The names in the inbox. They are listed by path, so the listing
        /// is used only when that path is still the directory this handle
        /// holds; every open and removal goes through the handle.
        pub(super) fn names(&self, path: &Path) -> Vec<String> {
            let (Ok(held), Ok(listed)) = (self.dir.metadata(), std::fs::symlink_metadata(path))
            else {
                return Vec::new();
            };
            if !listed.is_dir() || held.dev() != listed.dev() || held.ino() != listed.ino() {
                return Vec::new();
            }
            let Ok(entries) = std::fs::read_dir(path) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .collect()
        }

        /// Read job file `name`: a regular file of at most
        /// [`MAX_JOB_BYTES`], never through a symlink, never blocking on a
        /// FIFO.
        pub(super) fn read_job(&self, name: &str) -> std::result::Result<JobRequest, String> {
            let file = openat_nofollow(
                &self.dir,
                OsStr::new(name),
                libc::O_RDONLY | libc::O_NONBLOCK,
            )
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    "the job file is a symlink, not a regular file".to_string()
                } else {
                    format!("read the job: {e}")
                }
            })?;
            let meta = file.metadata().map_err(|e| format!("read the job: {e}"))?;
            if !meta.is_file() {
                return Err("the job file is not a regular file".into());
            }
            if meta.len() > MAX_JOB_BYTES {
                return Err(format!("the job file is over {MAX_JOB_BYTES} bytes"));
            }
            let mut body = String::new();
            file.take(MAX_JOB_BYTES)
                .read_to_string(&mut body)
                .map_err(|e| format!("read the job: {e}"))?;
            serde_json::from_str(&body).map_err(|e| format!("the job file does not parse: {e}"))
        }

        /// Remove `name` from the inbox (never a path outside it).
        pub(super) fn remove(&self, name: &str) {
            let Ok(c) = CString::new(name) else {
                return;
            };
            // SAFETY: `c` is NUL-terminated and `self.dir` is open.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), c.as_ptr(), 0) };
        }
    }
}

/// The real uid, for the cargo wrapper's slot directory name.
fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    #[cfg(unix)]
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    uid
}

/// Where `program` resolves on `env`'s `PATH` (a path with a `/` is taken
/// as given).
pub(crate) fn resolve_program(program: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if program.contains('/') {
        let p = PathBuf::from(program);
        return p.is_file().then_some(p);
    }
    let path = env.get("PATH")?;
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Write `rc` for job `id` atomically.
fn finish(lane: &LaneJobs, id: &str, rc: i32) {
    let tmp = lane.results.join(format!(".{id}.rc.tmp"));
    if std::fs::write(&tmp, format!("{rc}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, rc_path(&lane.results, id));
    }
}

/// Run job `id`; true when it was a `cargo build`/`cargo test` whose build
/// finished ([`cargo_built`]).
fn run_one(
    lane: &LaneJobs,
    id: &str,
    job: std::result::Result<JobRequest, String>,
    stop: &AtomicBool,
    tally: &Tally,
    seed: &mut SeedNote,
) -> bool {
    run_one_timed(lane, id, job, stop, tally, seed, timeout_for)
}

#[allow(clippy::too_many_arguments)]
fn run_one_timed(
    lane: &LaneJobs,
    id: &str,
    job: std::result::Result<JobRequest, String>,
    stop: &AtomicBool,
    tally: &Tally,
    seed: &mut SeedNote,
    timeout: impl FnOnce(&JobRequest, bool) -> Duration,
) -> bool {
    run_one_authorized(lane, id, job, stop, tally, seed, timeout, false, None).1
}

/// Every path a job is given: the seat, its program, absolute arguments, writable
/// and allowed paths, and each absolute part of every environment value.
// trace:BUG-3004 | ai:claude
pub(crate) fn job_given_paths(
    seat: &Path,
    program: &str,
    args: &[String],
    rw: &[PathBuf],
    allow: &[String],
    env: &BTreeMap<String, String>,
) -> Vec<PathBuf> {
    let mut given: Vec<PathBuf> = vec![seat.into(), program.into()];
    given.extend(args.iter().map(PathBuf::from).filter(|p| p.is_absolute()));
    given.extend(rw.iter().cloned().chain(allow.iter().map(PathBuf::from)));
    given.extend(
        env.values()
            .flat_map(std::env::split_paths)
            .filter(|p| p.is_absolute()),
    );
    given
}

// Only the host calls this with a trusted command; seat submissions retain validate().
// trace:BUG-2512 | ai:codex
#[allow(clippy::too_many_arguments)]
fn run_one_authorized(
    lane: &LaneJobs,
    id: &str,
    job: std::result::Result<JobRequest, String>,
    stop: &AtomicBool,
    tally: &Tally,
    seed: &mut SeedNote,
    timeout: impl FnOnce(&JobRequest, bool) -> Duration,
    host_gate: bool,
    repair_snapshot: Option<&Path>,
) -> (Option<i32>, bool) {
    let out_file = out_path(&lane.results, id);
    let test = !host_gate && job.as_ref().map_or(true, runs_tests);
    if test {
        record_test(lane, id, STOPPED_RC, None);
    }
    let refuse = |why: &str| {
        if test {
            record_test(lane, id, REFUSED_RC, None);
        }
        let _ = std::fs::write(&out_file, format!("lane job refused: {why}\n"));
        finish(lane, id, REFUSED_RC);
        tally.incomplete.fetch_add(1, Ordering::Relaxed);
        lane.log(&format!("{id} refused: {why}"));
        (None, false)
    };
    let job = match job.and_then(|j| {
        if host_gate && fast_gate_job(&j) && j.env.is_empty() {
            Ok(j)
        } else {
            validate(&j).map(|()| j)
        }
    }) {
        Ok(job) => job,
        Err(why) => return refuse(&why),
    };
    let mut env = lane.job_env(&job);
    let Some(cargo) = resolve_program(
        if fast_gate_job(&job) {
            &job.argv[0]
        } else {
            &lane.program
        },
        &env,
    ) else {
        return refuse(&format!("`{}` is not on the job's PATH", job.argv[0]));
    };
    let (job_program, args) = cargo_with_cache_lifecycle(&cargo, job.argv[1..].to_vec(), &env);
    let command_len = 1 + args.len();
    // The sandbox binds the seat's cargo target with `--bind-try`, which
    // skips an absent path: on a cold (unseeded) target cargo would then
    // find it read-only and fail before compiling. The host creates it.
    // trace:BUG-2383 | ai:claude
    if let Some(target) = lane.target_dir() {
        if let Err(e) = std::fs::create_dir_all(&target) {
            return refuse(&format!(
                "create the cargo target {}: {e}",
                target.display()
            ));
        }
    }
    let freeze = test
        && match lane.sandbox {
            #[cfg(test)]
            Sandbox::TestUnwrapped => lane.seat.join(".git").exists(),
            _ => true,
        };
    let frozen = if freeze {
        match freeze_test_tree(lane) {
            Some(frozen) => Some(frozen),
            None => return refuse("could not freeze the pending tree for the targeted test"),
        }
    } else {
        None
    };
    let (program, args) = match lane.sandbox {
        // trace:BUG-2434 | ai:claude
        Sandbox::Bwrap | Sandbox::BwrapDefaultOn => {
            let rw = lane.sandbox_rw_paths(&env);
            let root = crate::find_project_root_from(&lane.seat).unwrap_or(lane.seat.clone());
            let allow = crate::session::contained_read_allowlist(&root);
            let given = job_given_paths(&lane.seat, &job_program, &args, &rw, &allow, &env);
            match crate::session::lane_job_wrapped_program_and_args(
                &lane.seat,
                lane.sandbox == Sandbox::BwrapDefaultOn
                    || crate::session::os_wrap_enabled(&lane.seat),
                &rw,
                &job_program,
                args,
            ) {
                Ok((program, mut args)) => {
                    // trace:BUG-3004 | ai:claude — before every other edit of the arguments.
                    let given: Vec<&Path> = given.iter().map(PathBuf::as_path).collect();
                    crate::session::mount_private_folder(&mut args, Path::new("/var/tmp"), &given);
                    // trace:STORY-2640 | ai:codex — Cargo's offline flag alone
                    // cannot keep a Makefile's arbitrary children offline.
                    if fast_gate_job(&job) {
                        args = fast_gate_namespaces(args, &lane.seat, command_len);
                    }
                    if let Some((snapshot, _)) = &frozen {
                        let Some(bind) = seat_bind(&args, &lane.seat) else {
                            return refuse("could not bind the frozen test tree");
                        };
                        args[bind] = "--ro-bind".into();
                        args[bind + 1] = snapshot.path().join("source").display().to_string();
                        if lane.target_dir().is_none() {
                            env.insert("CARGO_TARGET_DIR".into(), "/tmp/aida-test-target".into());
                        }
                    }
                    if let Some(snapshot) = repair_snapshot {
                        // The one read-write `--bind` is the seat's project root
                        // (other writable paths use `--bind-try`). trace:TASK-3804 | ai:claude
                        let Some(bind) = seat_bind(&args, &lane.seat) else {
                            return refuse("could not pin repair compile source read-only");
                        };
                        args[bind] = "--ro-bind".into();
                        // The gate HOME lives in the now read-only seat: move it
                        // to the sandbox's private /tmp. trace:TASK-3804 | ai:claude
                        let home = fast_gate_home(&lane.seat).display().to_string();
                        if let Some(dir) = args
                            .windows(2)
                            .position(|w| w[0] == "--dir" && w[1] == home)
                        {
                            args[dir + 1] = REPAIR_HOME.into();
                            args.splice(
                                dir + 2..dir + 2,
                                ["--setenv".into(), "HOME".into(), REPAIR_HOME.into()],
                            );
                        }
                        if lane.target_dir().is_none() {
                            let command = args.len() - command_len;
                            args.splice(
                                command..command,
                                [
                                    "--setenv".into(),
                                    "CARGO_TARGET_DIR".into(),
                                    "/tmp/aida-repair-target".into(),
                                ],
                            );
                        }
                        let command = args.len() - command_len;
                        args.splice(
                            command..command,
                            [
                                "--unshare-net".into(),
                                "--unshare-ipc".into(),
                                "--ro-bind".into(),
                                snapshot.display().to_string(),
                                "/tmp/aida-repair-source".into(),
                                "--chdir".into(),
                                "/tmp/aida-repair-source".into(),
                            ],
                        );
                    }
                    (program, args)
                }
                Err(e) => return refuse(&format!("{e:#}")),
            }
        }
        #[cfg(test)]
        Sandbox::TestUnwrapped => (job_program, args),
    };
    // Host compile admission at job start, not only at lane launch: a cap
    // on concurrent lane compiles, a memory floor, and CARGO_BUILD_JOBS.
    // Held until this job ends. trace:TASK-3911 | ai:claude
    // The fast gate builds nothing, so it takes no compile slot.
    // trace:TASK-3537 | ai:claude
    let mut queued = false;
    let compiles = !fast_gate_job(&job);
    let admission = match crate::lane_admission::admit_lane_job(compiles, stop, |why| {
        if !queued {
            queued = true;
            lane.log(&format!("{id} queued: {why}"));
        }
    }) {
        Ok(Some(admission)) => admission,
        Ok(None) => return refuse("the lane ended while the job was queued"),
        Err(e) => return refuse(&format!("host lane-job admission: {e:#}")),
    };
    if let Some(jobs) = admission.cargo_build_jobs {
        env.insert("CARGO_BUILD_JOBS".into(), jobs.to_string());
    }
    let mut out = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&out_file)
    {
        Ok(f) => f,
        Err(e) => return refuse(&format!("create {}: {e}", out_file.display())),
    };
    // trace:BUG-3112 | ai:codex
    let notice = refresh_seed(lane, seed, "unshare");
    let (program, args, how_wrapped) = match lane.sandbox {
        #[cfg(test)]
        Sandbox::TestUnwrapped if TEST_UNSHARE.with(|path| path.borrow().is_none()) => {
            (program, args, "unwrapped (test fixture)")
        }
        _ => match overlay_wrapped(seed, program, args) {
            Ok(wrapped) => wrapped,
            Err(why) => return refuse(&why),
        },
    };
    let ran_with = format!("{} is {}, run {how_wrapped}", job.argv[0], cargo.display());
    {
        use std::io::Write;
        let seed_note = if notice.is_empty() {
            &seed.note
        } else {
            &notice
        };
        let _ = writeln!(out, "lane job: {seed_note}\nlane job: {ran_with}");
    }
    let err = match out.try_clone() {
        Ok(f) => f,
        Err(e) => return refuse(&format!("open the output: {e}")),
    };
    let mut cmd = lane_command(&program);
    let cwd = match lane.sandbox {
        #[cfg(test)]
        Sandbox::TestUnwrapped if frozen.is_some() => {
            frozen.as_ref().unwrap().0.path().join("source")
        }
        _ => lane.seat.clone(),
    };
    cmd.args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .envs(&env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        if fast_gate_job(&job) {
            crate::vendors::profile::prepare_fast_gate_signals(&mut cmd);
        }
    }
    let timeout = timeout(&job, seed.cold);
    lane.log(&format!(
        "{id} started: {} (timeout {}s; {ran_with})",
        job.argv.join(" "),
        timeout.as_secs()
    ));
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return refuse(&format!("start {}: {e}", job.argv[0])),
    };
    let mut progress = Instant::now();
    let (rc, how) = loop {
        match child.try_wait() {
            // A run killed by a signal has no exit code of its own: it is not
            // a completed run (round-3 finding 6). trace:BUG-2383 | ai:claude
            Ok(Some(status)) => match status.code() {
                Some(code) => break (code, "exited"),
                None => break (STOPPED_RC, "killed by a signal"),
            },
            Ok(None) => {}
            Err(_) => break (STOPPED_RC, "lost"),
        }
        if started.elapsed() >= timeout {
            kill_group(&mut child);
            break (TIMEOUT_RC, "timed out");
        }
        if stop.load(Ordering::Relaxed) {
            kill_group(&mut child);
            break (STOPPED_RC, "stopped at lane end");
        }
        if progress.elapsed() >= Duration::from_secs(15) {
            lane.log(&format!(
                "{id} still running ({}s)",
                started.elapsed().as_secs()
            ));
            progress = Instant::now();
        }
        std::thread::sleep(POLL);
    };
    if how == "exited" {
        match std::fs::File::open(&out_file) {
            Ok(output) => tally.record_exit(&job, output),
            Err(_) => tally.record_exit(&job, std::io::empty()),
        }
    } else {
        tally.incomplete.fetch_add(1, Ordering::Relaxed);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&out_file) {
            let _ = writeln!(f, "\nlane job {how} after {}s", started.elapsed().as_secs());
        }
    }
    // BUG-2781 AC3: the job's end line names its wall time and whether its
    // target overlay went stale, so a slow or killed gate shows its cause.
    // trace:BUG-2781 | ai:claude
    #[allow(unused_mut)]
    let mut overlay_stale = None;
    #[cfg(unix)]
    if let Some(overlay) = &seed.overlay {
        let stale = crate::seat_target_overlay::stale(&overlay.lower);
        overlay_stale = Some(stale.is_some());
        if let Some(reason) = stale {
            use std::io::Write;
            let line = format!(
                "seed: overlay-stale (generation {} {reason})",
                overlay.generation
            );
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&out_file) {
                let _ = writeln!(f, "lane job: {line}");
            }
            lane.log(&line);
        }
    }
    if test {
        let valid = how == "exited"
            && (rc != 0 || std::fs::File::open(&out_file).is_ok_and(executed_tests));
        let tree = &frozen;
        record_test(
            lane,
            id,
            rc,
            tree.as_ref()
                .filter(|_| valid)
                .map(|(_, tree)| tree.as_str()),
        );
    }
    finish(lane, id, rc);
    lane.log(&end_line(
        id,
        how,
        rc,
        started.elapsed().as_secs(),
        overlay_stale,
    ));
    // `cargo check` emits no code, so the lane's first test build is still cold.
    let built = !fast_gate_job(&job)
        && matches!(job.argv.get(1).map(String::as_str), Some("build" | "test"))
        && std::fs::File::open(&out_file)
            .map(|f| cargo_built(std::io::BufReader::new(f)))
            .unwrap_or(false);
    ((how == "exited").then_some(rc), built)
}

/// A lane job's end line: how it ended, its wall time and, for a job on a
/// target overlay, whether that overlay went stale (BUG-2781 AC3).
// trace:BUG-2781 | ai:claude
pub(crate) fn end_line(
    id: &str,
    how: &str,
    rc: i32,
    secs: u64,
    overlay_stale: Option<bool>,
) -> String {
    let target = match overlay_stale {
        Some(true) => "; target overlay-stale",
        Some(false) => "; target overlay fresh",
        None => "",
    };
    format!("{id} {how} rc={rc} after {secs}s{target}")
}

/// Whether a cargo job's output shows its build ran to the end: cargo's
/// `Finished ... target(s) in` line, or a compile error in a crate (the
/// dependency graph below it was built). `--help`, a refusal or a run killed
/// before compiling shows neither, so its lane is still cold.
// trace:BUG-2682 | ai:claude
pub(crate) fn cargo_built(output: impl std::io::BufRead) -> bool {
    output.lines().map_while(|line| line.ok()).any(|line| {
        let line = line.trim_start();
        (line.starts_with("Finished ") && line.contains("target(s) in"))
            || line.starts_with("error: could not compile `")
    })
}

// trace:BUG-3112 | ai:codex
pub(crate) fn refresh_seed(lane: &LaneJobs, seed: &mut SeedNote, unshare: &str) -> String {
    #[cfg(unix)]
    if let Some(overlay) = &seed.overlay {
        if !overlay.lower.is_dir() {
            let name = overlay.generation.clone();
            *seed = seed_lane_target_with(lane, unshare);
            seed.lost.get_or_insert(name);
        }
    }
    if let Some(name) = seed.lost.take() {
        let line = format!("the lane's saved build {name} is gone; {}", seed.note);
        lane.log(&line);
        return line;
    }
    String::new()
}

/// The bubblewrap launch, inside the lane's overlay namespace when the seed
/// set one up (BUG-2383 part 2).
// trace:BUG-2383 | ai:claude
fn overlay_wrapped(
    seed: &SeedNote,
    program: String,
    args: Vec<String>,
) -> std::result::Result<(String, Vec<String>, &'static str), String> {
    #[cfg(unix)]
    if let Some(overlay) = &seed.overlay {
        // trace:BUG-2435 | ai:claude
        let (program, args) =
            crate::seat_target_overlay::wrap_lane_job("unshare", overlay, &program, args)?;
        return Ok((
            program,
            args,
            "inside bubblewrap, on the lane's target overlay",
        ));
    }
    let _ = seed;
    Ok((program, args, "inside bubblewrap"))
}

/// Stop the job's whole process group: SIGTERM, then SIGKILL.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        let note = crate::signal_log::note(-pgid, "lane-job");
        // SAFETY: signalling the job's own process group (process_group(0)).
        unsafe { libc::kill(-pgid, libc::SIGTERM) };
        note.sent(libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // SAFETY: as above.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        note.sent(libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---- seat side ------------------------------------------------------------

/// A lease id: the same shape as a job id, so it is one path component.
fn valid_lease_id(id: &str) -> bool {
    valid_id(id)
}

/// The fields of a lease the seat side reads; everything else is ignored.
#[derive(Debug, serde::Deserialize)]
struct LeaseView {
    worktree_path: PathBuf,
    #[serde(default)]
    lane_jobs: Option<RunnerRecord>,
}

/// Whether `record` names a live runner: its pid is running and has the
/// recorded start identity. Host side only (reap and diagnostics): a seat
/// tool shell has its own PID namespace and checks [`seat_runner_alive`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn runner_alive(record: &RunnerRecord) -> bool {
    crate::process_probe::process_start_identity(record.runner_pid).as_deref()
        == Some(record.runner_started_at.as_str())
}

/// Read `<main>/.aida/sessions/<id>.toml` refusing a symlink at any
/// component below `main`.
fn read_lease_nofollow(main: &Path, lease_id: &str) -> Result<String> {
    let mut path = main.to_path_buf();
    let file = format!("{lease_id}.toml");
    for part in [".aida", "sessions", file.as_str()] {
        path.push(part);
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("{} is missing", path.display()))?;
        if meta.file_type().is_symlink() {
            anyhow::bail!("{} is a symlink", path.display());
        }
    }
    #[cfg(unix)]
    let body = {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        let mut body = String::new();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.read_to_string(&mut body)
            .with_context(|| format!("read {}", path.display()))?;
        body
    };
    #[cfg(not(unix))]
    let body =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(body)
}

/// Resolve this seat's inbox and results directories from its lease:
/// `lease_id` is the one selector (`AIDA_SESSION_ID`), scoped by
/// `project_root` (`AIDA_PROJECT_ROOT`, else the git root of `cwd`); `cwd` is
/// the caller's directory. The project root may be the seat itself (a Codex
/// child's) or the main checkout; the lease is read from the main checkout
/// either way.
// trace:BUG-2383 | ai:claude
pub(crate) fn resolve_seat_dirs(
    project_root: Option<&Path>,
    lease_id: Option<&str>,
    cwd: &Path,
    alive: impl Fn(&RunnerRecord, &Path) -> bool,
) -> Result<(PathBuf, PathBuf)> {
    let lease_id = lease_id
        .filter(|id| valid_lease_id(id))
        .context("AIDA_SESSION_ID is not a lease id")?;
    let root = match project_root {
        Some(root) if root.is_absolute() => root.to_path_buf(),
        Some(_) => anyhow::bail!("AIDA_PROJECT_ROOT is not an absolute path"),
        None => crate::find_project_root_from(cwd)?,
    };
    let main = crate::main_worktree_root_from(&root);
    let lease: LeaseView = toml::from_str(&read_lease_nofollow(&main, lease_id)?)
        .with_context(|| format!("lease {lease_id} does not parse"))?;
    let worktree = std::fs::canonicalize(&lease.worktree_path)
        .with_context(|| format!("lease {lease_id}'s worktree does not resolve"))?;
    let here = std::fs::canonicalize(cwd).context("the current directory does not resolve")?;
    if !here.starts_with(&worktree) {
        anyhow::bail!(
            "the current directory {} is not inside lease {lease_id}'s worktree",
            here.display()
        );
    }
    let record = lease
        .lane_jobs
        .with_context(|| format!("lease {lease_id} names no lane job runner"))?;
    if record.protocol != PROTOCOL {
        anyhow::bail!(
            "lease {lease_id}'s runner speaks protocol {}, this aida speaks {PROTOCOL}",
            record.protocol
        );
    }
    let results = results_dir(&main, lease_id);
    if !alive(&record, &results) {
        anyhow::bail!(
            "lease {lease_id}'s lane job runner has no fresh heartbeat (it stopped, or never \
             started)"
        );
    }
    Ok((worktree.join(INBOX_RELATIVE), results))
}

/// This seat's inbox and results directories, resolved through its lease
/// ([`resolve_seat_dirs`]), or an error that says the lane has no runner.
// trace:STORY-3665 | ai:codex
pub(crate) fn seat_dirs(cargo_job: Option<&JobRequest>) -> Result<(PathBuf, PathBuf)> {
    let root = std::env::var_os("AIDA_PROJECT_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let lease = std::env::var("AIDA_SESSION_ID").ok();
    let cwd = std::env::current_dir().context("no current directory")?;
    resolve_seat_dirs(root.as_deref(), lease.as_deref(), &cwd, seat_runner_alive).map_err(|why| {
        let guidance = match (cargo_job, cwd.to_str()) {
            (Some(job), Some(path)) if !crate::autopilot::current_headless() => {
                let path = crate::session_end::shell_single_quote(path);
                let mut manual = String::new();
                let env = job
                    .env
                    .iter()
                    .filter(|(name, _)| name.as_str() != "AIDA_CARGO_TIMEOUT")
                    .filter_map(|(name, value)| {
                        if value.chars().any(char::is_control) {
                            manual.push_str(&format!("\nSet {name} by hand."));
                            return None;
                        }
                        let quoted = crate::session_end::shell_single_quote(value);
                        Some(format!("{name}={quoted} "))
                    })
                    .collect::<String>();
                let argv = crate::session_end::shell_join_display(&job.argv);
                format!(" Ask the operator to run `cd {path} && {env}{argv}` in a normal terminal, one build at a time, and share the result.{manual}")
            }
            _ => String::new(),
        };
        anyhow::anyhow!(
            "this session has no lane job runner ({why:#}). Only a headless implementer \
             launched by `aida queue work <SPEC> --no-human` has one. Report the work as \
             untested (untested=true).{guidance}"
        )
    })
}

/// A new job id: time-ordered, unique across sandboxed clients that share a
/// PID and counter.
pub(crate) fn new_id() -> String {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    build_id(
        chrono::Utc::now(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        &random_part(),
    )
}

/// 12 random hexadecimal characters. trace:TASK-3710 | ai:claude
fn random_part() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// The id from its parts, time first so ids sort by time. With the largest
/// PID and counter it is 54 bytes, inside [`valid_id`]'s 64.
// trace:TASK-3710 | ai:claude
fn build_id(now: chrono::DateTime<chrono::Utc>, pid: u32, seq: u32, random: &str) -> String {
    format!("j{}-{pid}-{seq}-{random}", now.format("%Y%m%dT%H%M%S%3f"))
}

/// Submit `job` to `inbox` as `id`.
pub(crate) fn submit(inbox: &Path, id: &str, job: &JobRequest) -> Result<()> {
    std::fs::create_dir_all(inbox).with_context(|| format!("create {}", inbox.display()))?;
    let tmp = inbox.join(format!(".{id}.job.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(job)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    // A hard link never replaces a job already in the inbox. trace:TASK-3710 | ai:claude
    let linked = std::fs::hard_link(&tmp, inbox.join(format!("{id}.job")));
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::bail!("a job with id {id} is already in the inbox; it was not replaced")
        }
        other => other.with_context(|| format!("submit job {id}")),
    }
}

/// What a bounded wait for a job found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Waited {
    /// The job ended with this exit code.
    Done(i32),
    /// Still running (or not yet taken: `taken` is false) when the wait ended.
    Running { taken: bool },
    /// No job with this id was ever submitted in this lane.
    // trace:TASK-4370 | ai:claude
    Unknown,
}

/// Wait at most `wait` for job `id`, calling `progress(elapsed)` about every
/// `every`.
pub(crate) fn wait_for(
    inbox: &Path,
    results: &Path,
    id: &str,
    wait: Duration,
    every: Duration,
    mut progress: impl FnMut(Duration, bool),
) -> Waited {
    let started = Instant::now();
    let mut reported = started;
    loop {
        if let Some(rc) = read_rc(results, id) {
            return Waited::Done(rc);
        }
        let taken = absent(&inbox.join(format!("{id}.job")));
        // The inbox is read BEFORE the record: the runner writes the record
        // first and removes the job second. trace:TASK-4370 | ai:claude
        if taken
            && absent(&taken_path(results, id))
            && absent(&out_path(results, id))
            && results.join(RECORDS_TAKEN).exists()
        {
            return read_rc(results, id).map_or(Waited::Unknown, Waited::Done);
        }
        if started.elapsed() >= wait {
            return Waited::Running { taken };
        }
        if reported.elapsed() >= every {
            reported = Instant::now();
            progress(started.elapsed(), taken);
        }
        std::thread::sleep(Duration::from_millis(500).min(wait.saturating_sub(started.elapsed())));
    }
}

/// The last `n` lines of `text`.
pub(crate) fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

// trace:STORY-2640 | ai:codex
pub(crate) fn fast_gate_job(job: &JobRequest) -> bool {
    job.argv == ["make", "check-ci-fast"]
        || (job.argv.len() == 3 && job.argv[0] == "/bin/sh" && job.argv[1] == "-c")
}

/// Host-created id and host-only result, never a receipt supplied by the seat.
// trace:STORY-2640 | ai:codex
pub(crate) fn run_fast_gate(
    main: &Path,
    seat: &Path,
    lease: &str,
    command: String,
) -> Result<Option<(i32, String)>> {
    if crate::session::bwrap_availability() != crate::session::BwrapAvailability::Ok {
        return Ok(None);
    }
    let mut lane = LaneJobs::for_lease(main, seat, lease);
    // The host gate requires its own sandbox even when the vendor's outer wrap is off.
    lane.sandbox = Sandbox::BwrapDefaultOn;
    lane.prepare()?;
    check_fast_gate_results(&lane)?;
    let id = format!("fast-{}", uuid::Uuid::new_v4());
    let job = JobRequest {
        argv: vec!["/bin/sh".into(), "-c".into(), command],
        env: BTreeMap::new(),
    };
    run_seeded_host_job(&lane, &id, job, None, timeout_for);
    let rc = read_rc(&lane.results, &id).context("host fast gate produced no result")?;
    let output = fast_gate_output_tail(&out_path(&lane.results, &id))?;
    Ok(Some((rc, output)))
}

// trace:TASK-3804 | ai:claude
const REPAIR_HOME: &str = "/tmp/aida-repair-home";

/// Compile-check a host-staged conflict repair on a read-only snapshot of its
/// exact merged tree. The command comes only from trusted project policy
/// (`[validation].repair_check`); a project without one refuses rather than
/// guessing a build. Returns the command that ran, for the repair journal.
// trace:TASK-3804 | ai:codex
pub(crate) fn check_repair_tree(
    main: &Path,
    seat: &Path,
    lease: &str,
    snapshot: &Path,
) -> (Vec<String>, Result<()>) {
    let command = match crate::project_checks::load(main).and_then(|checks| {
        checks.repair_check.context(
            "no trusted [validation].repair_check command is configured on the default branch; \
             conflict repair publication refused (nothing committed or published)",
        )
    }) {
        Ok(command) => command,
        Err(error) => return (Vec::new(), Err(error)),
    };
    let result = (|| {
        anyhow::ensure!(
            crate::session::bwrap_availability() == crate::session::BwrapAvailability::Ok,
            "the repair compile check needs a working bubblewrap sandbox; nothing committed or \
             published"
        );
        let mut lane = LaneJobs::for_lease(main, seat, lease);
        lane.sandbox = Sandbox::BwrapDefaultOn;
        check_repair_tree_on(&lane, &command, snapshot)
    })();
    (vec![command], result)
}

// trace:TASK-3804 | ai:claude
#[derive(Debug)]
pub(crate) struct RepairCompileFailure;

impl std::fmt::Display for RepairCompileFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("repair compile check failed")
    }
}
impl std::error::Error for RepairCompileFailure {}

fn check_repair_tree_on(lane: &LaneJobs, command: &str, snapshot: &Path) -> Result<()> {
    check_repair_tree_timed(lane, command, snapshot, timeout_for)
}

fn check_repair_tree_timed(
    lane: &LaneJobs,
    command: &str,
    snapshot: &Path,
    timeout: impl FnOnce(&JobRequest, bool) -> Duration,
) -> Result<()> {
    lane.prepare()?;
    check_fast_gate_results(lane)?;
    let id = format!("fast-{}", uuid::Uuid::new_v4());
    // A wrapper can exit before entering the sandbox. Require the trusted shell's
    // completion record as well as the runner's observed exit. trace:BUG-2756 | ai:codex
    let script =
        format!("(\n{command}\n)\nrc=$?\nprintf '\\n{id} exit %s\\n' \"$rc\"\nexit \"$rc\"");
    let job = JobRequest {
        argv: vec!["/bin/sh".into(), "-c".into(), script],
        env: BTreeMap::new(),
    };
    let exited = run_seeded_host_job(lane, &id, job, Some(snapshot), timeout);
    let rc = read_rc(&lane.results, &id).context("repair compile check produced no result")?;
    let output = fast_gate_output_tail(&out_path(&lane.results, &id))?;
    // Shell launch failures and signal statuses refuse.
    let receipt = format!("{id} exit {rc}");
    anyhow::ensure!(
        exited == Some(rc) && output.lines().any(|line| line == receipt) && rc < 126,
        "repair compile check did not complete (status {rc}):\n{output}"
    );
    if rc != 0 {
        return Err(anyhow::Error::new(RepairCompileFailure).context(format!(
            "repair compile check `{command}` failed (exit {rc}):\n{output}"
        )));
    }
    Ok(())
}

// Read bounded trailing bytes: diagnostics may contain arbitrary tool output.
// trace:STORY-2640 | ai:codex
fn fast_gate_output_tail(path: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(1024 * 1024);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024).read_to_end(&mut bytes)?;
    Ok(tail(&String::from_utf8_lossy(&bytes), 100))
}

// Share the same target selection and overlay transport as cargo lane jobs.
// trace:STORY-2640 | ai:codex
fn run_seeded_host_job(
    lane: &LaneJobs,
    id: &str,
    job: JobRequest,
    repair_snapshot: Option<&Path>,
    timeout: impl FnOnce(&JobRequest, bool) -> Duration,
) -> Option<i32> {
    let mut seed = seed_lane_target(lane);
    run_one_authorized(
        lane,
        id,
        Ok(job),
        &AtomicBool::new(false),
        &Tally::default(),
        &mut seed,
        timeout,
        true,
        repair_snapshot,
    )
    .0
}

// trace:BUG-3112 | ai:codex
#[cfg(test)]
pub(crate) fn run_inbox_job(lane: &LaneJobs) {
    let inbox = inbox::InboxDir::open(lane).unwrap();
    let (id, job) = next_job(lane, &inbox, &mut HashSet::new()).unwrap();
    run_seeded_host_job(lane, &id, job.unwrap(), None, timeout_for);
}

#[cfg(test)]
fn run_seeded_fast_gate(lane: &LaneJobs, id: &str, job: JobRequest) {
    run_seeded_host_job(lane, id, job, None, timeout_for);
}

// trace:STORY-2640 | ai:codex
#[cfg(test)]
#[test]
fn fast_gate_sccache_command_keeps_home_in_bwrap_options() {
    let seat = Path::new("/seat");
    let env = BTreeMap::from([
        ("SCCACHE_DIR".into(), "/cache".into()),
        ("SCCACHE_SERVER_UDS".into(), "/cache/socket".into()),
    ]);
    let (program, command_args) = cargo_with_cache_lifecycle(
        Path::new("/usr/bin/make"),
        vec!["check-ci-fast".into()],
        &env,
    );
    assert_eq!(program, "/bin/sh");
    let command_len = 1 + command_args.len();
    let mut command = vec![program.clone()];
    command.extend(command_args.clone());
    let wrapped = crate::session::lane_job_bwrap_argv(seat, &[], &[], &program, command_args);
    let flags = fast_gate_namespaces(wrapped, seat, command_len);
    let boundary = flags.len() - command_len;
    assert_eq!(&flags[boundary..], command.as_slice());
    assert_eq!(flags[boundary - 2], "--dir");
    assert_eq!(
        flags[boundary - 1],
        fast_gate_home(seat).display().to_string()
    );
}

// trace:STORY-2640 | ai:codex
fn fast_gate_home(seat: &Path) -> PathBuf {
    seat.join(INBOX_RELATIVE).join("fast-gate-home")
}

fn fast_gate_namespaces(mut args: Vec<String>, seat: &Path, command_len: usize) -> Vec<String> {
    // Count the complete wrapped command, including the sccache shell. Create
    // HOME after mounts, inside bubblewrap, so seat symlinks cannot induce a
    // host-side mkdir outside the write boundary.
    let command = args.len() - command_len;
    args.splice(
        command..command,
        ["--dir".into(), fast_gate_home(seat).display().to_string()],
    );
    // Shared cargo-slot tickets contain host PIDs; retain their identity so
    // the wrapper cannot mistake other lanes for dead waiters.
    // trace:STORY-2640 | ai:codex
    args.splice(0..0, ["--unshare-net", "--unshare-ipc"].map(String::from));
    args
}

// A missing or overbroad lane binding must never make its own result writable.
// trace:STORY-2640 | ai:codex
fn check_fast_gate_results(lane: &LaneJobs) -> Result<()> {
    let results = lane.results.canonicalize()?;
    let mut writable = lane.sandbox_rw_paths(&lane.job_env(&JobRequest {
        argv: vec!["make".into(), "check-ci-fast".into()],
        env: BTreeMap::new(),
    }));
    writable.push(lane.seat.clone());
    for path in writable {
        if let Ok(path) = path.canonicalize() {
            anyhow::ensure!(
                !results.starts_with(path),
                "fast gate results overlap a writable job path"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/bug_2383_lane_job_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/bug_2434_lane_os_wrap_tests.rs"]
mod bug_2434_tests;

// trace:TASK-3710 | ai:claude
#[cfg(test)]
mod task_3710_job_id_tests {
    use super::*;
    use chrono::TimeZone;

    fn at(ms: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.timestamp_millis_opt(ms).unwrap()
    }

    #[test]
    fn task_3710_same_time_pid_and_counter_give_different_ids() {
        let now = chrono::Utc::now();
        let ids: Vec<_> = (0..2)
            .map(|_| build_id(now, 2, 0, &random_part()))
            .collect();
        assert_ne!(ids[0], ids[1]);
        assert_ne!(new_id(), new_id());
    }

    #[test]
    fn task_3710_longest_id_passes_the_runner_check() {
        let id = build_id(at(253_402_300_799_999), u32::MAX, u32::MAX, "ffffffffffff");
        assert_eq!(id.len(), 54, "{id}");
        assert!(valid_id(&id), "{id}");
        assert!(valid_id(&new_id()));
    }

    #[test]
    fn task_3710_ids_sort_by_time() {
        let early = build_id(at(1_000), u32::MAX, u32::MAX, "ffffffffffff");
        let late = build_id(at(1_001), 2, 0, "000000000000");
        assert!(early < late, "{early} {late}");
    }

    #[test]
    fn task_3710_a_second_submit_with_the_same_id_never_replaces_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let job = |cmd: &str| JobRequest {
            argv: vec!["cargo".into(), cmd.into()],
            env: BTreeMap::new(),
        };
        submit(dir.path(), "j-same", &job("test")).unwrap();
        let path = dir.path().join("j-same.job");
        let first = std::fs::read(&path).unwrap();
        let err = submit(dir.path(), "j-same", &job("check")).unwrap_err();
        assert!(
            format!("{err:#}").contains("already in the inbox"),
            "{err:#}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), first);
        assert!(!dir.path().join(".j-same.job.tmp").exists());
    }
}

#[cfg(unix)]
#[cfg(test)]
mod fast_gate_job_tests {
    use super::*;

    // Runs the actual committed main target through the production sandbox,
    // with host-only results and the production artifact seed, without warmup.
    // trace:STORY-2640 | ai:codex
    #[test]
    #[ignore = "requires bubblewrap and the real fast-tier tools; run explicitly"]
    fn fast_gate_real_main_target_passes_in_sandbox() {
        real_target_passes_in_sandbox(false);
    }

    // Validate a native seat's uncommitted handoff without changing its Git metadata.
    // trace:STORY-2640 | ai:codex
    #[test]
    #[ignore = "requires bubblewrap and the real fast-tier tools; run explicitly"]
    fn fast_gate_lane_snapshot_passes_in_sandbox() {
        real_target_passes_in_sandbox(true);
    }

    fn real_target_passes_in_sandbox(lane_snapshot: bool) {
        assert_eq!(
            crate::session::bwrap_availability(),
            crate::session::BwrapAvailability::Ok
        );
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        // Native conformance fixtures deliberately reject /tmp and /dev/shm
        // as durable output roots. Model a real lane under its workspace.
        let fixtures = source.join(".aida/fast-gate-validation");
        std::fs::create_dir_all(&fixtures).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("main-")
            .tempdir_in(fixtures)
            .unwrap();
        let seat = tmp.path().join("seat");
        let git = |args: &[&std::ffi::OsStr]| {
            let out = crate::test_git::git_command().args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let head = git(&[
            "-C".as_ref(),
            source.as_os_str(),
            "rev-parse".as_ref(),
            if lane_snapshot { "HEAD" } else { "origin/main" }.as_ref(),
        ]);
        git(&[
            "clone".as_ref(),
            "--local".as_ref(),
            "--no-hardlinks".as_ref(),
            "--no-checkout".as_ref(),
            source.as_os_str(),
            seat.as_os_str(),
        ]);
        git(&[
            "-C".as_ref(),
            seat.as_os_str(),
            "checkout".as_ref(),
            "--detach".as_ref(),
            head.as_ref(),
        ]);
        if lane_snapshot {
            let patch = crate::test_git::git_command()
                .arg("-C")
                .arg(source)
                .args(["diff", "HEAD", "--binary"])
                .output()
                .unwrap();
            assert!(patch.status.success());
            let patch_path = tmp.path().join("handoff.patch");
            std::fs::write(&patch_path, patch.stdout).unwrap();
            git(&[
                "-C".as_ref(),
                seat.as_os_str(),
                "apply".as_ref(),
                "--index".as_ref(),
                patch_path.as_os_str(),
            ]);
            git(&[
                "-C".as_ref(),
                seat.as_os_str(),
                "-c".as_ref(),
                "user.name=Fast gate fixture".as_ref(),
                "-c".as_ref(),
                "user.email=fixture@example.invalid".as_ref(),
                "-c".as_ref(),
                "core.hooksPath=/dev/null".as_ref(),
                "commit".as_ref(),
                "--allow-empty".as_ref(),
                "-m".as_ref(),
                "native handoff snapshot".as_ref(),
            ]);
            eprintln!("real gate uses a temporary committed lane snapshot of {head}");
        }
        // Reuse the test job's seeded target, already writable in its sandbox.
        // The primary target is read-only here; attempting to reflink it needs
        // a writable Cargo lock and silently produced cold validation before.
        // Derive the target from the running image without ambient env reads.
        // trace:BUG-2539 | ai:codex
        let executable = crate::test_exec::current_test_runner();
        let profile = crate::test_exec::test_profile_dir(&executable).unwrap();
        assert_eq!(profile.file_name().unwrap(), "agent");
        let target = profile.parent().unwrap();
        assert!(
            crate::seat_target_overlay::generation_id(target, "agent").is_some(),
            "test target must be warm"
        );
        eprintln!("real-main warm test target: {}", target.display());
        let mut lane = LaneJobs::for_lease(&tmp.path().join("host"), &seat, "real-main");
        // Preserve the production cache wrapper while replacing only its target.
        // trace:STORY-2640 | ai:codex
        lane.build_env.retain(|(key, _)| key != "CARGO_TARGET_DIR");
        lane.build_env
            .push(("CARGO_TARGET_DIR".into(), target.display().to_string()));
        lane.sandbox = Sandbox::BwrapDefaultOn;
        lane.prepare().unwrap();
        check_fast_gate_results(&lane).unwrap();
        let started = Instant::now();
        run_seeded_fast_gate(
            &lane,
            "real-main",
            JobRequest {
                argv: vec!["make".into(), "check-ci-fast".into()],
                env: BTreeMap::new(),
            },
        );
        let rc = read_rc(&lane.results, "real-main").expect("host result");
        let output = fast_gate_output_tail(&out_path(&lane.results, "real-main")).unwrap();
        let (marker, _) = crate::lane_fast_gate::gate_result(Some((rc, output.clone())));
        eprintln!(
            "real sandbox fast_gate={marker} head={head} rc={rc} elapsed={:?}\n{output}",
            started.elapsed()
        );
        assert_eq!(rc, 0, "{output}");
    }

    // trace:STORY-2640 | ai:codex
    #[test]
    fn fast_gate_output_keeps_trailing_failure_and_invalid_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out");
        let mut output = vec![b'x'; 2 * 1024 * 1024];
        output.extend_from_slice(b"\ninvalid: \xff\nFAILED source-ratchet\n");
        std::fs::write(&path, output).unwrap();
        let tail = fast_gate_output_tail(&path).unwrap();
        assert!(tail.contains("FAILED source-ratchet"));
        assert!(tail.contains('\u{fffd}'));
        assert!(tail.len() <= 1024 * 1024 + 3);
    }

    // Exercise production dispatch and seed selection without a toolchain build.
    // trace:STORY-2640 | ai:codex
    #[test]
    fn fast_gate_dispatch_receives_lane_target_seed() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let seat = tmp.path().join("seat");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&seat).unwrap();
        let target = tmp.path().join("target/worktrees/seed");
        std::fs::create_dir_all(target.join("agent")).unwrap();
        std::fs::write(target.join("agent/fixture"), "warm artifact").unwrap();
        crate::test_exec::write_executable(&bin.join("make"), "#!/bin/sh\ntest -f \"$CARGO_TARGET_DIR/agent/fixture\" || exit 1\ntest \"$(umask)\" = 0022 || exit 2\necho gate-executed\n");
        let lane = LaneJobs {
            inbox: seat.join(INBOX_RELATIVE),
            seat,
            results: tmp.path().join("host-results"),
            lease_id: "seed".into(),
            build_env: vec![("CARGO_TARGET_DIR".into(), target.display().to_string())],
            host_env: vec![("PATH".into(), bin.display().to_string())],
            program: "cargo".into(),
            sandbox: Sandbox::TestUnwrapped,
        };
        lane.prepare().unwrap();
        // trace:BUG-2754 | ai:codex — submit as a seat with ambient Cargo options.
        let job = crate::lane_cmd::job_from(vec!["make".into(), "check-ci-fast".into()], |_| {
            Some("1".into())
        });
        run_one(
            &lane,
            "seeded",
            Ok(job),
            &AtomicBool::new(false),
            &Tally::default(),
            &mut seed_lane_target(&lane),
        );
        assert_eq!(read_rc(&lane.results, "seeded"), Some(0));
        let out = std::fs::read_to_string(out_path(&lane.results, "seeded")).unwrap();
        assert!(out.contains("gate-executed"), "{out}");
        assert!(out.contains("seed: warm"), "{out}");
        assert!(!out.contains("no target seed"));
    }

    /// A gate job started while the launcher holds these back still ends on them.
    // trace:TASK-HOME-2155 | ai:claude
    #[test]
    fn task_2155_fast_gate_job_ends_on_blocked_signals() {
        for (signal, name) in [(libc::SIGTERM, "TERM"), (libc::SIGHUP, "HUP")] {
            fast_gate_job_ends_on(signal, name);
        }
    }

    fn fast_gate_job_ends_on(signal: i32, name: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let seat = tmp.path().join("seat");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&seat).unwrap();
        crate::test_exec::write_executable(
            &bin.join("make"),
            &format!("#!/bin/sh\necho started\nkill -{name} $$\necho survived\n"),
        );
        let lane = LaneJobs {
            inbox: seat.join(INBOX_RELATIVE),
            seat,
            results: tmp.path().join("host-results"),
            lease_id: "sigterm".into(),
            build_env: Vec::new(),
            host_env: vec![("PATH".into(), bin.display().to_string())],
            program: "cargo".into(),
            sandbox: Sandbox::TestUnwrapped,
        };
        lane.prepare().unwrap();
        let job = JobRequest {
            argv: vec!["make".into(), "check-ci-fast".into()],
            env: BTreeMap::new(),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // SAFETY: changes only the mask of this thread, which then ends.
                unsafe {
                    let mut mask = std::mem::zeroed();
                    libc::sigemptyset(&mut mask);
                    libc::sigaddset(&mut mask, signal);
                    let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
                    assert_eq!(rc, 0);
                }
                run_seeded_fast_gate(&lane, "sigterm", job);
            });
        });
        let out = std::fs::read_to_string(out_path(&lane.results, "sigterm")).unwrap();
        assert!(out.contains("started"), "{out}");
        assert!(!out.contains("survived"), "{out}");
        assert_eq!(read_rc(&lane.results, "sigterm"), Some(STOPPED_RC), "{out}");
    }

    // The unwrapped fixture is test-only. Production run_fast_gate always
    // selects BwrapDefaultOn before calling the same execution engine.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-563.acb1c30b | ai:codex
    #[test]
    fn fast_gate_timeout_writes_host_result_and_retains_untested() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let seat = tmp.path().join("seat");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&seat).unwrap();
        crate::test_exec::write_executable(
            &bin.join("make"),
            "#!/bin/sh\necho fast-gate-started\nwhile :; do :; done\n",
        );
        let lane = LaneJobs {
            inbox: seat.join(INBOX_RELATIVE),
            seat,
            results: tmp.path().join("host-results"),
            lease_id: "timeout".into(),
            build_env: Vec::new(),
            host_env: vec![
                ("PATH".into(), bin.display().to_string()),
                ("GH_TOKEN".into(), "must-be-dropped".into()),
                ("HOME".into(), "/host/home".into()),
                ("CARGO_HOME".into(), "/tools/cargo".into()),
            ],
            program: "cargo".into(),
            sandbox: Sandbox::TestUnwrapped,
        };
        lane.prepare().unwrap();
        check_fast_gate_results(&lane).unwrap();
        let mut unsafe_lane = lane.clone();
        unsafe_lane.results = unsafe_lane.seat.join("host-results");
        std::fs::create_dir_all(&unsafe_lane.results).unwrap();
        assert!(check_fast_gate_results(&unsafe_lane).is_err());
        let flags = fast_gate_namespaces(
            crate::session::lane_job_bwrap_argv(
                &lane.seat,
                &[],
                &[],
                "make",
                vec!["check-ci-fast".into()],
            ),
            &lane.seat,
            2,
        );
        for flag in ["--unshare-net", "--unshare-ipc"] {
            assert!(flags.iter().any(|arg| arg == flag));
        }
        assert!(!flags.iter().any(|arg| arg == "--unshare-pid"));
        let job = JobRequest {
            argv: vec!["make".into(), "check-ci-fast".into()],
            env: BTreeMap::new(),
        };
        assert!(!lane.job_env(&job).contains_key("GH_TOKEN"));
        assert_eq!(
            lane.job_env(&job)["HOME"],
            fast_gate_home(&lane.seat).display().to_string()
        );
        assert_eq!(lane.job_env(&job)["TMPDIR"], "/tmp");
        assert_eq!(lane.job_env(&job)["CARGO_HOME"], "/tools/cargo");
        assert_eq!(lane.job_env(&job)["RUSTUP_HOME"], "/host/home/.rustup");
        assert!(flags
            .windows(2)
            .any(|pair| pair[0] == "--dir" && pair[1] == lane.job_env(&job)["HOME"]));
        let tally = Tally::default();
        let start = Instant::now();
        run_one_timed(
            &lane,
            "host-gate",
            Ok(job),
            &AtomicBool::new(false),
            &tally,
            &mut SeedNote::new(None, "fixture".into(), false),
            |_, _| Duration::from_millis(50),
        );
        assert_eq!(read_rc(&lane.results, "host-gate"), Some(TIMEOUT_RC));
        let output = std::fs::read_to_string(out_path(&lane.results, "host-gate")).unwrap();
        assert!(output.contains("fast-gate-started"), "{output}");
        assert!(output.contains("timed out"), "{output}");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(tally.untested());
        let (marker, diagnostic) = crate::lane_fast_gate::gate_result(Some((
            read_rc(&lane.results, "host-gate").unwrap(),
            output,
        )));
        // trace:STORY-2640 | ai:codex — timeout is infrastructure, not source failure.
        assert_eq!(marker, "skipped(timeout)");
        crate::lane_fast_gate::begin(tmp.path(), "lane").unwrap();
        crate::lane_fast_gate::native_rounds(
            tmp.path(),
            "lane",
            || Ok(Some(("head".into(), marker.clone(), diagnostic.clone()))),
            |_| panic!("a timeout must not consume a source repair"),
        )
        .unwrap();
        assert_eq!(
            crate::lane_fast_gate::marker(tmp.path(), "lane"),
            "skipped(timeout)"
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "tests/lane_host/cache_probe.rs"]
mod doctor_cache_probe_tests;

// trace:BUG-2512 | ai:codex
#[cfg(test)]
mod bug_2512_tests {
    use super::*;

    #[test]
    fn bug_2512_python_fast_check_runs_without_makefile_and_seat_shell_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let seat = tmp.path().join("python-seat");
        std::fs::create_dir_all(&seat).unwrap();
        std::fs::write(seat.join("test_example.py"),
            "import unittest\nclass Example(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(2 + 2, 4)\n").unwrap();
        let lane = LaneJobs {
            inbox: seat.join(INBOX_RELATIVE),
            seat,
            results: tmp.path().join("host-results"),
            lease_id: "python".into(),
            build_env: Vec::new(),
            host_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            program: "cargo".into(),
            sandbox: Sandbox::TestUnwrapped,
        };
        lane.prepare().unwrap();
        let job = JobRequest {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "python3 -m unittest discover".into(),
            ],
            env: BTreeMap::new(),
        };
        assert!(
            validate(&job).is_err(),
            "seat shell submissions must remain refused"
        );
        run_seeded_fast_gate(&lane, "python-pass", job.clone());
        let output = fast_gate_output_tail(&out_path(&lane.results, "python-pass")).unwrap();
        assert_eq!(read_rc(&lane.results, "python-pass"), Some(0), "{output}");
        assert!(output.contains("Ran 1 test"), "{output}");
        std::fs::write(lane.seat.join("test_example.py"),
            "import unittest\nclass Example(unittest.TestCase):\n    def test_bad(self):\n        self.fail('expected regression failure')\n").unwrap();
        run_seeded_fast_gate(&lane, "python-fail", job);
        let output = fast_gate_output_tail(&out_path(&lane.results, "python-fail")).unwrap();
        assert_eq!(read_rc(&lane.results, "python-fail"), Some(1), "{output}");
        assert!(output.contains("expected regression failure"), "{output}");
        assert!(!lane.seat.join("Makefile").exists());
        assert!(!lane.seat.join("Cargo.toml").exists());
    }
}

// The production repair runner, reached with a snapshot: real Cargo on a
// two-crate workspace, plus positive and negative controls for the read-only
// source, the read-only seat, the private network/IPC namespaces, the
// relocated HOME and the target fallback.
// trace:TASK-3804 | ai:claude
#[cfg(unix)]
#[cfg(test)]
mod repair_check_tests {
    use super::*;

    const CHECK: &str = "cargo check --workspace --locked --offline";

    // Skip only where bubblewrap cannot run; CI's live-bwrap run sets
    // AIDA_REQUIRE_BWRAP_LIVE, which turns a skip into a failure.
    fn bwrap_or_skip() -> bool {
        match crate::session::bwrap_availability() {
            crate::session::BwrapAvailability::Ok => true,
            other => {
                assert!(
                    aida_core::exec_context::Environment::capture()
                        .get("AIDA_REQUIRE_BWRAP_LIVE")
                        .is_none(),
                    "AIDA_REQUIRE_BWRAP_LIVE=1 but bubblewrap cannot run here: {other:?}"
                );
                eprintln!("SKIP: the repair sandbox needs bubblewrap: {other:?}");
                false
            }
        }
    }

    struct Fixture {
        tmp: tempfile::TempDir,
        snapshot: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            // Bubblewrap replaces /tmp, so model the seat under the workspace.
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
            let fixtures = source.join(".aida/fast-gate-validation");
            std::fs::create_dir_all(&fixtures).unwrap();
            let tmp = tempfile::Builder::new()
                .prefix("repair-")
                .tempdir_in(fixtures)
                .unwrap();
            // A production seat is its own repository: the sandbox binds its root.
            let seat = tmp.path().join("seat");
            std::fs::create_dir_all(&seat).unwrap();
            let init = crate::test_git::git_command()
                .args(["init", "-q"])
                .arg(&seat)
                .output()
                .unwrap();
            assert!(init.status.success());
            let snapshot = tmp.path().join("snapshot");
            let write = |path: &str, body: &str| {
                let path = snapshot.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            };
            write(
                "Cargo.toml",
                "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n",
            );
            write(
                "Cargo.lock",
                "# This file is automatically @generated by Cargo.\n\
                 # It is not intended for manual editing.\nversion = 3\n\n\
                 [[package]]\nname = \"alpha\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"beta\"\nversion = \"0.1.0\"\n",
            );
            for name in ["alpha", "beta"] {
                write(
                    &format!("{name}/Cargo.toml"),
                    &format!(
                        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                    ),
                );
                write(
                    &format!("{name}/src/lib.rs"),
                    "pub fn value() -> u32 { 1 }\n",
                );
            }
            Self { tmp, snapshot }
        }

        fn seat(&self) -> PathBuf {
            self.tmp.path().join("seat")
        }

        fn lane(&self, own_target: bool) -> LaneJobs {
            let seat = self.seat();
            LaneJobs {
                inbox: seat.join(INBOX_RELATIVE),
                seat,
                results: self.tmp.path().join("host-results"),
                lease_id: "repair-check".into(),
                build_env: if own_target {
                    vec![(
                        "CARGO_TARGET_DIR".into(),
                        self.tmp.path().join("target").display().to_string(),
                    )]
                } else {
                    Vec::new()
                },
                host_env: {
                    // Only what a toolchain run needs, through the captured environment.
                    let env = aida_core::exec_context::Environment::capture();
                    scrub_host_env(
                        [
                            "PATH",
                            "HOME",
                            "CARGO_HOME",
                            "RUSTUP_HOME",
                            "RUSTUP_TOOLCHAIN",
                        ]
                        .into_iter()
                        .filter_map(|key| Some((key.to_string(), env.var(key).ok()?.to_string()))),
                    )
                },
                program: "cargo".into(),
                sandbox: Sandbox::BwrapDefaultOn,
            }
        }

        fn check(&self, own_target: bool, command: &str) -> Result<()> {
            check_repair_tree_on(&self.lane(own_target), command, &self.snapshot)
        }
    }

    #[test]
    fn bug_2756_repair_runner_requires_completed_command() {
        let fx = Fixture::new();
        let mut lane = fx.lane(false);
        lane.sandbox = Sandbox::TestUnwrapped;
        let check = |lane: &LaneJobs, command, limit| {
            check_repair_tree_timed(lane, command, &fx.snapshot, |_, _| limit).unwrap_err()
        };
        assert!(check(&lane, "exit 1", Duration::from_secs(10)).is::<RepairCompileFailure>());
        let timeout = check(&lane, "sleep 10", Duration::ZERO);
        assert!(timeout.to_string().contains("timed out") && !timeout.is::<RepairCompileFailure>());
        lane.build_env.push((
            "CARGO_TARGET_DIR".into(),
            fx.snapshot.join("Cargo.toml").display().to_string(),
        ));
        let refusal = check(&lane, "exit 1", Duration::from_secs(10));
        assert!(
            refusal.to_string().contains("lane job refused")
                && !refusal.is::<RepairCompileFailure>()
        );
    }

    #[test]
    fn task_3804_repair_runner_compiles_the_snapshot_and_names_failing_crate() {
        if !bwrap_or_skip() {
            return;
        }
        let fx = Fixture::new();
        for own_target in [true, false] {
            // The fallback target is private to the sandbox; a lane target is used as-is.
            let target = if own_target {
                fx.tmp.path().join("target").display().to_string()
            } else {
                "/tmp/aida-repair-target".into()
            };
            fx.check(
                own_target,
                &format!(
                    "test \"$PWD\" = /tmp/aida-repair-source && \
                     test \"$CARGO_TARGET_DIR\" = {target} && {CHECK}"
                ),
            )
            .unwrap_or_else(|e| panic!("valid snapshot (own target {own_target}): {e:#}"));
        }
        assert!(fx.tmp.path().join("target/debug").is_dir());
        // The compile error is outside the first crate of the workspace.
        std::fs::write(fx.snapshot.join("beta/src/lib.rs"), "pub fn value( {\n").unwrap();
        for own_target in [true, false] {
            let error = fx.check(own_target, CHECK).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("could not compile `beta`"), "{message}");
            assert!(message.contains(CHECK), "{message}");
        }
    }

    #[test]
    fn task_3804_repair_runner_pins_source_seat_and_namespaces() {
        if !bwrap_or_skip() {
            return;
        }
        let fx = Fixture::new();
        let seat = fx.seat();
        // Positive controls: private scratch, HOME and target stay writable.
        fx.check(
            false,
            "touch /tmp/scratch && test \"$HOME\" = /tmp/aida-repair-home && \
             touch \"$HOME/probe\" && mkdir -p \"$CARGO_TARGET_DIR\" && \
             touch \"$CARGO_TARGET_DIR/probe\" && test -f /tmp/aida-repair-source/Cargo.toml",
        )
        .unwrap();
        // Negative controls: neither the snapshot nor the seat can be written.
        let source_write = fx
            .check(false, "touch /tmp/aida-repair-source/probe")
            .unwrap_err();
        assert!(format!("{source_write:#}").contains("failed"));
        assert!(!fx.snapshot.join("probe").exists());
        let seat_write = fx
            .check(true, &format!("touch {}/probe", seat.display()))
            .unwrap_err();
        assert!(format!("{seat_write:#}").contains("failed"));
        assert!(!seat.join("probe").exists());
        // Network and IPC namespaces are private to the check.
        let namespace = |kind: &str| {
            std::fs::read_link(format!("/proc/self/ns/{kind}"))
                .unwrap()
                .display()
                .to_string()
        };
        let (net, ipc) = (namespace("net"), namespace("ipc"));
        fx.check(
            false,
            &format!(
                "test \"$(readlink /proc/self/ns/net)\" != '{net}' && \
                 test \"$(readlink /proc/self/ns/ipc)\" != '{ipc}'"
            ),
        )
        .unwrap();
        assert!(fx
            .check(
                false,
                &format!("test \"$(readlink /proc/self/ns/net)\" = '{net}'")
            )
            .is_err());
    }
}
