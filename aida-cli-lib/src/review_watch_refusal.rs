//! A review the provider's content filter refused holds its exact head: one
//! file per change and head in the watch's folder, written by the queue work
//! process of that review without the state lock, and kept apart from the
//! attempts, which another head, a close or a draft clears.
// trace:BUG-3078 | ai:claude
use super::*;
use chrono::{DateTime, Utc};

const PREFIX: &str = "refused-";
/// Ends every hold reason, so a caller can tell it from other holds.
pub(super) const CHOOSE: &str = "; choose another reviewer";

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    version: u8,
    key: String,
    head: String,
    vendor: String,
    at: DateTime<Utc>,
}
/// A refusal file of a head; one there but unreadable holds too (`Err`).
pub(super) type Found = std::result::Result<Record, String>;

fn name(key: &str, head: &str) -> Result<String> {
    parse_key(key)?;
    anyhow::ensure!(valid_sha(head), "invalid review head");
    Ok(format!("{PREFIX}{key}-{head}.json"))
}

/// Record that `vendor`'s content filter refused the review of `key` at
/// `head`. Published without replacing a file; an existing one is success.
pub(super) fn record(dir: &Directory, key: &str, head: &str, vendor: &str) -> Result<()> {
    let name = name(key, head)?;
    let (key, head, vendor, at) = (key.into(), head.into(), vendor.into(), Utc::now());
    let record = Record {
        version: 1,
        key,
        head,
        vendor,
        at,
    };
    // A new temporary file is created with mode 0600.
    let mut temp = tempfile::NamedTempFile::new_in(dir.path())?;
    temp.write_all(&serde_json::to_vec_pretty(&record)?)?;
    temp.as_file().sync_all()?;
    if let Err(e) = temp.persist_noclobber(dir.path().join(name)) {
        anyhow::ensure!(e.error.kind() == std::io::ErrorKind::AlreadyExists, e.error);
    }
    Ok(dir.handle.sync_all()?)
}

/// The refusal of `key` at `head`, read bounded and checked.
pub(super) fn find(dir: &Directory, key: &str, head: &str) -> Option<Found> {
    let bytes = match dir.read(&name(key, head).ok()?) {
        Ok(bytes) => bytes?,
        Err(error) => return Some(Err(format!("{error:#}"))),
    };
    Some(match serde_json::from_slice::<Record>(&bytes) {
        Ok(r) if r.version == 1 && r.key == key && r.head == head => Ok(r),
        Ok(_) => Err("its change or head differ from its name".into()),
        Err(error) => Err(error.to_string()),
    })
}

pub(super) fn reason(head: &str, found: &Found) -> String {
    let short = head.get(..9).unwrap_or(head);
    match found {
        Ok(r) => format!(
            "head {short} held: the content filter of {} refused its review at {}{CHOOSE}",
            r.vendor,
            r.at.format("%Y-%m-%d %H:%M UTC")
        ),
        Err(why) => format!(
            "head {short} held: the content filter refused its review, details unreadable ({why}){CHOOSE}"
        ),
    }
}

/// `(key, head)` of every refusal file in the watch's folder.
fn entries(dir: &Directory) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir.path())? {
        let file = entry?.file_name().to_string_lossy().into_owned();
        let parts = file
            .strip_prefix(PREFIX)
            .and_then(|f| f.strip_suffix(".json"));
        if let Some((key, head)) = parts.and_then(|p| p.rsplit_once('-')) {
            if name(key, head).is_ok_and(|n| n == file) {
                out.push((key.to_string(), head.to_string()));
            }
        }
    }
    Ok(out)
}

/// Remove the refusal files `gone` names: every one of a released change, or
/// at the watch's start one older than 30 days. Nothing else removes them.
pub(super) fn remove(dir: &Directory, gone: impl Fn(&str, &Path) -> bool) -> Result<usize> {
    let mut removed = 0;
    for (key, head) in entries(dir)? {
        let path = dir.path().join(name(&key, &head)?);
        if gone(&key, &path) {
            std::fs::remove_file(path)?;
            removed += 1;
        }
    }
    Ok(removed)
}
pub(super) fn too_old(path: &Path) -> bool {
    let modified = path.symlink_metadata().and_then(|m| m.modified());
    let age = modified.ok().and_then(|m| m.elapsed().ok());
    age.is_some_and(|age| age.as_secs() > 30 * 86400)
}

/// One status row per held head; a head with a conclusive verdict is free.
pub(super) fn status_rows(store: &Store) -> Vec<serde_json::Value> {
    let entries = match entries(&store.dir) {
        Ok(entries) => entries,
        Err(e) => {
            return vec![
                serde_json::json!({"error": format!("{e:#}"), "text": format!("content-filter holds unreadable: {e:#}")}),
            ]
        }
    };
    let mut rows = Vec::new();
    for (key, head) in entries {
        let Some(found) = find(&store.dir, &key, &head) else {
            continue;
        };
        let history = store
            .history(&key)
            .map_err(|e| format!("review history unreadable: {e:#}"));
        if history.as_ref().is_ok_and(|h| h.conclusive(&head)) {
            continue;
        }
        let mut text = format!("{key}: {}", reason(&head, &found));
        let mut row = serde_json::json!({"change": key, "head": head});
        match (history, found) {
            (Err(error), _) | (_, Err(error)) => {
                text.push_str(&format!(" ({error})"));
                row["error"] = error.into();
            }
            (_, Ok(r)) => (row["vendor"], row["at"]) = (r.vendor.into(), r.at.to_rfc3339().into()),
        }
        row["text"] = text.into();
        rows.push(row);
    }
    rows
}
