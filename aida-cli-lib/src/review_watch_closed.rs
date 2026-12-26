//! Archives the watcher's own notices once their change is closed. An entry's
//! saved notice IDs are noted when the entry is dropped; an hour later the
//! forge is asked about that one change, and only "closed" or "merged"
//! archives. Nothing is deleted, and no mail is matched by its text.
// trace:BUG-2986 | ai:claude
use super::*;
use chrono::{DateTime, Duration, Utc};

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
/// already archived one needs nothing.
fn archive(runtime: &Directory, id: &str) -> Result<()> {
    let mailbox = Directory::shared(&runtime.path().join("mailbox"))?;
    let name = format!("{id}.json");
    let Some(bytes) = mailbox.read_file(&name, true)? else {
        return Ok(());
    };
    let mut message: aida_core::mailbox::Message = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(message.id == id, "{name} holds another message");
    if message.archived || message.deleted {
        return Ok(());
    }
    message.archived = true;
    mailbox.write(&name, &serde_json::to_vec_pretty(&message)?)
}

#[cfg(test)]
#[path = "tests/bug_2986_review_watch_closed_tests.rs"]
mod tests;
