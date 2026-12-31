//! Host-wide admission for managed headless implementer starts: a cap on
//! concurrent cold starts and a memory-headroom floor. `--over-wip` never
//! reaches this; only the explicit host-limit override ([`OVERRIDE_ENV`],
//! with a reason) passes either check, and every pass is recorded.
// trace:BUG-2682 | ai:codex
// trace:BUG-2682 | ai:claude

use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;
use std::io::ErrorKind;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::Duration;

#[cfg_attr(test, allow(dead_code))]
const CONFIG: &str = "/etc/aida/lanes.toml";
#[cfg_attr(test, allow(dead_code))]
const SLOT_PREFIX: &str = "aida-lane-cold-start-v1";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const KIB_PER_GIB: u64 = 1024 * 1024;

/// The explicit host-limit override: set in the launching command's
/// environment, its value is the reason recorded with the override. It is
/// independent of `--over-wip` and of any configuration file.
pub(crate) const OVERRIDE_ENV: &str = "AIDA_OVER_HOST_LIMIT";

/// BUG-2697: marks a launch error that happened before the agent spawned
/// (host admission, disk floor, gate reservation), so the pickup rolls back
/// its setup and releases its shared claim even after its launch mark.
// trace:BUG-2697 | ai:claude
#[derive(Debug)]
pub(crate) struct RefusedBeforeSpawn;

impl std::fmt::Display for RefusedBeforeSpawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lane admission refused before the agent started")
    }
}

/// Mark `error` as a refusal before any agent spawned.
// trace:BUG-2697 | ai:claude
pub(crate) fn refused_before_spawn(error: anyhow::Error) -> anyhow::Error {
    error.context(RefusedBeforeSpawn)
}

/// Whether `error`, under any later context, carries [`RefusedBeforeSpawn`].
// trace:BUG-2697 | ai:claude
pub(crate) fn is_refused_before_spawn(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RefusedBeforeSpawn>().is_some()
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HostConfig {
    lanes: Settings,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    max_concurrent_cold_starts: u16,
    min_memory_headroom_gib: u64,
    /// How many lane jobs on this host may compile at once; unset is no cap.
    // trace:TASK-3911 | ai:claude
    max_compile_concurrency: Option<u16>,
    /// `CARGO_BUILD_JOBS` for every lane job; unset leaves cargo's default.
    cargo_build_jobs: Option<u16>,
    /// The memory headroom a lane job waits for before it starts; unset is
    /// no check at job start.
    min_job_memory_headroom_gib: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_concurrent_cold_starts: 2,
            min_memory_headroom_gib: 4,
            max_compile_concurrency: None,
            cargo_build_jobs: None,
            min_job_memory_headroom_gib: None,
        }
    }
}

impl Settings {
    #[cfg_attr(test, allow(dead_code))]
    fn load() -> Result<Self> {
        let settings = match fs::read_to_string(CONFIG) {
            Ok(body) => {
                toml::from_str::<HostConfig>(&body)
                    .with_context(|| format!("invalid lane admission settings in {CONFIG}"))?
                    .lanes
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error).with_context(|| format!("cannot read {CONFIG}")),
        };
        anyhow::ensure!(
            (1..=256).contains(&settings.max_concurrent_cold_starts),
            "{CONFIG}: lanes.max_concurrent_cold_starts must be in 1..=256"
        );
        anyhow::ensure!(
            (1..=u64::MAX / KIB_PER_GIB).contains(&settings.min_memory_headroom_gib),
            "{CONFIG}: lanes.min_memory_headroom_gib is out of range"
        );
        // trace:TASK-3911 | ai:claude
        for (key, value) in [
            ("max_compile_concurrency", settings.max_compile_concurrency),
            ("cargo_build_jobs", settings.cargo_build_jobs),
        ] {
            anyhow::ensure!(
                value.is_none_or(|n| (1..=256).contains(&n)),
                "{CONFIG}: lanes.{key} must be in 1..=256"
            );
        }
        anyhow::ensure!(
            settings
                .min_job_memory_headroom_gib
                .is_none_or(|n| (1..=u64::MAX / KIB_PER_GIB).contains(&n)),
            "{CONFIG}: lanes.min_job_memory_headroom_gib is out of range"
        );
        Ok(settings)
    }
}

#[cfg_attr(test, allow(dead_code))]
fn memory_headroom() -> Result<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo")?;
    headroom_from_meminfo(&meminfo)
}

fn headroom_from_meminfo(meminfo: &str) -> Result<u64> {
    let read_kib = |key: &str| -> Result<u64> {
        let mut fields = meminfo
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .with_context(|| format!("missing {key} in /proc/meminfo"))?
            .split_whitespace();
        let value = fields.next().context("missing memory value")?.parse()?;
        anyhow::ensure!(
            fields.next() == Some("kB") && fields.next().is_none(),
            "invalid units for {key} in /proc/meminfo"
        );
        Ok(value)
    };
    read_kib("MemAvailable:")?
        .checked_add(read_kib("SwapFree:")?)
        .context("host memory headroom overflow")
}

/// The explicit, reasoned host-limit override a launcher passes to
/// [`Startup::acquire`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostOverride {
    reason: String,
}

impl HostOverride {
    /// The override [`OVERRIDE_ENV`] requests, if any. Set but blank is an
    /// error: an override must say why.
    pub(crate) fn from_env() -> Result<Option<Self>> {
        let environment = aida_core::exec_context::Environment::capture();
        Self::parse(environment.get(OVERRIDE_ENV))
    }

    fn parse(value: Option<&std::ffi::OsStr>) -> Result<Option<Self>> {
        let Some(value) = value else {
            return Ok(None);
        };
        let reason = value.to_string_lossy().trim().to_string();
        anyhow::ensure!(
            !reason.is_empty(),
            "lane launch refused: {OVERRIDE_ENV} is set but empty; the host-limit override needs a reason (`{OVERRIDE_ENV}=\"<why>\"`)"
        );
        Ok(Some(Self { reason }))
    }
}

/// What admission granted: the slot (none when the cap was overridden) and
/// the host checks the override passed.
struct Admitted {
    slot: Option<UnixDatagram>,
    overridden: Vec<String>,
}

/// Why `memory` is below the floor, or `None` when it is not.
fn memory_shortfall(settings: &Settings, memory: &impl Fn() -> Result<u64>) -> Option<String> {
    match memory() {
        Err(error) => Some(format!("cannot measure host memory headroom: {error:#}")),
        Ok(available) if available < settings.min_memory_headroom_gib * KIB_PER_GIB => {
            Some(format!(
                "host memory headroom is {:.2} GiB (available RAM + free swap), below the {} GiB floor (lanes.min_memory_headroom_gib)",
                available as f64 / KIB_PER_GIB as f64,
                settings.min_memory_headroom_gib
            ))
        }
        Ok(_) => None,
    }
}

fn reserve(settings: &Settings, prefix: &str) -> Result<Option<UnixDatagram>> {
    reserve_of(settings.max_concurrent_cold_starts, prefix)
}

// trace:TASK-HOME-2194 | ai:codex
#[derive(Debug)]
struct SlotBind(String);

impl std::fmt::Display for SlotBind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot reserve host slot {}", self.0)
    }
}

fn reserve_of(slots: u16, prefix: &str) -> Result<Option<UnixDatagram>> {
    #[cfg(test)]
    if DENY_NEXT_BIND.replace(false) {
        return Err(slot_bind_error(
            ErrorKind::PermissionDenied.into(),
            prefix.into(),
        ));
    }
    for index in 0..slots {
        // Abstract sockets are scoped to the host launchers' network
        // namespace and released by the kernel even after a crash.
        let address = SocketAddr::from_abstract_name(format!("{prefix}.{index}"))?;
        match UnixDatagram::bind_addr(&address) {
            Ok(slot) => return Ok(Some(slot)),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {}
            Err(error) => return Err(slot_bind_error(error, format!("{prefix}.{index}"))),
        }
    }
    Ok(None)
}

/// Before the host checks: can this shell bind a slot socket at all? One
/// `bind_addr` call (socket creation and bind) on a name of its own, dropped at
/// once. Only a denial is an error, the kind [`with_dispatch_hint`] knows;
/// anything else passes, so it never refuses a launch that works today.
// trace:TASK-4406 | ai:claude
pub(crate) fn probe_slot_bind() -> Result<()> {
    let name = format!("aida-lane-probe.{}", std::process::id());
    #[cfg(test)]
    if DENY_NEXT_BIND.replace(false) {
        return probe_result(Err(ErrorKind::PermissionDenied.into()), name);
    }
    let address = SocketAddr::from_abstract_name(&name);
    probe_result(address.and_then(|a| UnixDatagram::bind_addr(&a)), name)
}

// trace:TASK-4406 | ai:claude
fn probe_result(bound: std::io::Result<UnixDatagram>, name: String) -> Result<()> {
    match bound {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Err(slot_bind_error(error, name))
        }
        _ => Ok(()),
    }
}

fn slot_bind_error(error: std::io::Error, slot: String) -> anyhow::Error {
    anyhow::Error::new(error).context(SlotBind(slot))
}

// trace:TASK-HOME-2194 | ai:codex
pub(crate) fn with_dispatch_hint(
    error: anyhow::Error,
    role: &str,
    spec: Option<&str>,
    branch: Option<(&Path, &str)>,
    vendor: &str,
    brief: Option<&Path>,
    dispatch_active: impl FnOnce(chrono::DateTime<chrono::Utc>) -> bool,
) -> anyhow::Error {
    use crate::agent_errors::ErrorWithAdviceLines as Advice; // trace:TASK-4406 | ai:claude
    use crate::cast_recording::shell_quote;

    let denied = error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == ErrorKind::PermissionDenied);
    if !denied || error.downcast_ref::<SlotBind>().is_none() {
        return error;
    }
    let cause =
        "This shell runs in a sandbox that does not let it start a lane. Nothing was started.";
    if crate::canonical_role_name(role) != "implementer" {
        return Advice(format!("{cause}\nSee `aida dispatch request --help`.")).into();
    }
    let spec = spec.unwrap_or("<SPEC>");
    let mut name = crate::cast_recording::slugify_str(spec);
    name.truncate(55);
    // trace:TASK-4406 | ai:claude
    let refused = branch.and_then(|(root, name)| {
        crate::gate::dispatch_authority::validate_branch(root, name)
            .err()
            .map(|reason| format!("\nThe branch `{name}` cannot be used: {reason:#}"))
    });
    let fresh = branch
        .filter(|_| refused.is_none())
        .filter(|(root, branch)| {
            ["refs/heads", "refs/remotes/origin"].iter().all(|prefix| {
                aida_core::git_ops::host_fetch_git_command(root)
                    .env("LC_ALL", "C")
                    .args(["show-ref", "--exists", &format!("{prefix}/{branch}")])
                    .output()
                    .is_ok_and(|out| {
                        out.status.code() == Some(2)
                            && out.stderr == b"error: reference does not exist\n"
                    })
            })
        });
    let branch = shell_quote(fresh.map_or("<NEW-BRANCH>", |(_, name)| name));
    let branch_note = fresh.is_none()
        .then_some("\nThis command starts a new branch from the project's default branch, so choose a name that does not already exist.")
        .unwrap_or_default();
    let brief_name = brief.and_then(Path::to_str);
    let brief_note = (brief.is_some() && brief_name.is_none())
        .then_some("\nThe brief file name cannot be shown. Enter it by hand in place of <FILE>.")
        .unwrap_or_default();
    let brief = shell_quote(brief_name.unwrap_or("<FILE>"));
    let mandate = (!dispatch_active(chrono::Utc::now()))
        .then_some("\nThe operator must first start a mandate that covers dispatch.")
        .unwrap_or_default();
    Advice(format!(
        "{cause}{mandate}{}{branch_note}{brief_note}\n  aida dispatch request impl --name impl-{name} --branch {branch} --spec {} --brief={brief} --vendor {}",
        refused.unwrap_or_default(),
        shell_quote(spec),
        shell_quote(vendor),
    ))
    .into()
}

/// Take a cold-start slot, waiting (`on_wait`) while every slot is held, and
/// refuse below the memory floor. With `over`, a full cap or a memory
/// shortfall is passed and named instead.
fn reserve_capacity(
    settings: &Settings,
    prefix: &str,
    memory: impl Fn() -> Result<u64>,
    over: bool,
    mut on_wait: impl FnMut(),
) -> Result<Admitted> {
    loop {
        let slot = reserve(settings, prefix)?;
        let mut overridden = Vec::new();
        if slot.is_none() {
            if !over {
                if let Some(why) = memory_shortfall(settings, &memory) {
                    anyhow::bail!("lane launch refused: {why}");
                }
                on_wait();
                continue;
            }
            overridden.push(format!(
                "cold-start cap: all {} slots (lanes.max_concurrent_cold_starts) are in use",
                settings.max_concurrent_cold_starts
            ));
        }
        return Ok(Admitted { slot, overridden });
    }
}

fn check_launch_memory(
    admitted: &mut Admitted,
    settings: &Settings,
    memory: impl Fn() -> Result<u64>,
    over: bool,
) -> Result<()> {
    if let Some(why) = memory_shortfall(settings, &memory) {
        anyhow::ensure!(over, "lane launch refused: {why}");
        admitted.overridden.push(format!("memory floor: {why}"));
    }
    Ok(())
}

#[cfg(test)]
fn admit(
    settings: &Settings,
    prefix: &str,
    memory: impl Fn() -> Result<u64>,
    over: bool,
    on_wait: impl FnMut(),
) -> Result<Admitted> {
    let mut admitted = reserve_capacity(settings, prefix, &memory, over, on_wait)?;
    check_launch_memory(&mut admitted, settings, memory, over)?;
    Ok(admitted)
}

#[cfg(test)]
fn wait_for_slot(
    settings: &Settings,
    prefix: &str,
    memory: impl Fn() -> Result<u64>,
    on_wait: impl FnMut(),
) -> Result<UnixDatagram> {
    Ok(admit(settings, prefix, memory, false, on_wait)?
        .slot
        .expect("admission without an override holds a slot"))
}

/// The launch owns the slot. The runner and timer can release it without
/// keeping it alive after an early return or failed spawn.
struct Slot {
    socket: Mutex<Option<UnixDatagram>>,
    released: Condvar,
}

pub(crate) struct Reservation {
    admitted: Admitted,
    over: Option<HostOverride>,
}

pub(crate) struct Startup(Arc<Slot>);

pub(crate) struct Release(Weak<Slot>);

impl Release {
    /// The lane's first cargo build finished: its target is warm, so the
    /// next lane may start.
    pub(crate) fn first_build_finished(&self) {
        if let Some(slot) = self.0.upgrade() {
            slot.socket.lock().unwrap().take();
            slot.released.notify_one();
        }
    }
}

/// A launch-boundary stand-in for the host's settings, slot namespace,
/// memory and waiting, for tests that drive the production launchers.
#[cfg(test)]
pub(crate) struct TestHost {
    pub(crate) max_concurrent_cold_starts: u16,
    pub(crate) min_memory_headroom_gib: u64,
    pub(crate) prefix: String,
    pub(crate) memory_gib: std::rc::Rc<std::cell::Cell<u64>>,
    pub(crate) on_wait: Box<dyn FnMut()>,
}

#[cfg(test)]
thread_local! {
    // trace:TASK-HOME-2194 | ai:codex
    pub(crate) static DENY_NEXT_BIND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static TEST_HOST: std::cell::RefCell<Option<TestHost>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
impl TestHost {
    /// A free slot namespace for one test.
    pub(crate) fn prefix() -> String {
        format!("aida-test-{}", uuid::Uuid::new_v4())
    }

    /// Hold one of `prefix`'s slots, as an earlier cold lane would.
    pub(crate) fn hold(prefix: &str, index: u16) -> UnixDatagram {
        let address = SocketAddr::from_abstract_name(format!("{prefix}.{index}")).unwrap();
        UnixDatagram::bind_addr(&address).unwrap()
    }
}

impl Startup {
    /// Admit one implementer launch on this host. `root` and `spec` say where
    /// and for what an override is recorded.
    pub(crate) fn acquire(
        root: &Path,
        spec: Option<&str>,
        over: Option<&HostOverride>,
    ) -> Result<Self> {
        Self::start_reserved(root, spec, Self::reserve(over)?)
    }

    pub(crate) fn reserve_pickup() -> Result<Reservation> {
        anyhow::ensure!(
            !aida_core::db::any_store_write_lock_held(),
            "cold-start pickup holds the store writer"
        );
        Self::reserve(HostOverride::from_env()?.as_ref())
    }

    // Pickup owns the socket through setup. Start the cold-start timer at
    // the existing launch boundary. trace:BUG-2740 | ai:codex
    fn reserve(over: Option<&HostOverride>) -> Result<Reservation> {
        #[cfg(test)]
        if let Some(mut host) = TEST_HOST.with(|h| h.borrow_mut().take()) {
            let settings = Settings {
                max_concurrent_cold_starts: host.max_concurrent_cold_starts,
                min_memory_headroom_gib: host.min_memory_headroom_gib,
                ..Settings::default()
            };
            let memory = host.memory_gib.clone();
            let admitted = reserve_capacity(
                &settings,
                &host.prefix,
                || Ok(memory.get() * KIB_PER_GIB),
                over.is_some(),
                &mut host.on_wait,
            );
            TEST_HOST.with(|h| *h.borrow_mut() = Some(host));
            return Ok(Reservation {
                admitted: admitted?,
                over: over.cloned(),
            });
        }
        #[cfg(test)]
        {
            // Unhooked tests never contend with the host's real lanes.
            static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            let settings = Settings {
                max_concurrent_cold_starts: 256,
                min_memory_headroom_gib: 1,
                ..Settings::default()
            };
            let prefix = PREFIX.get_or_init(TestHost::prefix);
            let admitted = reserve_capacity(
                &settings,
                prefix,
                || Ok(u64::MAX),
                over.is_some(),
                || thread::sleep(Duration::from_millis(10)),
            )?;
            return Ok(Reservation {
                admitted,
                over: over.cloned(),
            });
        }
        #[cfg(not(test))]
        {
            let settings = Settings::load()?;
            let mut announced = false;
            let admitted = reserve_capacity(
                &settings,
                SLOT_PREFIX,
                memory_headroom,
                over.is_some(),
                || {
                    if !announced {
                        eprintln!(
                            "lane launch queued: host cold-start limit reached (lanes.max_concurrent_cold_starts = {})",
                            settings.max_concurrent_cold_starts
                        );
                        announced = true;
                    }
                    thread::sleep(Duration::from_secs(1));
                },
            )?;
            Ok(Reservation {
                admitted,
                over: over.cloned(),
            })
        }
    }

    pub(crate) fn start_reserved(
        root: &Path,
        spec: Option<&str>,
        reservation: Reservation,
    ) -> Result<Self> {
        let Reservation { mut admitted, over } = reservation;
        #[cfg(not(test))]
        check_launch_memory(
            &mut admitted,
            &Settings::load()?,
            memory_headroom,
            over.is_some(),
        )?;
        #[cfg(test)]
        TEST_HOST.with(|h| {
            let host = h.borrow();
            let settings = Settings {
                min_memory_headroom_gib: host.as_ref().map_or(1, |h| h.min_memory_headroom_gib),
                ..Settings::default()
            };
            check_launch_memory(
                &mut admitted,
                &settings,
                || {
                    Ok(host
                        .as_ref()
                        .map_or(u64::MAX, |h| h.memory_gib.get() * KIB_PER_GIB))
                },
                over.is_some(),
            )
        })?;
        if let Some(over) = over {
            if admitted.overridden.is_empty() {
                eprintln!(
                    "lane launch: {OVERRIDE_ENV} is set but the host limits were not reached; nothing was overridden"
                );
            } else {
                // Who and when are the event's actor and timestamp.
                let line = format!(
                    "host limits overridden ({OVERRIDE_ENV}): {}; reason: {}",
                    admitted.overridden.join("; "),
                    over.reason
                );
                // The record is the override's audit trail, so it must land
                // before the launch proceeds: an unrecorded override refuses
                // (and drops any slot it took). trace:BUG-2682 | ai:claude
                let event = crate::events::gate_held_event(
                    crate::events::GATE_HOST_LIMIT_OVERRIDE,
                    spec.map(str::to_string),
                    None,
                    &line,
                    crate::events::gate_actor(),
                    crate::events::active_seat(),
                );
                if let Err(why) = crate::events::emit_recorded(root, &event) {
                    anyhow::bail!(
                        "lane launch refused: the host-limit override ({}) cannot be recorded, and an unrecorded override is not allowed: {why}",
                        admitted.overridden.join("; ")
                    );
                }
                eprintln!("lane launch: {line}");
            }
        }
        Self::with_timeout(admitted.slot, STARTUP_TIMEOUT)
    }

    fn with_timeout(slot: Option<UnixDatagram>, timeout: Duration) -> Result<Self> {
        let holds = slot.is_some();
        let slot = Arc::new(Slot {
            socket: Mutex::new(slot),
            released: Condvar::new(),
        });
        if holds {
            let timer_slot = Arc::clone(&slot);
            thread::Builder::new()
                .name("lane-cold-start-timeout".into())
                .spawn(move || {
                    let socket = timer_slot.socket.lock().unwrap();
                    let (mut socket, _) = timer_slot
                        .released
                        .wait_timeout_while(socket, timeout, |socket| socket.is_some())
                        .unwrap();
                    socket.take();
                })
                .context("lane launch refused: cannot start cold-start timeout")?;
        }
        Ok(Self(slot))
    }

    #[cfg(test)]
    pub(crate) fn test_reservation() -> Self {
        Self::with_timeout(Some(UnixDatagram::unbound().unwrap()), STARTUP_TIMEOUT).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn is_reserved(&self) -> bool {
        self.0.socket.lock().unwrap().is_some()
    }

    pub(crate) fn release_handle(&self) -> Release {
        Release(Arc::downgrade(&self.0))
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        self.release_handle().first_build_finished();
    }
}

#[cfg_attr(test, allow(dead_code))]
const COMPILE_SLOT_PREFIX: &str = "aida-lane-compile-v1";

/// What job-start admission granted: the host compile slot the job holds
/// until it is dropped (none without a cap), and the `CARGO_BUILD_JOBS` to
/// set. trace:TASK-3911 | ai:claude
pub(crate) struct JobAdmission {
    _slot: Option<UnixDatagram>,
    pub(crate) cargo_build_jobs: Option<u16>,
}

/// Admit one lane job: wait (`on_wait`, with why) while the host's compile
/// slots are all held or its memory headroom is below the job floor. A held
/// slot is given back while waiting on memory. `Ok(None)` when `stop` is set
/// while waiting. Unreadable memory under a floor refuses.
// trace:TASK-3911 | ai:claude
fn admit_job(
    settings: &Settings,
    prefix: &str,
    memory: impl Fn() -> Result<u64>,
    stop: &std::sync::atomic::AtomicBool,
    mut on_wait: impl FnMut(&str),
) -> Result<Option<JobAdmission>> {
    use std::sync::atomic::Ordering;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let slot = match settings.max_compile_concurrency {
            None => None,
            Some(slots) => match reserve_of(slots, prefix)? {
                Some(slot) => Some(slot),
                None => {
                    on_wait(&format!(
                        "all {slots} host compile slots (lanes.max_compile_concurrency) are in use"
                    ));
                    continue;
                }
            },
        };
        if let Some(floor) = settings.min_job_memory_headroom_gib {
            let available = memory().context("cannot measure host memory headroom")?;
            if available < floor * KIB_PER_GIB {
                drop(slot);
                on_wait(&format!(
                    "host memory headroom is {:.2} GiB, below the {floor} GiB job floor (lanes.min_job_memory_headroom_gib)",
                    available as f64 / KIB_PER_GIB as f64
                ));
                continue;
            }
        }
        return Ok(Some(JobAdmission {
            _slot: slot,
            cargo_build_jobs: settings.cargo_build_jobs,
        }));
    }
}

/// The admission settings for one job. A job that builds nothing (the
/// fast gate, which runs source gates with `--no-build`) takes no host
/// compile slot, so it never queues behind lanes that are compiling; the
/// memory floor and `CARGO_BUILD_JOBS` still apply.
// trace:TASK-3537 | ai:claude
fn job_settings(mut settings: Settings, compiles: bool) -> Settings {
    if !compiles {
        settings.max_compile_concurrency = None;
    }
    settings
}

/// Admit one lane job under the host's `/etc/aida/lanes.toml`. Unset knobs
/// admit at once, as before. `compiles` is false for a job that builds
/// nothing, which skips the compile-slot cap. Tests never contend with the
/// host's lanes.
// trace:TASK-3911 TASK-3537 | ai:claude
pub(crate) fn admit_lane_job(
    compiles: bool,
    stop: &std::sync::atomic::AtomicBool,
    mut on_wait: impl FnMut(&str),
) -> Result<Option<JobAdmission>> {
    #[cfg(test)]
    {
        // trace:BUG-3112 | ai:codex
        if let Some(mut host) = TEST_HOST.with(|h| h.borrow_mut().take()) {
            let mut settings = Settings::default();
            settings.max_compile_concurrency = Some(1);
            let memory = || Ok(u64::MAX);
            return admit_job(&settings, &host.prefix, memory, stop, |why| {
                on_wait(why);
                (host.on_wait)();
            });
        }
        let _ = (&mut on_wait, compiles);
        admit_job(&Settings::default(), "", || Ok(u64::MAX), stop, |_| {})
    }
    #[cfg(not(test))]
    {
        let settings = job_settings(Settings::load()?, compiles);
        admit_job(
            &settings,
            COMPILE_SLOT_PREFIX,
            memory_headroom,
            stop,
            |why| {
                on_wait(why);
                thread::sleep(Duration::from_secs(1));
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-HOME-2194 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn denied_bind_suggests_a_parseable_dispatch_request() {
        use crate::cli::DispatchVendor;
        use clap::CommandFactory;

        let error = slot_bind_error(ErrorKind::PermissionDenied.into(), "test.0".into());
        let brief = Path::new("-advisor's brief.md");
        let repo = crate::test_git::submodule::repo();
        let git = |args: &[&str]| crate::test_git::submodule::git(repo.path(), args);
        git(&["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        let error = with_dispatch_hint(
            error,
            "implementer",
            Some("TASK-123"),
            Some((repo.path(), "fix/lane")),
            "claude",
            Some(brief),
            |_| false,
        );
        let message = error.to_string();
        // trace:TASK-4406 | ai:claude — an agent gets each line as one help item.
        let block = |error: &anyhow::Error| {
            crate::agent_errors::agent_error_block(error, &format!("{error:?}"))
        };
        let item = |line: &str| format!("\n  - {}", crate::toon::escape(line.trim()));
        let agent = block(&error);
        assert!(message.starts_with(
            "This shell runs in a sandbox that does not let it start a lane. Nothing was started."
        ));
        assert!(message.contains("The operator must first start a mandate that covers dispatch."));

        let command = message.lines().last().unwrap();
        let mandate = "The operator must first start a mandate that covers dispatch.";
        assert!(
            agent.contains(&item(mandate)) && agent.contains(&item(command)),
            "{agent}"
        );
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("set -- {command}\nprintf '%s\\0' \"$@\"")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let argv = std::str::from_utf8(&output.stdout).unwrap();
        let parsed = crate::dispatch::DispatchArgs::command()
            .try_get_matches_from(argv.split_terminator('\0').skip(1))
            .unwrap();
        let request = parsed.subcommand_matches("request").unwrap();
        let args = request.subcommand_matches("impl").unwrap();
        let vendor = args.get_one::<DispatchVendor>("vendor");
        assert_eq!(args.get_one::<String>("name").unwrap(), "impl-task-123");
        assert_eq!(args.get_one::<String>("spec").unwrap(), "TASK-123");
        assert_eq!(args.get_one::<String>("branch").unwrap(), "fix/lane");
        assert_eq!(vendor, Some(&DispatchVendor::Claude));
        assert_eq!(args.get_one::<std::path::PathBuf>("brief").unwrap(), brief);

        // trace:TASK-4406 | ai:claude
        let error = slot_bind_error(ErrorKind::PermissionDenied.into(), "test.0".into());
        let branch = Some((repo.path(), "fix/widget+docs"));
        let error = with_dispatch_hint(error, "implementer", None, branch, "codex", None, |_| true);
        let (refused, agent) = (error.to_string(), block(&error));
        let mut lines = refused.lines().filter(|line| line.contains(" branch"));
        assert!(lines.all(|line| agent.contains(&item(line))), "{agent}");
        let short = slot_bind_error(ErrorKind::PermissionDenied.into(), "test.0".into());
        let short = with_dispatch_hint(short, "reviewer", None, None, "codex", None, |_| true);
        assert!(block(&short).contains(&item("See `aida dispatch request --help`.")));
        assert!(refused.contains("--branch '<NEW-BRANCH>'"), "{refused}");
        assert!(
            refused.contains("choose a name that does not already exist"),
            "{refused}"
        );
        assert!(
            refused.contains("The branch `fix/widget+docs` cannot be used: invalid branch `fix/widget+docs`: only `[A-Za-z0-9._/-]` characters are allowed"),
            "{refused}"
        );
    }

    // trace:TASK-4406 | ai:claude
    #[test]
    fn the_bind_probe_refuses_only_a_denial() {
        let name = || "probe".to_string();
        assert!(probe_result(Err(ErrorKind::Unsupported.into()), name()).is_ok());
        assert!(probe_result(Err(ErrorKind::AddrInUse.into()), name()).is_ok());
        let denied = probe_result(Err(ErrorKind::PermissionDenied.into()), name()).unwrap_err();
        let hint = with_dispatch_hint(denied, "implementer", None, None, "codex", None, |_| true);
        assert!(
            hint.to_string().contains("aida dispatch request impl"),
            "{hint}"
        );
    }

    #[test]
    fn other_bind_errors_keep_the_host_slot_message() {
        let error = slot_bind_error(ErrorKind::Unsupported.into(), "test.0".into());
        let error = with_dispatch_hint(error, "reviewer", None, None, "claude", None, |_| false);
        let expected = "cannot reserve host slot test.0: unsupported";
        assert_eq!(format!("{error:#}"), expected);
    }

    fn compile_cap(slots: u16) -> Settings {
        Settings {
            max_compile_concurrency: Some(slots),
            ..Settings::default()
        }
    }

    // trace:BUG-b6b1278890774ef993d2ebc327862470-501.AC2 | ai:codex
    #[test]
    fn bug_2740_store_timeout_names_the_other_process_without_a_writer_record() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let _timeout = crate::test_env::EnvVarGuard::set("AIDA_STORE_LOCK_TIMEOUT_SECS", "0");
        let store = tempfile::tempdir().unwrap();
        let path = aida_core::db::store_write_lock_path(store.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut holder = Command::new("python3")
            .args(["-c", "import fcntl,sys; f=open(sys.argv[1],'w'); fcntl.flock(f,fcntl.LOCK_EX); print('ready',flush=True); sys.stdin.read()"])
            .arg(path)
            .args(["--token", "private-test-token", "API_CREDENTIAL=private-test-value"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut ready = String::new();
        BufReader::new(holder.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let error = aida_core::db::with_store_write_lock(store.path(), || Ok(())).unwrap_err();
        let bounded =
            aida_core::db::with_store_write_lock_bounded(store.path(), || Ok(())).unwrap_err();
        assert_eq!(bounded.to_string(), "Busy");
        let diagnostic = format!("{bounded:#}");
        assert!(diagnostic.contains("holder unavailable"), "{diagnostic}");
        assert!(
            diagnostic.contains("operation unknown") && !diagnostic.contains("private-test"),
            "{diagnostic}"
        );
        drop(holder.stdin.take());
        assert!(holder.wait().unwrap().success());
        let message = error.to_string();
        assert!(
            message.contains(&format!("holder pid={} ", holder.id())),
            "{message}"
        );
        assert!(
            message.contains("starttime=")
                && message.contains("operation unknown")
                && !message.contains("private-test"),
            "{message}"
        );
    }

    // AC4: with max_compile_concurrency=2 a third job waits until one ends.
    // trace:TASK-3911 | ai:claude
    #[test]
    fn task_3911_third_compile_job_waits_for_a_slot() {
        let settings = compile_cap(2);
        let prefix = TestHost::prefix();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let memory = || Ok(u64::MAX);
        let admit = |on_wait: &mut dyn FnMut(&str)| {
            admit_job(&settings, &prefix, memory, &stop, on_wait)
                .unwrap()
                .expect("not stopped")
        };
        let first = admit(&mut |_| panic!("first job queued"));
        let _second = admit(&mut |_| panic!("second job queued"));
        let mut first = Some(first);
        let mut waits = Vec::new();
        let _third = admit(&mut |why| {
            waits.push(why.to_string());
            // The first job finishes; a concurrent fork may briefly hold the
            // released socket, so the wait can take more than one turn.
            first.take();
            thread::sleep(Duration::from_millis(1));
        });
        assert!(
            first.is_none(),
            "the third job started only after one ended"
        );
        assert!(waits[0].contains("all 2 host compile slots"), "{waits:?}");
    }

    // AC1/AC2: unset knobs are today's behaviour; set ones parse and apply.
    // trace:TASK-3911 | ai:claude
    #[test]
    fn task_3911_unset_knobs_admit_at_once_and_set_ones_parse() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let unset: HostConfig = toml::from_str("[lanes]\n").unwrap();
        let admitted = admit_job(
            &unset.lanes,
            "",
            || panic!("memory read"),
            &stop,
            |_| panic!("an unconfigured host queued a job"),
        )
        .unwrap()
        .unwrap();
        assert!(admitted._slot.is_none() && admitted.cargo_build_jobs.is_none());
        let set: HostConfig = toml::from_str(
            "[lanes]\nmax_compile_concurrency = 4\ncargo_build_jobs = 4\nmin_job_memory_headroom_gib = 8\n",
        )
        .unwrap();
        assert_eq!(set.lanes.max_compile_concurrency, Some(4));
        assert_eq!(set.lanes.min_job_memory_headroom_gib, Some(8));
        let prefix = TestHost::prefix();
        let admitted = admit_job(
            &set.lanes,
            &prefix,
            || Ok(9 * KIB_PER_GIB),
            &stop,
            |_| panic!("queued"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(admitted.cargo_build_jobs, Some(4));
    }

    // AC3: a job waits below the job memory floor, without holding a slot,
    // and refuses when memory cannot be read. trace:TASK-3911 | ai:claude
    #[test]
    fn task_3911_job_waits_below_memory_floor() {
        let settings = Settings {
            min_job_memory_headroom_gib: Some(8),
            ..compile_cap(1)
        };
        let prefix = TestHost::prefix();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let gib = std::cell::Cell::new(2);
        let mut waits = Vec::new();
        let _job = admit_job(
            &settings,
            &prefix,
            || Ok(gib.get() * KIB_PER_GIB),
            &stop,
            |why| {
                // While waiting on memory the compile slot is free for others.
                let _other = TestHost::hold(&prefix, 0);
                waits.push(why.to_string());
                gib.set(16);
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(waits.len(), 1);
        assert!(waits[0].contains("below the 8 GiB job floor"), "{waits:?}");
        let error = admit_job(
            &Settings {
                min_job_memory_headroom_gib: Some(8),
                ..Settings::default()
            },
            "",
            || headroom_from_meminfo("MemAvailable: 1 kB\n"),
            &stop,
            |_| panic!("queued"),
        )
        .err()
        .expect("unreadable memory refuses");
        assert!(error
            .to_string()
            .contains("cannot measure host memory headroom"));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(admit_job(&settings, &prefix, || Ok(0), &stop, |_| {})
            .unwrap()
            .is_none());
    }

    // A job that builds nothing starts while every compile slot is held,
    // and still waits on the job memory floor; a compiling job still queues.
    // trace:TASK-3537 | ai:claude
    #[test]
    fn task_3537_non_compiling_job_skips_full_compile_slots() {
        let prefix = TestHost::prefix();
        let _held = TestHost::hold(&prefix, 0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let gate = admit_job(
            &job_settings(compile_cap(1), false),
            &prefix,
            || Ok(u64::MAX),
            &stop,
            |why| panic!("the fast gate queued: {why}"),
        )
        .unwrap()
        .expect("not stopped");
        assert!(gate._slot.is_none(), "the fast gate took a compile slot");

        let gib = std::cell::Cell::new(2);
        let mut waits = Vec::new();
        admit_job(
            &job_settings(
                Settings {
                    min_job_memory_headroom_gib: Some(8),
                    ..compile_cap(1)
                },
                false,
            ),
            &prefix,
            || Ok(gib.get() * KIB_PER_GIB),
            &stop,
            |why| {
                waits.push(why.to_string());
                gib.set(16);
            },
        )
        .unwrap()
        .expect("not stopped");
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(waits[0].contains("job floor"), "{waits:?}");

        let mut compile_waits = Vec::new();
        let compiling = admit_job(
            &job_settings(compile_cap(1), true),
            &prefix,
            || Ok(u64::MAX),
            &stop,
            |why| {
                compile_waits.push(why.to_string());
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            },
        )
        .unwrap();
        assert!(
            compiling.is_none(),
            "a compiling job started on a full host"
        );
        assert!(
            compile_waits[0].contains("all 1 host compile slots"),
            "{compile_waits:?}"
        );
    }

    #[test]
    fn bug_2682_queues_until_first_build_releases_slot() {
        let settings = Settings {
            max_concurrent_cold_starts: 1,
            ..Settings::default()
        };
        let prefix = TestHost::prefix();
        let memory = || Ok(8 * KIB_PER_GIB);
        let slot =
            wait_for_slot(&settings, &prefix, memory, || panic!("first launch queued")).unwrap();
        let startup = Startup::with_timeout(Some(slot), STARTUP_TIMEOUT).unwrap();
        let mut queued = 0;
        // A concurrent test's fork can hold the released socket until its
        // exec, so the wait may take more than one turn.
        let _next = wait_for_slot(&settings, &prefix, memory, || {
            queued += 1;
            startup.release_handle().first_build_finished();
            thread::sleep(Duration::from_millis(1));
        })
        .unwrap();
        assert!(queued >= 1, "the second launch queued behind the first");
        assert!(!startup.is_reserved());
    }

    #[test]
    fn bug_2682_timeout_releases_startup_slot() {
        let settings = Settings {
            max_concurrent_cold_starts: 1,
            ..Settings::default()
        };
        let prefix = TestHost::prefix();
        let memory = || Ok(8 * KIB_PER_GIB);
        let first =
            wait_for_slot(&settings, &prefix, memory, || panic!("first launch queued")).unwrap();
        let _startup = Startup::with_timeout(Some(first), Duration::from_millis(10)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let _next = wait_for_slot(&settings, &prefix, memory, || {
            assert!(
                std::time::Instant::now() < deadline,
                "startup timeout leaked a slot"
            );
            thread::sleep(Duration::from_millis(1));
        })
        .unwrap();
    }

    #[test]
    fn bug_2740_memory_can_fall_after_reserving_a_slot() {
        let prefix = TestHost::prefix();
        let memory = std::rc::Rc::new(std::cell::Cell::new(8));
        TEST_HOST.with(|h| {
            *h.borrow_mut() = Some(TestHost {
                max_concurrent_cold_starts: 1,
                min_memory_headroom_gib: 4,
                prefix: prefix.clone(),
                memory_gib: memory.clone(),
                on_wait: Box::new(|| panic!("second slot wait")),
            })
        });
        let reservation = Startup::reserve(None).unwrap();
        memory.set(1);
        let root = tempfile::tempdir().unwrap();
        let error = Startup::start_reserved(root.path(), Some("BUG-2740"), reservation)
            .err()
            .expect("launch below floor");
        assert!(error.to_string().contains("below the 4 GiB floor"));
        let _returned = TestHost::hold(&prefix, 0);
        TEST_HOST.with(|h| h.borrow_mut().take());
    }

    #[test]
    fn bug_2682_refuses_low_or_unreadable_memory_and_returns_slot() {
        let settings = Settings::default();
        let prefix = TestHost::prefix();
        let low = || headroom_from_meminfo("MemAvailable: 2097152 kB\nSwapFree: 1048576 kB\n");
        let error =
            wait_for_slot(&settings, &prefix, low, || panic!("unexpected queue")).unwrap_err();
        assert!(error.to_string().contains("below the 4 GiB floor"));
        let unknown = || headroom_from_meminfo("MemAvailable: 2097152 kB\n");
        let error =
            wait_for_slot(&settings, &prefix, unknown, || panic!("unexpected queue")).unwrap_err();
        assert!(error
            .to_string()
            .contains("cannot measure host memory headroom"));
        let _normal = wait_for_slot(
            &settings,
            &prefix,
            || Ok(4 * KIB_PER_GIB),
            || panic!("slot leaked"),
        )
        .unwrap();
    }

    /// Without the override a full cap waits and a low floor refuses; with
    /// it both are passed and named, and a free slot is still taken.
    #[test]
    fn bug_2682_host_override_passes_and_names_each_check() {
        let settings = Settings {
            max_concurrent_cold_starts: 1,
            ..Settings::default()
        };
        let prefix = TestHost::prefix();
        let low = || Ok(KIB_PER_GIB);
        assert!(admit(&settings, &prefix, low, false, || panic!("queued"))
            .err()
            .unwrap()
            .to_string()
            .contains("below the 4 GiB floor"));
        let free = admit(&settings, &prefix, low, true, || panic!("queued")).unwrap();
        assert!(free.slot.is_some(), "a free slot is still counted");
        assert_eq!(free.overridden.len(), 1, "{:?}", free.overridden);
        assert!(free.overridden[0].starts_with("memory floor:"));
        let full = admit(
            &settings,
            &prefix,
            || Ok(8 * KIB_PER_GIB),
            true,
            || panic!("an override does not wait"),
        )
        .unwrap();
        assert!(full.slot.is_none());
        assert_eq!(full.overridden.len(), 1, "{:?}", full.overridden);
        assert!(full.overridden[0].starts_with("cold-start cap:"));
    }

    /// An over-limit admission stands only on a written record: an
    /// unwritable `events.jsonl` or disabled events refuse it and return the
    /// slot it took; a writable log admits it and holds the record.
    #[test]
    fn bug_2682_host_override_refuses_when_its_record_cannot_be_written() {
        let prefix = TestHost::prefix();
        let install = || {
            TEST_HOST.with(|h| {
                *h.borrow_mut() = Some(TestHost {
                    max_concurrent_cold_starts: 1,
                    min_memory_headroom_gib: 4,
                    prefix: prefix.clone(),
                    memory_gib: std::rc::Rc::new(std::cell::Cell::new(1)),
                    on_wait: Box::new(|| panic!("an override does not queue")),
                })
            })
        };
        let over = HostOverride {
            reason: "dell1 recovery".into(),
        };
        let free_slot = || {
            let settings = Settings {
                max_concurrent_cold_starts: 1,
                ..Settings::default()
            };
            wait_for_slot(
                &settings,
                &prefix,
                || Ok(8 * KIB_PER_GIB),
                || panic!("a refused override kept its slot"),
            )
            .unwrap()
        };

        let tmp = tempfile::tempdir().unwrap();
        let unwritable = tmp.path().join("unwritable");
        fs::create_dir_all(crate::events::events_path(&unwritable)).unwrap();
        let error = {
            let _env =
                crate::test_env::EnvVarsGuard::apply(&[(crate::events::EVENTS_DISABLE_ENV, None)]);
            install();
            Startup::acquire(&unwritable, Some("STORY-9"), Some(&over))
                .err()
                .expect("an unrecorded override refuses")
        };
        let text = format!("{error:#}");
        assert!(text.contains("cannot be recorded"), "{text}");
        assert!(text.contains("memory floor"), "{text}");
        drop(free_slot());

        let disabled = tmp.path().join("disabled");
        fs::create_dir_all(disabled.join(".aida")).unwrap();
        {
            let _env = crate::test_env::EnvVarsGuard::apply(&[(
                crate::events::EVENTS_DISABLE_ENV,
                Some("1"),
            )]);
            install();
            let error = Startup::acquire(&disabled, Some("STORY-9"), Some(&over))
                .err()
                .expect("disabled events refuse the override");
            assert!(
                format!("{error:#}").contains(crate::events::EVENTS_DISABLE_ENV),
                "{error:#}"
            );
        }
        assert!(!crate::events::events_path(&disabled).exists());
        drop(free_slot());

        let writable = tmp.path().join("writable");
        fs::create_dir_all(writable.join(".aida")).unwrap();
        let _env =
            crate::test_env::EnvVarsGuard::apply(&[(crate::events::EVENTS_DISABLE_ENV, None)]);
        install();
        let startup = Startup::acquire(&writable, Some("STORY-9"), Some(&over))
            .expect("a recorded override admits");
        let events = fs::read_to_string(crate::events::events_path(&writable)).unwrap();
        let line = events
            .lines()
            .find(|line| line.contains(crate::events::GATE_HOST_LIMIT_OVERRIDE))
            .unwrap_or_else(|| panic!("no override record: {events}"));
        for part in ["memory floor", "dell1 recovery", "STORY-9"] {
            assert!(line.contains(part), "{part} missing: {line}");
        }
        drop(startup);
        TEST_HOST.with(|h| h.borrow_mut().take());
    }

    #[test]
    fn bug_2682_host_override_needs_a_reason() {
        use std::ffi::OsStr;
        assert_eq!(HostOverride::parse(None).unwrap(), None);
        assert!(HostOverride::parse(Some(OsStr::new("  ")))
            .unwrap_err()
            .to_string()
            .contains("needs a reason"));
        assert_eq!(
            HostOverride::parse(Some(OsStr::new(" dell1 recovery \n"))).unwrap(),
            Some(HostOverride {
                reason: "dell1 recovery".into()
            })
        );
    }
}
