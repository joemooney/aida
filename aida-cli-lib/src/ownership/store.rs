//! Ownership record storage (STORY-2325 PR-B).
//!
//! One record per work key at `<main worktree>/.aida/ownership/<kind>/<key>.json`.
//! Every write takes the permanent `.aida/ownership/.lock` (never unlinked, so
//! two writers can never lock different inodes), re-reads the record, checks
//! the caller's expected generation, writes the new record atomically with
//! the generation bumped by one, and appends one line to
//! `.aida/ownership/journal.jsonl`. A lost race refuses and never overwrites.
//! A contained process is refused before it touches the directory.
//!
//! The directory lives on the main worktree only: sibling worktrees resolve
//! it through git's common dir, the same way seat occupancy does.
//!
//! trace:STORY-2325 | ai:claude

use super::types::{Ownership, WorkKey};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The directory under `.aida/`.
// trace:STORY-2325 | ai:claude
pub(crate) const DIR: &str = "ownership";
const LOCK_FILE: &str = ".lock";
const JOURNAL_FILE: &str = "journal.jsonl";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(20);

/// A lock wait expired or the caller's deadline passed before publication.
// trace:BUG-2863 | ai:codex
#[derive(Debug)]
pub(crate) struct WaitExpired(String);

impl std::fmt::Display for WaitExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a writer expects to find before it writes.
// trace:STORY-2325 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expect {
    /// Whatever is there (the transition itself decides from the current
    /// record, read under the lock).
    Any,
    /// No record yet.
    Absent,
    /// Exactly this generation.
    Generation(u64),
}

/// One journal line: every committed write, in order.
// trace:STORY-2325 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct JournalEntry {
    pub at: DateTime<Utc>,
    pub op: String,
    pub key: WorkKey,
    pub from_generation: Option<u64>,
    pub to_generation: u64,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Redo batch retained across process exits. Once published, every reader completes this batch under
/// the same lock before returning any records. A journal offset and new lines
/// make partial append recovery idempotent with work bounded by batch size.
// trace:STORY-2325 | ai:codex
#[derive(Serialize, Deserialize)]
struct PendingBatch {
    records: Vec<Ownership>,
    journal: String,
    #[serde(default)]
    journal_offset: Option<u64>,
}

/// The next record for one key, from its current one; `None` = no change.
// trace:STORY-2325 | ai:claude
pub(crate) type Transition<'a> =
    Box<dyn FnOnce(Option<&Ownership>) -> Option<(Ownership, Option<String>)> + 'a>;

/// One key's write inside [`OwnershipStore::update_all`].
// trace:STORY-2325 | ai:claude
pub(crate) struct Step<'a> {
    pub key: WorkKey,
    pub op: String,
    pub expect: Expect,
    pub transition: Transition<'a>,
}

fn check_expect(path: &Path, expect: Expect, have: Option<u64>) -> Result<()> {
    match (expect, have) {
        (Expect::Any, _) | (Expect::Absent, None) => Ok(()),
        (Expect::Generation(want), Some(got)) if want == got => Ok(()),
        (Expect::Absent, Some(got)) => bail!(
            "the ownership record {} already exists (generation {got}); nothing was written",
            path.display()
        ),
        (Expect::Generation(want), got) => bail!(
            "the ownership record {} changed (expected generation {want}, found {}); \
             nothing was written",
            path.display(),
            got.map_or_else(|| "none".to_string(), |g| g.to_string())
        ),
    }
}

/// The outcome of one committed write.
// trace:STORY-2325 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Committed {
    pub record: Ownership,
    pub note: Option<String>,
}

// trace:STORY-2325 | ai:claude
pub(crate) struct OwnershipStore {
    dir: PathBuf,
    until: Option<Instant>,
}

impl OwnershipStore {
    /// The store for the repository containing `start`, rooted at its main
    /// worktree. `Ok(None)` outside any repository.
    // trace:STORY-2325 | ai:claude
    pub(crate) fn for_project(start: &Path) -> Result<Option<Self>> {
        Ok(crate::seat_occupancy::store::main_worktree_root_opt(start)?
            .map(|root| Self::at(root.join(".aida").join(DIR))))
    }

    /// A store at an explicit directory (tests).
    pub(crate) fn at(dir: impl Into<PathBuf>) -> Self {
        OwnershipStore {
            dir: dir.into(),
            until: None,
        }
    }

    /// Bound lock waits and the start of publication. Published batches
    /// are always replayed under the lock.
    // trace:BUG-2863 | ai:codex
    pub(crate) fn until(mut self, until: Option<Instant>) -> Self {
        self.until = until;
        self
    }

    fn in_time(&self) -> Result<()> {
        if self.until.is_some_and(|until| Instant::now() >= until) {
            let why = "the deadline for this ownership access passed";
            return Err(anyhow::Error::msg(WaitExpired(why.into())));
        }
        Ok(())
    }

    /// A lock won late is dropped. A real lock error survives expiry.
    // trace:BUG-2863 | ai:codex
    pub(super) fn checked(&self, locked: std::io::Result<()>) -> Result<std::io::Result<()>> {
        if !matches!(&locked, Err(e) if !aida_core::file_lock::is_lock_contended(e)) {
            self.in_time()?;
        }
        Ok(locked)
    }

    fn poll_lock(&self) -> Result<()> {
        let wait = self.until.map_or(LOCK_POLL, |until| {
            LOCK_POLL.min(until.saturating_duration_since(Instant::now()))
        });
        std::thread::sleep(wait);
        self.in_time()
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL_FILE)
    }

    /// The file one key's record lives in.
    // trace:STORY-2325 | ai:claude
    pub(crate) fn path_for(&self, key: &WorkKey) -> PathBuf {
        let (kind, name) = file_name(key);
        self.dir.join(kind).join(format!("{name}.json"))
    }

    /// The record for `key`, or `None`. A malformed record is an error: it
    /// fails closed instead of reading as free.
    // trace:STORY-2325 | ai:claude
    pub(crate) fn load(&self, key: &WorkKey) -> Result<Option<Ownership>> {
        if !self.dir.exists() {
            return Ok(None);
        }
        let _lock = self.read_lock()?;
        self.recover()?;
        read_record(&self.path_for(key))
    }

    /// Advisory read of one atomically replaced record. A pending batch is unreadable.
    // trace:STORY-2901 | ai:codex
    pub(crate) fn peek_record(&self, key: &WorkKey) -> Result<Option<Ownership>> {
        use std::io::ErrorKind::NotFound;
        let path = self.path_for(key);
        for dir in [self.dir.parent(), Some(&self.dir), path.parent()]
            .into_iter()
            .flatten()
        {
            match std::fs::symlink_metadata(dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => bail!("ownership directory {} is unsafe", dir.display()),
                Err(error) if error.kind() == NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        let check_pending = || match std::fs::symlink_metadata(self.dir.join(".pending.json")) {
            Err(error) if error.kind() == NotFound => Ok(()),
            Err(error) => Err(error.into()),
            Ok(_) => bail!("ownership batch is pending"),
        };
        check_pending()?;
        let body = aida_core::seat_clone_detect::read_regular_file_result(&path);
        check_pending()?;
        match body {
            Ok(body) => {
                let record: Ownership = serde_json::from_str(&body)?;
                anyhow::ensure!(&record.key == key, "ownership record key mismatch");
                Ok(Some(record))
            }
            Err(error) if error.kind() == NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Read exactly the operator's kind/file-stem, without scanning unrelated records.
    // trace:STORY-2325 | ai:codex
    pub(crate) fn load_named(&self, name: &str) -> Result<Option<Ownership>> {
        let (kind, stem) = name.split_once('/').context("expected kind/file-stem")?;
        anyhow::ensure!(
            KINDS.contains(&kind)
                && !stem.is_empty()
                && stem
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                && stem != "."
                && stem != "..",
            "invalid ownership key {name}"
        );
        let _lock = self.read_lock()?;
        self.recover()?;
        let record = read_record(&self.dir.join(kind).join(format!("{stem}.json")))?;
        if let Some(record) = &record {
            let (actual_kind, actual_stem) = file_name(&record.key);
            anyhow::ensure!(
                actual_kind == kind && actual_stem == stem,
                "ownership key does not match its file: {name}"
            );
        }
        Ok(record)
    }

    /// Every record, sorted by key. A malformed record is reported by path
    /// beside the readable ones.
    // trace:STORY-2325 | ai:claude
    pub(crate) fn list(&self) -> (Vec<Ownership>, Vec<(PathBuf, String)>) {
        if !self.dir.exists() {
            return (Vec::new(), Vec::new());
        }
        let _lock = match self.read_lock().and_then(|lock| {
            self.recover()?;
            Ok(lock)
        }) {
            Ok(lock) => lock,
            Err(e) => return (Vec::new(), vec![(self.dir.clone(), format!("{e:#}"))]),
        };
        let mut good = Vec::new();
        let mut bad = Vec::new();
        for kind in KINDS {
            let directory = self.dir.join(kind);
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    bad.push((directory, e.to_string()));
                    continue;
                }
            };
            for entry in entries {
                let path = match entry {
                    Ok(entry) => entry.path(),
                    Err(e) => {
                        bad.push((directory.clone(), e.to_string()));
                        continue;
                    }
                };
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                match read_record(&path) {
                    Ok(Some(rec)) => good.push(rec),
                    Ok(None) => {}
                    Err(e) => bad.push((path, format!("{e:#}"))),
                }
            }
        }
        good.sort_by(|a, b| a.key.cmp(&b.key));
        bad.sort();
        (good, bad)
    }

    /// The one write path, for one key. See [`OwnershipStore::update_all`].
    // trace:STORY-2325 | ai:claude
    pub(crate) fn update(
        &self,
        key: &WorkKey,
        op: &str,
        expect: Expect,
        transition: impl FnOnce(Option<&Ownership>) -> Option<(Ownership, Option<String>)>,
    ) -> Result<Option<Committed>> {
        let mut out = self.update_all(vec![Step {
            key: key.clone(),
            op: op.to_string(),
            expect,
            transition: Box::new(transition),
        }])?;
        Ok(out.pop().flatten())
    }

    /// The write path. Under the ownership lock: read every step's current
    /// record and check its `expect`, ask each `transition` for the next
    /// record (`None` = no change), and only when every step passed, commit
    /// each changed record with its generation bumped by one and journal it.
    ///
    /// All records and the journal are serialized before the redo batch
    /// is published. Readers recover any interrupted batch before exposing data.
    /// An error after publication retains the batch for recovery; it never makes
    /// a partial batch available through load/list. Contained writers refuse.
    // trace:STORY-2325 | ai:codex
    pub(crate) fn update_all(&self, steps: Vec<Step<'_>>) -> Result<Vec<Option<Committed>>> {
        self.update_all_checked(steps, || Ok(()))
    }

    /// The checked action runs under the lock after all expectations and staging,
    /// before publication. Handoff uses it to verify and detach its own HEAD.
    // trace:STORY-2325 | ai:codex
    pub(crate) fn update_all_checked(
        &self,
        steps: Vec<Step<'_>>,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<Option<Committed>>> {
        if crate::session::process_contained() {
            bail!(
                "a contained seat never writes the ownership records; \
                 the host process that launched it records them"
            );
        }
        let _lock = self.lock(LOCK_TIMEOUT)?;
        self.recover()?;
        let mut seen = std::collections::BTreeSet::new();
        let mut planned = Vec::with_capacity(steps.len());
        for step in steps {
            let path = self.path_for(&step.key);
            if !seen.insert(path.clone()) {
                bail!("duplicate ownership key in batch");
            }
            let current = read_record(&path)?;
            let have = current.as_ref().map(|r| r.generation);
            check_expect(&path, step.expect, have)?;
            let next = (step.transition)(current.as_ref());
            if let Some((rec, _)) = &next {
                if rec.key != step.key {
                    bail!("an ownership transition for one key returned a record for another");
                }
            }
            planned.push((step.key, step.op, path, have, next));
        }
        // Stage only this batch's lines. The saved byte offset makes replay
        // idempotent after a partial append, without rereading the old journal.
        let journal_offset = match std::fs::metadata(self.journal_path()) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e).context("reading ownership journal size"),
        };
        if journal_offset > 0 {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = File::open(self.journal_path())?;
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last != [b'\n'] {
                bail!("ownership journal has an incomplete line");
            }
        }
        let mut journal = String::new();
        let mut records = Vec::new();
        let mut out = Vec::with_capacity(planned.len());
        for (key, op, path, have, next) in planned {
            let Some((mut next, note)) = next else {
                out.push(None);
                continue;
            };
            next.generation = have.map_or(1, |g| g + 1);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            // Validate destination types before the commit point. A directory or
            // symlink cannot be replaced as if it were a record.
            check_destination(&path)?;
            records.push(next.clone());
            let entry = JournalEntry {
                at: Utc::now(),
                op,
                key,
                from_generation: have,
                to_generation: next.generation,
                pid: std::process::id(),
                note: note.clone(),
            };
            journal.push_str(&serde_json::to_string(&entry)?);
            journal.push('\n');
            out.push(Some(Committed { record: next, note }));
        }
        check_destination(&self.journal_path())?;
        let batch = PendingBatch {
            records,
            journal,
            journal_offset: Some(journal_offset),
        };
        let body = serde_json::to_string(&batch)?;
        check()?;
        self.in_time()?;
        aida_core::write_atomic(&self.dir.join(".pending.json"), body)?;
        self.recover()
            .context("ownership batch committed; recovery required before reading")?;
        Ok(out)
    }

    /// Every journal line, oldest first. Unreadable lines are skipped.
    // trace:STORY-2325 | ai:claude
    pub(crate) fn journal(&self) -> Vec<JournalEntry> {
        let Ok(_lock) = self.read_lock() else {
            return Vec::new();
        };
        if self.recover().is_err() {
            return Vec::new();
        }
        std::fs::read_to_string(self.journal_path())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Replay only under the ownership lock. A committed batch is retained on
    /// any error so readers refuse instead of seeing a partially applied state.
    // trace:STORY-2325 | ai:codex
    pub(super) fn recover(&self) -> Result<()> {
        let path = self.dir.join(".pending.json");
        let body = match std::fs::read(&path) {
            Ok(body) => body,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).context("reading pending ownership batch"),
        };
        if crate::session::process_contained() {
            bail!("ownership recovery requires the host; records retained");
        }
        let batch: PendingBatch = serde_json::from_slice(&body)?;
        for record in batch.records {
            let target = self.path_for(&record.key);
            check_destination(&target)?;
            std::fs::create_dir_all(target.parent().unwrap())?;
            aida_core::write_atomic(&target, serde_json::to_string_pretty(&record)? + "\n")?;
        }
        check_destination(&self.journal_path())?;
        if let Some(offset) = batch.journal_offset {
            use std::io::{Seek, SeekFrom, Write};
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(self.journal_path())?;
            anyhow::ensure!(
                file.metadata()?.len() >= offset,
                "ownership journal shrank before recovery"
            );
            file.set_len(offset)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(batch.journal.as_bytes())?;
            file.sync_all()?;
        } else {
            // Recover a pending batch staged by the previous CLI version.
            aida_core::write_atomic(&self.journal_path(), batch.journal)?;
        }
        std::fs::remove_file(path)?;
        Ok(())
    }

    // Read-only handles never create a directory or lock file in a contained
    // seat. Existing permanent locks serialize reads with host writers.
    // trace:STORY-2325 | ai:codex
    fn read_lock(&self) -> Result<File> {
        let contained = crate::session::process_contained();
        let file = OpenOptions::new()
            .read(true)
            .write(!contained)
            .create(!contained)
            .truncate(false)
            .open(self.dir.join(LOCK_FILE))?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match self.checked(FileExt::try_lock_shared(&file))? {
                Ok(()) => {
                    if !self.dir.join(".pending.json").try_exists()? {
                        return Ok(file);
                    }
                    anyhow::ensure!(
                        !contained,
                        "ownership recovery requires the host; records retained"
                    );
                    // Never upgrade in place: competing readers may also need
                    // recovery. Reacquire exclusively, then replay/recheck.
                    FileExt::unlock(&file)?;
                    drop(file);
                    let lock = self.lock(LOCK_TIMEOUT)?;
                    self.recover()?;
                    return Ok(lock);
                }
                Err(e)
                    if aida_core::file_lock::is_lock_contended(&e) && Instant::now() < deadline =>
                {
                    self.poll_lock()?
                }
                Err(e) if aida_core::file_lock::is_lock_contended(&e) => {
                    return Err(e)
                        .context(WaitExpired("locking ownership evidence for reading".into()));
                }
                Err(e) => return Err(e).context("locking ownership evidence for reading"),
            }
        }
    }

    pub(super) fn lock(&self, timeout: Duration) -> Result<File> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let path = self.dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.checked(file.try_lock_exclusive())? {
                Ok(()) => return Ok(file),
                Err(e) if aida_core::file_lock::is_lock_contended(&e) => {
                    if Instant::now() >= deadline {
                        return Err(anyhow::Error::msg(WaitExpired(format!(
                            "the ownership lock {} is held by another writer; waited {}s",
                            path.display(),
                            timeout.as_secs()
                        ))));
                    }
                    self.poll_lock()?;
                }
                Err(e) => return Err(e).with_context(|| format!("locking {}", path.display())),
            }
        }
    }
}

const KINDS: [&str; 5] = ["spec", "change", "train", "review", "mail"];

/// `(kind directory, file stem)` for a key. Every stem is built from
/// `[A-Za-z0-9._-]` only, so no key can name a path outside its directory.
// trace:STORY-2325 | ai:claude
pub(crate) fn file_name(key: &WorkKey) -> (&'static str, String) {
    match key {
        WorkKey::Spec { spec } => ("spec", spec.0.to_string()),
        WorkKey::Change { change } => ("change", format!("{}-{}", safe(&change.forge), change.n)),
        WorkKey::Train { train } => ("train", format!("{}-{}", safe(&train.forge), train.n)),
        WorkKey::Review { change, head } => (
            "review",
            format!("{}-{}-{}", safe(&change.forge), change.n, safe(head)),
        ),
        WorkKey::MailScope { anchor } => ("mail", safe(&anchor.0)),
    }
}

fn safe(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if s.is_empty() {
        "_".to_string()
    } else {
        s
    }
}

fn read_record(path: &Path) -> Result<Option<Ownership>> {
    check_destination(path)?;
    let body = match std::fs::read_to_string(path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    serde_json::from_str(&body)
        .map(Some)
        .with_context(|| format!("malformed ownership record {}", path.display()))
}

// trace:STORY-2325 | ai:codex
fn check_destination(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(()),
        Ok(_) => bail!(
            "ownership destination {} is not a regular file",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
    }
}
