//! Archives the watcher's own notices once their change is closed. An entry's
//! saved notice IDs are noted when the entry is dropped; an hour later the
//! forge is asked about that one change, and only "closed" or "merged"
//! archives. Nothing is deleted, and no mail is matched by its text.
// trace:BUG-2986 | ai:claude
use super::*;
use aida_core::mailbox::Message;
use chrono::{DateTime, Duration, Utc};
use std::io::ErrorKind;

const CLOSED: &str = "closed-notices.json";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Closed {
    /// Since when the change is not listed; unfinished after a day, it is dropped.
    since: DateTime<Utc>,
    /// Not before this: a quick close and reopen keeps its notices.
    next: DateTime<Utc>,
    ids: BTreeSet<String>,
}
type Notes = BTreeMap<String, Closed>;

fn load(dir: &Directory) -> Result<Notes> {
    let bytes = dir.read_file(CLOSED, false)?;
    bytes.map_or(Ok(Notes::new()), |b| Ok(serde_json::from_slice(&b)?))
}

/// Note the saved IDs of dropped entries. The caller holds admission.lock;
/// a failure is reported and never stops the watcher.
pub(super) fn note(dir: &Directory, dropped: Vec<(String, BTreeSet<String>)>, now: DateTime<Utc>) {
    let write = || {
        let mut notes = load(dir).unwrap_or_else(|error| {
            eprintln!("review-watch: {CLOSED} is unreadable and starts anew: {error:#}");
            Notes::new()
        });
        let next = now + Duration::hours(1);
        for (key, mut ids) in dropped {
            ids.extend(notes.remove(&key).into_iter().flat_map(|old| old.ids));
            notes.insert(
                key,
                Closed {
                    since: now,
                    next,
                    ids,
                },
            );
        }
        dir.write(CLOSED, &serde_json::to_vec_pretty(&notes)?)
    };
    if let Err(error) = write() {
        eprintln!("review-watch: notices of closed changes were not noted: {error:#}");
    }
}

/// One due change per pass: its forge read and its mail run without
/// admission.lock, which is taken only to save the outcome.
pub(super) fn archive_due(
    store: &Store,
    now: DateTime<Utc>,
    is_closed: impl Fn(u64) -> Result<bool>,
) -> Result<()> {
    let notes = load(&store.dir)?;
    let due = notes.iter().filter(|(_, note)| note.next <= now);
    let Some((key, note)) = due.min_by_key(|(_, note)| note.next) else {
        return Ok(());
    };
    let id = key.split_once('-').and_then(|(_, id)| id.parse().ok());
    let id = id.with_context(|| format!("invalid change key {key}"));
    let outcome = id.and_then(is_closed).and_then(|closed| {
        for id in note.ids.iter().filter(|_| closed) {
            archive(&store.runtime, id)?;
        }
        Ok(closed)
    });
    let mut kept = Some(note.clone());
    match outcome {
        Ok(true) => kept = None,
        // Reopened, or a draft: the hour starts again.
        Ok(false) => {
            kept = kept.map(|n| Closed {
                since: now,
                next: now + Duration::hours(1),
                ..n
            })
        }
        Err(error) if now - note.since >= Duration::hours(24) => {
            eprintln!("{key}: its notices stay in the mailbox: {error:#}");
            kept = None;
        }
        Err(_) => {
            kept = kept.map(|n| Closed {
                next: now + Duration::minutes(10),
                ..n
            })
        }
    }
    let _global = store.dir.admission_lock("review-watch archiving notices")?;
    let mut latest = load(&store.dir)?;
    // Noted again meanwhile: that note stands.
    if latest.get(key) == Some(note) {
        latest.remove(key);
        latest.extend(kept.map(|kept| (key.clone(), kept)));
        store
            .dir
            .write(CLOSED, &serde_json::to_vec_pretty(&latest)?)?;
    }
    Ok(())
}

/// Mark one delivered notice archived where [`deliver`] put it; a missing or
/// already marked one needs nothing. Mail writers share no lock, so no step
/// replaces a file: the notice is taken aside, checked and published under its
/// free name. A marker written meanwhile keeps the name.
fn archive(runtime: &Directory, id: &str) -> Result<()> {
    let mailbox = Directory::shared(&runtime.path().join("mailbox"))?;
    let (name, taken) = (format!("{id}.json"), format!(".{id}.archiving"));
    let (path, aside) = (mailbox.path().join(&name), mailbox.path().join(&taken));
    let put_back = || match std::fs::hard_link(&aside, &path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
        _ => std::fs::remove_file(&aside),
    };
    let live = |file: &str| -> Result<Option<Message>> {
        let Some(bytes) = mailbox.read_file(file, true)? else {
            return Ok(None);
        };
        let message: Message = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(message.id == id, "{name} holds another message");
        let marked = message.archived || message.deleted || message.retracted;
        Ok((!marked).then_some(message))
    };
    put_back()?; // An earlier pass may have ended in between.
    if live(&name)?.is_none() {
        return Ok(());
    }
    step("take")?;
    match std::fs::rename(&path, &aside) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        done => done?,
    }
    let publish = || -> Result<bool> {
        let Some(mut message) = live(&taken)? else {
            return Ok(false);
        };
        message.archived = true;
        step("publish")?;
        let mut temp = tempfile::NamedTempFile::new_in(mailbox.path())?;
        temp.write_all(&serde_json::to_vec_pretty(&message)?)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Err(e) if e.error.kind() != ErrorKind::AlreadyExists => Err(e.error.into()),
            _ => Ok(true),
        }
    };
    let published = publish();
    if matches!(published, Ok(true)) {
        std::fs::remove_file(&aside)?;
    } else {
        put_back()?;
    }
    published.map(drop)
}

#[cfg(not(test))]
fn step(_: &str) -> Result<()> {
    Ok(())
}
#[cfg(test)]
use tests::step;

#[cfg(test)]
#[path = "tests/bug_2986_review_watch_closed_tests.rs"]
mod tests;
