//! Durable train intent, never authorization. The forge and fresh confirmation
//! decide whether an interrupted operation took effect.
// trace:STORY-2401 | ai:codex
use super::*;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::Write;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Step {
    Open,
    Ci,
    Gate,
    Merge,
    Retire { why: String },
    Members,
    Done,
}

impl Step {
    /// The step's name as `aida pr train --status` shows it.
    // trace:STORY-2823 | ai:claude
    pub(super) fn label(&self) -> &'static str {
        match self {
            Step::Open => "Open",
            Step::Ci => "Ci",
            Step::Gate => "Gate",
            Step::Merge => "Merge",
            Step::Retire { .. } => "Retire",
            Step::Members => "Members",
            Step::Done => "Done",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    version: u32,
    pub(super) branch: String,
    pub(super) train: Built,
    pub(super) change_id: Option<u64>,
    pub(super) step: Step,
    pub(super) completed_members: Vec<u64>,
    pub(super) rejected: Vec<Ejected>,
    pub(super) call: String,
}
impl Entry {
    pub(super) fn new(train: Built, branch: String) -> Self {
        Self {
            version: 1,
            branch,
            train,
            change_id: None,
            step: Step::Open,
            completed_members: Vec::new(),
            rejected: Vec::new(),
            call: String::new(),
        }
    }
    // trace:BUG-2547 | ai:codex
    pub(super) fn matches(&self, requested: &[u64]) -> bool {
        let members: std::collections::BTreeSet<_> =
            self.train.cars.iter().map(|c| c.member.pr).collect();
        !members.is_empty() && members == requested.iter().copied().collect()
    }

    pub(super) fn path(&self, dir: &Path) -> PathBuf {
        // Generated branches have one slash. Refuse path traversal on reads.
        dir.join(format!(
            "{}.json",
            self.branch.trim_start_matches(BRANCH_PREFIX)
        ))
    }
    fn validate(&self) -> Result<()> {
        let suffix = self.branch.strip_prefix(BRANCH_PREFIX).unwrap_or_default();
        anyhow::ensure!(
            self.version == 1
                && !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !self.train.tip.is_empty()
                && !self.train.base.is_empty()
                && !self.train.cars.is_empty(),
            "invalid train journal"
        );
        Ok(())
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<(PathBuf, Entry)>> = const { RefCell::new(None) };
}

/// The entry most recently made durable, and a duplicate of the run lock, for
/// the signal checkpoint. Saves hold `LAST_SAVED`, so a signal never
/// interleaves with a write and nothing is written after it.
// trace:BUG-2789 | ai:claude
type Saved = Option<(PathBuf, Entry)>;
static LAST_SAVED: std::sync::Mutex<Saved> = std::sync::Mutex::new(None);
static RUN_LOCK: std::sync::Mutex<Option<File>> = std::sync::Mutex::new(None);

fn save(dir: &Path, entry: &Entry) -> Result<()> {
    let mut last = LAST_SAVED.lock().unwrap_or_else(|p| p.into_inner());
    let saved = write(dir, entry);
    if saved.is_ok() {
        *last = (entry.step != Step::Done).then(|| (dir.to_path_buf(), entry.clone()));
    }
    saved
}

/// Re-save the last durable entry naming the signal; the caller frees the
/// run lock and exits. Returns the train PR the journal records, if any.
// trace:BUG-2789 | ai:claude
pub(super) fn checkpoint_interrupted(last: &mut Saved, signal: &str) -> Option<u64> {
    last.as_mut().and_then(|(dir, entry)| {
        // Never resurrect a journal that was retired or abandoned since.
        if entry.path(dir).is_file() {
            entry.call = format!("interrupted by {signal}; driver exited");
            let _ = write(dir, entry);
        }
        entry.change_id
    })
}

/// SIGTERM/SIGINT checkpoint the journal and exit cleanly instead of dying
/// mid-call. Installed once by the first run lock of a real driver.
// trace:BUG-2789 | ai:claude
#[cfg(unix)]
fn install_signal_checkpoint() -> Result<()> {
    static INSTALLED: std::sync::OnceLock<std::io::Result<()>> = std::sync::OnceLock::new();
    let installed = INSTALLED.get_or_init(|| {
        use signal_hook::consts::{SIGINT, SIGTERM};
        let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT])?;
        std::thread::Builder::new().spawn(move || {
            if let Some(sig) = signals.forever().next() {
                interrupt_train(sig);
            }
        })?;
        Ok(())
    });
    installed
        .as_ref()
        .copied()
        .map_err(|err| anyhow::anyhow!("install train signal checkpoint: {err}"))
}

// trace:BUG-2789 trace:BUG-2796 | ai:codex
fn interrupt_train(sig: i32) -> ! {
    // Hold this through exit so no pull can spawn after the cleanup.
    let mut pull = PULL.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(pull) = pull.as_mut() {
        let result = pull.signal(libc::SIGTERM).and_then(|()| {
            std::thread::sleep(std::time::Duration::from_millis(250));
            pull.stop()
        });
        if let Err(err) = result {
            eprintln!("aida pull cleanup: {err:#}");
        }
    }
    let name = if sig == libc::SIGINT {
        "SIGINT"
    } else {
        "SIGTERM"
    };
    let mut run = RUN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(lock) = run.take() {
        let mut last = LAST_SAVED.lock().unwrap_or_else(|p| p.into_inner());
        match checkpoint_interrupted(&mut last, name) {
            Some(pr) => eprintln!("train interrupted by {name}: journal records train PR #{pr} open; rerun the same `aida pr train` to adopt it"),
            None => eprintln!("train interrupted by {name}; journal checkpointed"),
        }
        // A forked child may share the lock's description.
        let _ = fs2::FileExt::unlock(&lock);
    } else {
        eprintln!("train interrupted by {name}");
    }
    std::process::exit(128 + sig);
}

// The train owns one post-landing child. The checkpoint thread must reap it
// before process::exit, even if interrupted during spawn. trace:BUG-2796 | ai:codex
static PULL: std::sync::Mutex<Option<Pull>> = std::sync::Mutex::new(None);

// trace:TASK-3717 | ai:codex
struct Pull {
    child: std::process::Child,
    leader: Option<aida_core::proc_identity::ProcIdentity>,
    journal_dir: PathBuf,
}

impl Pull {
    // The leader remains waitable until signalling finishes under PULL.
    // WNOWAIT leaves its PID reserved even when it exits during cleanup.
    fn exited(&self) -> std::io::Result<bool> {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes into info and observes only this child.
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, self.child.id(), &mut info, flags) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { info.si_pid() } != 0)
    }

    fn signal(&self, signal: libc::c_int) -> Result<()> {
        use aida_core::proc_identity::ProcIdentity;
        let pgid = self.child.id() as libc::pid_t;
        if self.leader.is_none() || ProcIdentity::capture_child(&self.child).ok() != self.leader {
            let message = format!("aida pull group {pgid}: stale journal entry, not signalled");
            let recorded = (|| -> std::io::Result<()> {
                let mut note = tempfile::NamedTempFile::new_in(&self.journal_dir)?;
                writeln!(note, "{message}")?;
                note.as_file().sync_all()?;
                note.persist(self.journal_dir.join("pull-cleanup.log"))?;
                Ok(())
            })();
            if let Err(err) = recorded {
                eprintln!("could not record pull cleanup: {err}");
            }
            anyhow::bail!(message);
        }
        // SAFETY: the matching, unreaped child pins this process group number.
        if unsafe { libc::killpg(pgid, signal) } == -1 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(err.into());
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<std::process::ExitStatus> {
        self.signal(libc::SIGKILL)?;
        let pgid = self.child.id() as libc::pid_t;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                // SAFETY: waitpid only reaps our children in this group.
                let reaped = unsafe { libc::waitpid(-pgid, std::ptr::null_mut(), libc::WNOHANG) };
                if reaped > 0 {
                    continue;
                }
                if reaped == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
                {
                    return Ok(status);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("aida pull group {pgid} still present at cleanup deadline");
    }
}

#[test]
fn pr_train_journal_refuses_reused_pull_group() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let dir = tempfile::tempdir().unwrap();
    let child = std::process::Command::new("/bin/sleep")
        .arg("20")
        .process_group(0)
        .spawn()
        .unwrap();
    let leader = aida_core::proc_identity::ProcIdentity::capture_child(&child).unwrap();
    let mut pull = Pull {
        leader: Some(leader.clone()),
        child,
        journal_dir: dir.path().to_path_buf(),
    };
    // Model a former leader with the same numeric PID, on the same boot.
    pull.leader.as_mut().unwrap().starttime ^= 1;
    let stale = pull.signal(libc::SIGKILL);
    let note = std::fs::read_to_string(dir.path().join("pull-cleanup.log"));
    pull.leader = Some(leader);
    pull.signal(libc::SIGTERM).unwrap();
    assert_eq!(pull.child.wait().unwrap().signal(), Some(libc::SIGTERM));
    let reason = "stale journal entry, not signalled";
    assert!(stale.unwrap_err().to_string().contains(reason));
    assert!(note.unwrap().contains(reason));
}

pub(super) fn post_landing_pull(
    mut cmd: std::process::Command,
    journal_dir: &Path,
    timeout: std::time::Duration,
) -> Result<()> {
    use crate::RetryEtxtbsy;
    use std::os::unix::process::CommandExt;
    struct PullSubreaper;
    impl Drop for PullSubreaper {
        fn drop(&mut self) {
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 0, 0, 0, 0) };
        }
    }
    let _subreaper;
    install_signal_checkpoint()?;
    let start = std::time::Instant::now();
    {
        let mut pull = PULL.lock().unwrap_or_else(|p| p.into_inner());
        anyhow::ensure!(pull.is_none(), "a post-landing pull is already running");
        let mut active: libc::c_int = 0; // PR_GET_CHILD_SUBREAPER writes a c_int.
        let query = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut active, 0, 0, 0) };
        anyhow::ensure!(query == 0 && active == 0, "subreaper busy");
        let set = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
        anyhow::ensure!(set == 0, "cannot enable pull subreaper");
        _subreaper = PullSubreaper;
        let child = cmd
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .spawn_retrying_etxtbsy()?;
        *pull = Some(Pull {
            leader: aida_core::proc_identity::ProcIdentity::capture_child(&child).ok(),
            child,
            journal_dir: journal_dir.to_path_buf(),
        });
    }
    loop {
        {
            let mut pull = PULL.lock().unwrap_or_else(|p| p.into_inner());
            let exited = pull.as_ref().expect("pull owned until exit").exited();
            if !matches!(exited, Ok(false)) || start.elapsed() >= timeout {
                let status = pull.take().unwrap().stop()?;
                if exited? {
                    anyhow::ensure!(status.success(), "aida pull exited with {status}");
                    return Ok(());
                }
                anyhow::bail!("aida pull timed out after {timeout:?}");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn write(dir: &Path, entry: &Entry) -> Result<()> {
    entry.validate()?;
    let path = entry.path(dir);
    let temporary = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(entry)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        File::open(dir)?.sync_all()?;
        note_step(&path, entry);
        // Persist Done before pruning: a crash in between leaves a harmless
        // terminal entry which the next startup also prunes.
        if entry.step == Step::Done {
            std::fs::remove_file(&path)?;
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(temporary);
    result.context("could not persist train intent; forge call refused")
}

/// When a journal entered its current step, kept beside it as
/// `<journal>.step` for `aida pr train --status`. The journal itself is
/// `deny_unknown_fields`, so an older binary could not read a new field
/// there. Advisory only: a failed write never fails the train.
// trace:STORY-2823 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct StepClock {
    pub(super) step: String,
    pub(super) since: String,
}

fn step_clock_path(journal: &Path) -> PathBuf {
    journal.with_extension("step")
}

pub(super) fn step_clock(journal: &Path) -> Option<StepClock> {
    let body = aida_core::seat_clone_detect::read_regular_file(&step_clock_path(journal))?;
    serde_json::from_str(&body).ok()
}

// trace:STORY-2823 | ai:claude
fn note_step(journal: &Path, entry: &Entry) {
    let clock = step_clock_path(journal);
    if entry.step == Step::Done {
        let _ = std::fs::remove_file(clock);
        return;
    }
    let step = entry.step.label();
    if step_clock(journal).is_some_and(|c| c.step == step) {
        return;
    }
    if let Ok(body) = serde_json::to_vec(&StepClock {
        step: step.into(),
        since: chrono::Utc::now().to_rfc3339(),
    }) {
        // trace:STORY-2823 | ai:codex
        let temporary = journal.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let _ = std::fs::write(&temporary, body).and_then(|()| std::fs::rename(&temporary, &clock));
        let _ = std::fs::remove_file(temporary);
    }
}

/// The process holding the run lock, written into the lock file so
/// `aida pr train --status` can name the driver. Advisory only: the lock,
/// not this record, serializes trains.
// trace:STORY-2823 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct DriverRecord {
    pub(super) holder: aida_core::proc_identity::HolderRecord,
    pub(super) since: String,
    // Status evidence only; controllers may be subreapers, which cannot be holders.
    // trace:BUG-2622 | ai:codex
    #[serde(default)]
    pub(super) controller: Option<aida_core::proc_identity::ProcIdentity>,
}

/// This process as a driver record. Identities are read before the lock
/// file is opened: the lock handle is inherited by any
/// child forked while it is open, so nothing slow may run in that window.
fn driver_record_for_self() -> Option<Vec<u8>> {
    static HOLDER: std::sync::OnceLock<aida_core::proc_identity::HolderRecord> =
        std::sync::OnceLock::new();
    serde_json::to_vec(&DriverRecord {
        holder: HOLDER
            .get_or_init(|| aida_core::proc_identity::HolderRecord::capture(std::process::id()))
            .clone(),
        since: chrono::Utc::now().to_rfc3339(),
        controller: super::ADVISOR_LOOP
            .with(std::cell::Cell::get)
            .then(|| aida_core::proc_identity::ProcIdentity::capture(std::process::id()).ok())
            .flatten(),
    })
    .ok()
}

fn record_driver(mut lock: &File, record: Option<Vec<u8>>) {
    if let Some(body) = record {
        let _ = lock.set_len(0).and_then(|()| lock.write_all(&body));
    }
}

pub(super) fn driver_record(dir: &Path) -> Option<DriverRecord> {
    let body = aida_core::seat_clone_detect::read_regular_file(&dir.join("run.lock"))?;
    serde_json::from_str(&body).ok()
}

/// Whether some process holds the run lock right now, without creating the
/// lock file. The probe takes a shared lock for an instant when nobody
/// holds it. Driver records are advisory and never replace this probe.
// trace:STORY-2823 | ai:claude
pub(super) fn lock_held(dir: &Path) -> Result<bool> {
    use fs2::FileExt;
    let lock = match File::open(dir.join("run.lock")) {
        Ok(lock) => lock,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("could not open the train run lock"),
    };
    // The std inherent method of the same name has another error type.
    match FileExt::try_lock_shared(&lock) {
        Ok(()) => {
            let _ = FileExt::unlock(&lock);
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e).context("could not probe the train run lock"),
    }
}

pub(super) fn activate(dir: &Path, entry: Entry) -> Result<()> {
    save(dir, &entry).map_err(|e| TrainCiUnavailable(format!("{e:#}")))?;
    ACTIVE.with(|a| {
        *a.borrow_mut() = if entry.step == Step::Done {
            None
        } else {
            Some((dir.to_path_buf(), entry))
        };
    });
    Ok(())
}
pub(super) fn clear() {
    ACTIVE.with(|a| *a.borrow_mut() = None);
}
fn update(f: impl FnOnce(&mut Entry)) -> Result<()> {
    ACTIVE.with(|a| {
        let mut active = a.borrow_mut();
        if let Some((dir, entry)) = active.as_mut() {
            f(entry);
            save(dir, entry).map_err(|e| TrainCiUnavailable(format!("{e:#}")))?;
            if entry.step == Step::Done {
                *active = None;
            }
        }
        Ok(())
    })
}
/// Checkpoint even nested reads/polls, preserving the lifecycle intent.
pub(super) fn before(call: &str) -> Result<()> {
    update(|entry| entry.call = call.into())
}
/// Record the train PR the open call just created, before any later call.
// trace:BUG-2789 | ai:claude
pub(super) fn opened(id: u64) -> Result<()> {
    update(|entry| {
        entry.change_id = entry.change_id.or(Some(id));
        entry.call = "train PR opened".into();
    })
}
pub(super) fn member_done(pr: u64) -> bool {
    ACTIVE.with(|a| {
        a.borrow()
            .as_ref()
            .is_some_and(|(_, e)| e.completed_members.contains(&pr))
    })
}
pub(super) fn complete_member(pr: u64) -> Result<()> {
    update(|entry| entry.completed_members.push(pr))
}
pub(super) fn rejected(members: &[Ejected]) -> Result<()> {
    update(|entry| entry.rejected = members.to_vec())
}

// Read-only probe: entries() can retire terminal receipts and requires the lock.
// trace:STORY-2857 | ai:codex
pub(super) fn recovery_needed(dir: &Path) -> Result<bool> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut needed = false;
    for entry in listing {
        needed |= entry?.path().extension().is_some_and(|ext| ext == "json");
    }
    Ok(needed)
}

pub(super) fn entries(dir: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let path = item?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let entry: Entry = serde_json::from_slice(
                &std::fs::read(&path)
                    .with_context(|| format!("could not read train journal {}", path.display()))?,
            )
            .with_context(|| format!("unreadable train journal {}", path.display()))?;
            entry
                .validate()
                .with_context(|| format!("invalid train journal {}", path.display()))?;
            anyhow::ensure!(
                entry.path(dir) == path,
                "train journal filename does not match branch"
            );
            if entry.step == Step::Done {
                // Also collect terminal receipts left by older binaries or a
                // crash after the final durable write but before removal.
                std::fs::remove_file(&path)?;
                let _ = std::fs::remove_file(step_clock_path(&path));
                File::open(dir)?.sync_all()?;
            } else {
                entries.push(entry);
            }
        }
    }
    entries.sort_by(|a, b| a.branch.cmp(&b.branch));
    Ok(entries)
}

// trace:STORY-2401 | ai:codex
#[derive(Debug)]
pub(crate) struct TrainJournalBusy;
impl std::fmt::Display for TrainJournalBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another train owns the train journal; retry when it exits")
    }
}
impl std::error::Error for TrainJournalBusy {}

// trace:BUG-2622 | ai:codex
#[derive(Debug)]
pub(super) struct RunLock(File, PathBuf, std::time::Instant);
#[cfg(all(test, unix))]
thread_local! {
    pub(super) static SIGTERM_TEST_DRIVER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
impl Drop for RunLock {
    fn drop(&mut self) {
        // Still under the lock, so appends never interleave.
        // trace:STORY-3131 | ai:claude
        note_run(&self.1, self.2.elapsed().as_secs());
        // flock belongs to the open file description. Closing our descriptor
        // alone leaves it held when a forked child retains that description.
        *RUN_LOCK.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Permanent sidecar: serializes entire train runs across linked worktrees.
pub(super) fn lock(dir: &Path) -> Result<RunLock> {
    use fs2::FileExt;
    std::fs::create_dir_all(dir)?;
    let record = driver_record_for_self();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("run.lock"))?;
    if let Err(err) = lock.try_lock_exclusive() {
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(TrainJournalBusy.into());
        }
        return Err(err).context("could not lock train journal");
    }
    record_driver(&lock, record);
    // trace:BUG-2789 | ai:claude
    #[cfg(unix)]
    {
        #[cfg(not(test))]
        let install = true;
        // Only the isolated driver child may change process-wide signal handling.
        // trace:TASK-3636 | ai:codex
        #[cfg(test)]
        let install = SIGTERM_TEST_DRIVER.with(std::cell::Cell::get);
        if install {
            install_signal_checkpoint()?;
        }
    }
    *RUN_LOCK.lock().unwrap_or_else(|p| p.into_inner()) = Some(lock.try_clone()?);
    Ok(RunLock(lock, dir.to_path_buf(), std::time::Instant::now()))
}

/// How long past train runs held the lock, newest last, for the
/// landing-drought threshold. Best effort; capped at [`RUN_HISTORY_CAP`].
// trace:STORY-3131 | ai:claude
const RUN_HISTORY: &str = "run-history.jsonl";
const RUN_HISTORY_CAP: usize = 50;

#[derive(Serialize, Deserialize)]
struct RunRecord {
    secs: u64,
}

fn note_run(dir: &Path, secs: u64) {
    let path = dir.join(RUN_HISTORY);
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let Ok(line) = serde_json::to_string(&RunRecord { secs }) else {
        return;
    };
    lines.push(line);
    let keep = &lines[lines.len().saturating_sub(RUN_HISTORY_CAP)..];
    let temporary = dir.join(format!("{RUN_HISTORY}.{}.tmp", uuid::Uuid::new_v4()));
    let body = keep.join("\n") + "\n";
    let _ = std::fs::write(&temporary, body).and_then(|()| std::fs::rename(&temporary, &path));
    let _ = std::fs::remove_file(temporary);
}

/// Seconds each recorded train run held the lock, oldest first.
pub(super) fn run_history(dir: &Path) -> Vec<u64> {
    std::fs::read_to_string(dir.join(RUN_HISTORY))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<RunRecord>(l).ok())
        .map(|r| r.secs)
        .collect()
}

/// A recovery waiting on its train's CI outside every lock: what its
/// re-admitted pass re-validates. It withholds train admission from others
/// and never grants anything. No `.json`/`.step` extension, so journal
/// readers and older binaries ignore it. trace:TASK-3920 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Parked {
    pub(crate) version: u32,
    pub(crate) token: String,
    pub(crate) branch: String,
    pub(crate) change_id: Option<u64>,
    pub(crate) step: String,
    pub(crate) tip: String,
    pub(crate) expected_main: String,
    pub(crate) member_heads: Vec<(u64, String)>,
    pub(crate) owner: aida_core::proc_identity::ProcIdentity,
    /// When the parking pass took admission: its fairness position.
    pub(crate) position: Time,
    pub(crate) parked_at: Time,
    pub(crate) deadline: Time,
    pub(crate) expires_at: Time,
}
type Time = chrono::DateTime<chrono::Utc>;
const PARKED: &str = "recovery.parked";
const PARKED_VERSION: u32 = 1;
/// The longest wait, the longest re-acquire grace, and the intent slack.
const PARK_MAX_LIFETIME: i64 = 3600 + 3600 + 30;

// trace:TASK-3920 | ai:codex
fn v1_record_valid(record: &Parked, now: Time) -> bool {
    let commit_sha = |sha: &str| {
        matches!(sha.len(), 40 | 64)
            && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            && sha.bytes().any(|byte| byte != b'0')
    };
    let suffix = record
        .branch
        .strip_prefix(BRANCH_PREFIX)
        .unwrap_or_default();
    let owner = &record.owner;
    let mut members = std::collections::HashSet::new();
    record.version == PARKED_VERSION
        && uuid::Uuid::parse_str(&record.token).is_ok_and(|id| !id.is_nil())
        && record.change_id.is_some_and(|id| id != 0)
        && record.step == Step::Ci.label()
        && !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && commit_sha(&record.tip)
        && commit_sha(&record.expected_main)
        && !record.member_heads.is_empty()
        && record
            .member_heads
            .iter()
            .all(|(id, head)| *id != 0 && members.insert(*id) && commit_sha(head))
        && owner.pid != 0
        && owner.pid <= i32::MAX as u32
        && owner.pidns_inode != 0
        && owner.starttime != 0
        && uuid::Uuid::parse_str(&owner.boot_id)
            .is_ok_and(|id| !id.is_nil() && id.hyphenated().to_string() == owner.boot_id)
        && (record.parked_at..=record.deadline).contains(&now)
        && coherent_park_times(record)
}

fn coherent_park_times(record: &Parked) -> bool {
    record.position <= record.parked_at
        && record.parked_at <= record.deadline
        && record.deadline <= record.expires_at
        && record.expires_at - record.parked_at <= chrono::Duration::seconds(PARK_MAX_LIFETIME)
}

impl Parked {
    /// Q1 (advisor): a ticketed resume matches by branch, tip and member
    /// heads, only while the car set is exactly the parked one.
    #[cfg_attr(not(test), allow(dead_code))] // the resume (slice 2) calls it
    pub(super) fn matches(&self, entry: &Entry) -> bool {
        let mut cars: Vec<_> = (entry.train.cars.iter())
            .map(|c| (c.member.pr, c.member.head.clone()))
            .collect();
        let mut parked = self.member_heads.clone();
        cars.sort();
        parked.sort();
        entry.branch == self.branch
            && entry.train.tip == self.tip
            && !cars.is_empty()
            && cars == parked
    }
}

const PARKED_BYTES: u64 = 16 * 1024;

fn read_parked(path: &Path) -> Result<Option<String>> {
    match aida_core::seat_clone_detect::read_regular_file_result_with_limit(path, PARKED_BYTES) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<std::str::Utf8Error>()) =>
        {
            Ok(Some(String::new()))
        }
        result => result
            .map(Some)
            .context("the parked recovery record is unreadable"),
    }
}

/// The parked recovery in effect at `now`: unexpired, its owner not dead,
/// and no more than the lifetime left. With `prune` (under the admission
/// serializer) an expired or dead owner's record is removed. Malformed records
/// refuse admission and are pruned after 30 s. Read errors other than NotFound
/// propagate to train admission. trace:TASK-3920 | ai:codex
#[cfg_attr(not(test), allow(dead_code))] // S1b admission reader
pub(super) fn parked(dir: &Path, now: Time, prune: bool) -> Result<Option<Parked>> {
    let path = dir.join(PARKED);
    let Some(body) = read_parked(&path)? else {
        return Ok(None);
    };
    let row = serde_json::from_str::<Parked>(&body).ok().filter(|r| {
        // Validate the saved deadline at park time so re-acquire grace still applies.
        r.parked_at <= now && v1_record_valid(r, r.parked_at)
    });
    let stale = row.as_ref().map_or_else(
        || {
            let modified = std::fs::metadata(&path).and_then(|meta| meta.modified());
            modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() >= 30))
        },
        |row| {
            let dead = aida_core::proc_identity::observe(&row.owner, true);
            row.expires_at <= now || matches!(dead, aida_core::proc_identity::Verdict::Dead(_))
        },
    );
    if stale && prune {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error)?,
            _ => {}
        }
    }
    row.context("invalid parked recovery checkpoint")
        .map(|row| (!stale).then_some(row))
}

/// Persist durably (temporary file, fsync, rename, directory fsync), or
/// with `None` remove the record only while it carries `token`; whether it
/// changed anything. Callers hold the admission serializer.
// trace:TASK-3920 | ai:claude
#[cfg_attr(not(test), allow(dead_code))] // the park point (slice 2) calls it
pub(super) fn park(dir: &Path, record: Option<&Parked>, token: &str) -> Result<bool> {
    let path = dir.join(PARKED);
    let now = chrono::Utc::now();
    let Some(record) = record else {
        let Some(body) = read_parked(&path)? else {
            return Ok(false);
        };
        if serde_json::from_str::<Parked>(&body).is_ok_and(|r| {
            r.parked_at <= now && v1_record_valid(&r, r.parked_at) && r.token == token
        }) {
            std::fs::remove_file(&path)?;
            File::open(dir)?.sync_all()?;
            return Ok(true);
        }
        return Ok(false);
    };
    anyhow::ensure!(
        v1_record_valid(record, now),
        "invalid parked recovery checkpoint"
    );
    let bytes = serde_json::to_vec_pretty(record)?;
    anyhow::ensure!(
        bytes.len() as u64 <= PARKED_BYTES,
        "parked recovery record exceeds 16 KiB"
    );
    std::fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        Ok(File::open(dir)?.sync_all()?)
    })();
    let _ = std::fs::remove_file(temporary);
    result
        .context("could not persist the parked recovery record")
        .map(|()| true)
}

impl ForgeRails<'_> {
    pub(super) fn with_journal(mut self, dir: &Path) -> Self {
        self.journal_dir = Some(dir.to_path_buf());
        self._journal_scope = Some(Scope);
        self
    }
    pub(super) fn intent(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
        step: Option<Step>,
    ) -> Result<()> {
        let Some(dir) = &self.journal_dir else {
            return Ok(());
        };
        let path = Entry::new(train.clone(), change.branch.clone()).path(dir);
        let mut entry: Entry = serde_json::from_slice(&std::fs::read(path)?)?;
        anyhow::ensure!(
            entry.train.tip == train.tip && entry.change_id.is_none_or(|id| id == change.id),
            "train journal pin changed"
        );
        entry.change_id = Some(change.id);
        if let Some(step) = step {
            entry.step = step;
        }
        activate(dir, entry)
    }

    /// Reconcile matching unfinished trains before admitting new riders. A
    /// failed read retains the entry and stops admission. Completed mutations
    /// are detected from forge truth, including the call/receipt crash window.
    #[cfg(test)]
    pub(super) fn resume(&mut self) -> Result<Outcome> {
        self.resume_for(None)
    }

    // trace:BUG-2547 | ai:codex
    pub(super) fn resume_for(&mut self, requested: Option<&[u64]>) -> Result<Outcome> {
        let Some(dir) = self.journal_dir.clone() else {
            return Ok(Outcome::default());
        };
        let mut out = Outcome::default();
        for entry in entries(&dir)? {
            if entry.step == Step::Done {
                continue;
            }
            if requested.is_some_and(|prs| !entry.matches(prs)) {
                eprintln!("Skipping retained train journal {}: member PR set differs from requested PRs; starting fresh. Use `aida pr train --abandon {}` to discard it.", entry.path(&dir).display(), entry.path(&dir).file_name().unwrap().to_string_lossy());
                continue;
            }
            activate(&dir, entry.clone())?;
            before("recover train")?;
            let (change, state) = self.ports.recover_change(&entry)?;
            self.intent(&change, &entry.train, None)?;
            self.opened.push((entry.train.tip.clone(), change.clone()));
            self.built.insert(change.id, entry.train.clone());
            self.live.push(change.clone());
            before("confirm recovered landing")?;
            match self.ports.confirm_not_landed(&change, &entry.train) {
                crate::forge_observed::Confirmed::Positive => {
                    self.finish_landed(&change, &entry.train)?;
                    out.landed.extend(
                        self.landed_on_main
                            .iter()
                            .filter(|(pr, _)| entry.train.cars.iter().any(|c| c.member.pr == *pr))
                            .cloned(),
                    );
                }
                crate::forge_observed::Confirmed::Unconfirmed => anyhow::bail!(
                    "train PR #{} recovery unconfirmed; members retained",
                    change.id
                ),
                crate::forge_observed::Confirmed::Negative => {
                    if matches!(entry.step, Step::Members) {
                        anyhow::bail!(
                            "journaled landing disagrees with forge truth; members retained"
                        );
                    }
                    if let Step::Retire { why } = &entry.step {
                        // The journal remembers the decision, not permission to
                        // eject a member whose live policy/head has changed.
                        let mut fresh_rejections = Vec::new();
                        for saved in &entry.rejected {
                            let delay = self.ports.confirmation_backoff();
                            let gate = crate::forge_observed::confirm_snapshot(
                                || self.ports.observe_gate(saved.pr),
                                |_| crate::forge_observed::Observed::Known(true),
                                || std::thread::sleep(delay),
                            );
                            match gate {
                                crate::forge_observed::Observed::Known(Err(reason)) => {
                                    fresh_rejections.push(Ejected {
                                        pr: saved.pr,
                                        reason,
                                    });
                                }
                                crate::forge_observed::Observed::Known(Ok(member)) => {
                                    let pinned = entry
                                        .train
                                        .cars
                                        .iter()
                                        .find(|c| c.member.pr == saved.pr)
                                        .context("journal rejection names no train member")?;
                                    if member.head != pinned.member.head {
                                        anyhow::ensure!(
                                            self.ports.confirm_member_head(saved.pr, &member.head),
                                            "recovered member head change unconfirmed"
                                        );
                                        fresh_rejections.push(saved.clone());
                                    }
                                    // A lifted refusal leaves the member eligible
                                    // for the replacement train after retirement.
                                }
                                _ => anyhow::bail!(
                                    "recovered member refusal unconfirmed; members retained"
                                ),
                            }
                        }
                        rejected(&fresh_rejections)?;
                        self.retire(&change, why)?;
                        out.ejected.extend(fresh_rejections);
                    } else if state == crate::forge::ChangeState::Closed {
                        // A closed train did not land; do not replay the close.
                        self.intent(&change, &entry.train, Some(Step::Done))?;
                        self.live.retain(|c| c.id != change.id);
                    } else {
                        // Resume the existing tested head. No second open/push,
                        // and land() still takes the lease and fresh live gates.
                        // Reuse normal waiting, red confirmation and retirement.
                        // A prior green receipt never freezes CI at that result.
                        let verdict = self.test(std::slice::from_ref(&entry.train))?.remove(0);
                        out.ci_runs += 1;
                        if verdict == CiVerdict::Green {
                            match self.land(&entry.train)? {
                                Landing::Landed(_) => out.landed.extend(
                                    self.landed_on_main
                                        .iter()
                                        .filter(|(pr, _)| {
                                            entry.train.cars.iter().any(|c| c.member.pr == *pr)
                                        })
                                        .cloned(),
                                ),
                                Landing::Refused(ejected) => out.ejected.extend(ejected),
                                Landing::Stale => {}
                            }
                        }
                    }
                }
            }
        }
        clear();
        Ok(out)
    }
}
pub(super) struct Scope;
impl Drop for Scope {
    fn drop(&mut self) {
        clear();
    }
}

/// Report reservations without the recovery reader's terminal-file cleanup.
// trace:STORY-2688 | ai:codex
pub(super) fn pr_state_members(dir: &Path) -> Result<Vec<u64>> {
    let mut members = Vec::new();
    for (_, entry) in peek(dir)? {
        members.extend(entry.train.cars.iter().map(|c| c.member.pr).filter(|pr| {
            !entry.completed_members.contains(pr) && !entry.rejected.iter().any(|r| r.pr == *pr)
        }));
    }
    Ok(members)
}

/// Unfinished journals with their paths, in branch order. Read-only: unlike
/// [`entries`] it removes nothing and takes no lock.
// trace:STORY-2688 | ai:codex
// trace:STORY-2823 | ai:claude
pub(super) fn peek(dir: &Path) -> Result<Vec<(PathBuf, Entry)>> {
    peek_snapshot(dir, &|| {})
}

// Running journals include accumulated CI evidence. Allow 16 MiB, matching the
// train evidence ceiling, rather than the 64 KiB seat-marker limit.
// trace:BUG-2595 | ai:codex
pub(super) const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;

// One finite listing; concurrent retirement does not trigger rediscovery.
// trace:STORY-2823 | ai:codex
pub(super) fn peek_snapshot(dir: &Path, after_listing: &dyn Fn()) -> Result<Vec<(PathBuf, Entry)>> {
    const MAX_LISTING: usize = 4096;
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut paths = Vec::new();
    for item in listing.take(MAX_LISTING + 1) {
        paths.push(item?.path());
        anyhow::ensure!(
            paths.len() <= MAX_LISTING,
            "train journal listing exceeds status snapshot budget"
        );
    }
    after_listing();
    let mut found = Vec::new();
    for path in paths {
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let body = match aida_core::seat_clone_detect::read_regular_file_result_with_limit(
            &path,
            MAX_JOURNAL_BYTES,
        ) {
            Ok(body) => body,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "unsafe or unreadable train receipt {} (cap: {} bytes)",
                        path.display(),
                        MAX_JOURNAL_BYTES
                    )
                })
            }
        };
        let entry: Entry = serde_json::from_str(&body)?;
        entry.validate()?;
        anyhow::ensure!(entry.path(dir) == path, "train receipt filename mismatch");
        if entry.step != Step::Done {
            found.push((path, entry));
        }
    }
    found.sort_by(|a, b| a.1.branch.cmp(&b.1.branch));
    Ok(found)
}

// trace:BUG-2547 | ai:codex
pub(super) fn abandon(dir: &Path, name: &str) -> Result<()> {
    anyhow::ensure!(
        Path::new(name).components().count() == 1
            && name.ends_with(".json")
            && !name.starts_with('.'),
        "name a train journal filename, such as <uuid>-1.json"
    );
    let _lock = lock(dir)?;
    let path = dir.join(name);
    let metadata = std::fs::symlink_metadata(&path)?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "train journal must be a regular file"
    );
    std::fs::remove_file(&path)?;
    let _ = std::fs::remove_file(step_clock_path(&path));
    File::open(dir)?.sync_all()?;
    println!(
        "Abandoned local train journal {}; forge PRs and branches are unchanged.",
        path.display()
    );
    Ok(())
}

/// Retire journals whose members have all merged or closed on the forge; a
/// member whose state is unreadable keeps its journal. A dry run lists them.
/// Returns the retired (or retirable) journal filenames.
// trace:BUG-2789 | ai:claude
pub(super) fn sweep(
    dir: &Path,
    dry_run: bool,
    state_of: &dyn Fn(u64) -> Option<crate::forge::ChangeState>,
) -> Result<Vec<String>> {
    let _lock = if dry_run { None } else { Some(lock(dir)?) };
    let mut swept = Vec::new();
    for (path, entry) in peek(dir)? {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let open: Vec<_> = entry
            .train
            .cars
            .iter()
            .map(|c| c.member.pr)
            .filter(|pr| {
                !entry.completed_members.contains(pr)
                    && !matches!(
                        state_of(*pr),
                        Some(crate::forge::ChangeState::Merged | crate::forge::ChangeState::Closed)
                    )
            })
            .collect();
        if !open.is_empty() {
            let open: Vec<_> = open.iter().map(|pr| format!("#{pr}")).collect();
            println!("keep {name}: {} still open or unreadable", open.join(", "));
            continue;
        }
        let train = entry
            .change_id
            .map(|n| format!(" (train PR #{n} left as is)"))
            .unwrap_or_default();
        if dry_run {
            println!("would retire {name}: every member landed or closed{train}");
        } else {
            std::fs::remove_file(&path)?;
            let _ = std::fs::remove_file(step_clock_path(&path));
            println!("retired {name}: every member landed or closed{train}");
        }
        swept.push(name);
    }
    if !dry_run && !swept.is_empty() {
        File::open(dir)?.sync_all()?;
    }
    Ok(swept)
}

// trace:BUG-2622 | ai:codex
#[cfg(test)]
mod run_lock_tests {
    use super::*;

    // trace:TASK-3128 | ai:codex
    #[test]
    fn task3128_retained_description_does_not_delay_or_release_successor_lock() {
        use fs2::FileExt;

        let dir = tempfile::tempdir().unwrap();
        let first = lock(dir.path()).unwrap();
        // dup shares the open file description just as fork does, without
        // timing-dependent concurrent spawns in the threaded test runner.
        let retained = first.0.try_clone().unwrap();
        drop(first);
        let successor = lock(dir.path()).unwrap();
        assert!(lock_held(dir.path()).unwrap());
        drop(retained);
        assert!(lock_held(dir.path()).unwrap());
        let error = lock(dir.path()).unwrap_err();
        assert!(error.downcast_ref::<TrainJournalBusy>().is_some());
        drop(successor);

        // Positive control: closing a bare File really does retain flock
        // ownership through its duplicate. The guard's explicit unlock is
        // what makes immediate reacquisition above safe.
        let bare = File::open(dir.path().join("run.lock")).unwrap();
        bare.try_lock_exclusive().unwrap();
        let retained = bare.try_clone().unwrap();
        drop(bare);
        assert!(lock_held(dir.path()).unwrap());
        // Release explicitly here too: another test thread may fork while
        // the control is open, retaining an additional description.
        FileExt::unlock(&retained).unwrap();
        drop(retained);
        assert!(lock(dir.path()).is_ok());
    }

    #[test]
    fn bug2622_pass_releases_lock_even_with_an_inherited_description() {
        let dir = tempfile::tempdir().unwrap();
        for fail in [false, true] {
            let mut retained = None;
            let result = (|| -> Result<()> {
                let pass = lock(dir.path())?;
                retained = Some(pass.0.try_clone()?);
                assert!(lock(dir.path()).is_err());
                if fail {
                    anyhow::bail!("gate refused");
                }
                Ok(())
            })();
            assert_eq!(result.is_err(), fail);
            assert!(!lock_held(dir.path()).unwrap());
            let path = dir.path().join("closed-1.json");
            std::fs::write(&path, "closed journal").unwrap();
            abandon(dir.path(), "closed-1.json").unwrap();
            assert!(!path.exists());
            drop(retained);
        }
    }
}

#[cfg(test)]
// trace:TASK-3920 | ai:codex
mod task3920_parked_tests {
    use super::*;

    fn live() -> Parked {
        test_parked(
            aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap(),
            0,
            60,
        )
    }

    #[test]
    fn dead_owner_is_stale_and_foreign_owner_holds_until_expiry() {
        use aida_core::proc_identity::{observe, Verdict};

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join(PARKED);
        let mut row = live();
        let now = row.parked_at;
        let owner = row.owner.clone();

        // A different start time at our own live PID is a known-dead identity.
        row.owner.starttime ^= 1;
        assert!(matches!(observe(&row.owner, true), Verdict::Dead(_)));
        assert!(park(dir, Some(&row), "").unwrap());
        let body = std::fs::read(&path).unwrap();
        assert_eq!(parked(dir, now, false).unwrap(), None);
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert_eq!(parked(dir, now, true).unwrap(), None);
        assert!(!path.exists());

        row.owner = owner;
        row.owner.pidns_inode += 1;
        assert!(matches!(
            observe(&row.owner, true),
            Verdict::ForeignUnknown(_)
        ));
        assert!(park(dir, Some(&row), "").unwrap());
        assert_eq!(parked(dir, now, true).unwrap(), Some(row.clone()));
        assert_eq!(parked(dir, row.expires_at, true).unwrap(), None);
        assert!(!path.exists());
    }

    #[test]
    fn malformed_bytes_and_contradictory_times_follow_grace() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join(PARKED);
        let row = live();
        let second = chrono::Duration::seconds(1);
        assert!(park(dir, Some(&row), "").unwrap());
        let original = std::fs::read(&path).unwrap();
        let elapsed = test_parked(row.owner.clone(), 2, -1);
        assert!(park(dir, Some(&elapsed), "").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let mut short_expiry = row.clone();
        short_expiry.expires_at = row.parked_at + second;
        let mut late_position = row.clone();
        late_position.position = row.parked_at + second;
        let mut future_park = row.clone();
        future_park.parked_at = row.parked_at + second;
        let mut early_deadline = row.clone();
        early_deadline.deadline = row.parked_at - second;
        let mut long_lifetime = row.clone();
        long_lifetime.expires_at = row.parked_at + chrono::Duration::seconds(PARK_MAX_LIFETIME + 1);
        for (case, body) in [
            ("invalid UTF-8", vec![0xff]),
            (
                "expiry before deadline",
                serde_json::to_vec(&short_expiry).unwrap(),
            ),
            (
                "position after park",
                serde_json::to_vec(&late_position).unwrap(),
            ),
            (
                "park in the future",
                serde_json::to_vec(&future_park).unwrap(),
            ),
            (
                "deadline before park",
                serde_json::to_vec(&early_deadline).unwrap(),
            ),
            (
                "lifetime exceeds cap",
                serde_json::to_vec(&long_lifetime).unwrap(),
            ),
        ] {
            std::fs::write(&path, body).unwrap();
            assert!(parked(dir, row.parked_at, true).is_err(), "{case}");
            File::open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
            assert!(parked(dir, row.parked_at, true).is_err(), "{case}");
            assert!(!path.exists(), "{case}");
        }
        std::fs::create_dir(&path).unwrap();
        assert!(parked(dir, row.parked_at, true).is_err());
        assert!(park(dir, None, &row.token).is_err());
    }

    fn assert_malformed_checkpoint(mutate: impl FnOnce(&mut Parked)) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join(PARKED);
        let live = live();
        let now = live.parked_at;
        assert!(park(dir, Some(&live), "").unwrap());
        let original = std::fs::read(&path).unwrap();
        let mut malformed = live;
        mutate(&mut malformed);

        let error = park(dir, Some(&malformed), "").unwrap_err();
        assert_eq!(error.to_string(), "invalid parked recovery checkpoint");
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let body = serde_json::to_vec(&malformed).unwrap();
        std::fs::write(&path, &body).unwrap();
        assert!(parked(dir, now, true).is_err());
        assert!(!park(dir, None, &malformed.token).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), body);

        File::open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(parked(dir, now, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert!(parked(dir, now, true).is_err());
        assert!(!path.exists());
    }

    // trace:TASK-3920 | ai:codex
    #[test]
    fn invalid_checkpoint_field_values_refuse_all_paths() {
        use serde_json::{json, Value};
        for (field, value) in [
            ("/change_id", Value::Null),
            ("/change_id", json!(0)),
            ("/member_heads/1/0", json!(0)),
            ("/member_heads/1/0", json!(11)),
            ("/owner/pid", json!(0)),
            ("/owner/pid", json!(u32::MAX)),
            ("/owner/pidns_inode", json!(0)),
            ("/owner/starttime", json!(0)),
            ("/owner/boot_id", json!("0")),
            ("/owner/boot_id", json!(uuid::Uuid::nil().to_string())),
            ("/token", json!(uuid::Uuid::nil().to_string())),
        ] {
            assert_malformed_checkpoint(|row| {
                let mut body = serde_json::to_value(&*row).unwrap();
                *body.pointer_mut(field).unwrap() = value;
                *row = serde_json::from_value(body).unwrap();
            });
        }
    }

    // trace:TASK-3920 | ai:codex
    #[test]
    fn missing_or_unparseable_checkpoint_fields_refuse_admission() {
        let temp = tempfile::tempdir().unwrap();
        let row = live();
        let body = serde_json::to_value(&row).unwrap();
        for parent in ["", "/owner"] {
            for field in body.pointer(parent).unwrap().as_object().unwrap().keys() {
                let mut missing = body.clone();
                missing
                    .pointer_mut(parent)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove(field);
                let mut invalid = body.clone();
                *invalid.pointer_mut(&format!("{parent}/{field}")).unwrap() =
                    serde_json::Value::Null;
                for record in [missing, invalid] {
                    std::fs::write(temp.path().join(PARKED), record.to_string()).unwrap();
                    assert!(
                        parked(temp.path(), row.parked_at, false).is_err(),
                        "{parent}/{field}"
                    );
                }
            }
        }
    }

    #[test]
    fn empty_token_is_malformed() {
        assert_malformed_checkpoint(|row| row.token.clear());
    }

    #[test]
    fn non_uuid_token_is_malformed() {
        assert_malformed_checkpoint(|row| row.token = "not-a-uuid".into());
    }

    #[test]
    fn open_checkpoint_is_malformed() {
        assert_malformed_checkpoint(|row| row.step = Step::Open.label().into());
    }

    #[test]
    fn gate_checkpoint_is_malformed() {
        assert_malformed_checkpoint(|row| row.step = Step::Gate.label().into());
    }

    #[test]
    fn missing_member_heads_are_malformed() {
        assert_malformed_checkpoint(|row| row.member_heads.clear());
        for head in ["", "1234567890", "b5e45d4a-4ae8-49c0-b19c-a5d5b767ef13"] {
            assert_malformed_checkpoint(|row| row.member_heads[1].1 = head.into());
        }
        assert_malformed_checkpoint(|row| row.branch.clear());
        assert_malformed_checkpoint(|row| row.branch = "train/abc-1/extra".into());
        assert_malformed_checkpoint(|row| row.tip.clear());
        assert_malformed_checkpoint(|row| row.expected_main.clear());
        assert_malformed_checkpoint(|row| row.position = row.deadline);
        assert_malformed_checkpoint(|row| {
            row.expires_at = row.parked_at + chrono::Duration::seconds(PARK_MAX_LIFETIME + 1);
        });
    }

    #[test]
    fn live_future_version_refuses_read_only_probe() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join(PARKED);
        let mut row = live();
        assert!(park(dir, Some(&row), "").unwrap());
        assert_eq!(
            parked(dir, row.parked_at, false).unwrap(),
            Some(row.clone())
        );
        let original = std::fs::read(&path).unwrap();

        row.version += 1;
        assert!(park(dir, Some(&row), "").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let body = serde_json::to_vec(&row).unwrap();
        std::fs::write(&path, &body).unwrap();
        assert!(parked(dir, row.parked_at, false).is_err());
        assert!(!park(dir, None, &row.token).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), body);
    }

    #[test]
    fn oversized_on_disk_record_refuses_read_and_matching_unpark() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join(PARKED);
        let row = live();
        let mut body = serde_json::to_vec(&row).unwrap();
        // JSON permits trailing whitespace, so the complete record still parses.
        body.resize(16 * 1024 + 1, b' ');
        std::fs::write(&path, &body).unwrap();

        assert!(parked(dir, row.parked_at, true).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert!(park(dir, None, &row.token).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), body);
    }

    #[test]
    fn exact_size_limit_round_trips_and_oversize_preserves_slot() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut row = live();
        let padding = PARKED_BYTES as usize - serde_json::to_vec_pretty(&row).unwrap().len();
        row.branch.push_str(&"a".repeat(padding));
        park(dir, Some(&row), "").unwrap();
        let mut large = row.clone();
        large.branch.push('b');
        assert!(park(dir, Some(&large), "").is_err());
        assert_eq!(parked(dir, row.parked_at, true).unwrap(), Some(row.clone()));
        assert!(park(dir, None, &row.token).unwrap());
        park(dir, Some(&row), "").unwrap();
        assert_eq!(parked(dir, row.expires_at, true).unwrap(), None);
        assert!(!dir.join(PARKED).exists());
    }

    /// Q1: a parked record matches its entry only with the exact car set and
    /// heads; it is read by no journal reader and removed only by its token.
    // trace:TASK-3920 | ai:claude
    #[test]
    fn task3920_parked_matches_exact_cars_and_unparks_by_token() {
        let entry = |prs: &[u64]| {
            let cars = prs.iter().map(|pr| Car {
                member: Member {
                    pr: *pr,
                    head: format!("{pr:040}"),
                    ..Default::default()
                },
                commit: String::new(),
                patch_id: String::new(),
                row_merged: Vec::new(),
            });
            let (base, tip, dropped) = ("b".repeat(40), "c".repeat(40), Vec::new());
            Entry::new(
                Built {
                    base,
                    tip,
                    cars: cars.collect(),
                    dropped,
                    regen: None,
                    regen_refused: None,
                },
                "train/abc-1".into(),
            )
        };
        let me = aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
        let (parked, now) = (test_parked(me, 0, 60), chrono::Utc::now());
        assert!(parked.matches(&entry(&[12, 11])));
        assert!(!parked.matches(&entry(&[11])), "a member removed");
        assert!(!parked.matches(&entry(&[11, 12, 13])), "a member added");
        let mut moved = entry(&[11, 12]);
        moved.train.cars[0].member.head = "f".repeat(40);
        assert!(!parked.matches(&moved), "a member head moved");
        let mut wrong_branch = entry(&[11, 12]);
        wrong_branch.branch = "train/abc-2".into();
        assert!(!parked.matches(&wrong_branch), "the journal branch differs");
        let mut wrong_tip = entry(&[11, 12]);
        wrong_tip.train.tip = "d".repeat(40);
        assert!(!parked.matches(&wrong_tip), "the train tip differs");
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(park(dir, Some(&parked), "").unwrap());
        assert_eq!(super::parked(dir, now, true).unwrap(), Some(parked.clone()));
        assert!(!recovery_needed(dir).unwrap() && entries(dir).unwrap().is_empty());
        assert!(!park(dir, None, "another token").unwrap());
        assert!(park(dir, None, &parked.token).unwrap());
        assert_eq!(super::parked(dir, now, true).unwrap(), None);
    }
}
