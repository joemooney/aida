// trace:STORY-4595 | ai:claude
use super::{mailbox_migration::directory_entries as entries, Purge};
use crate::mailbox_store::*;
use crate::show_negative::{open_owned_regular_file as open, read_owned_regular_file};
use aida_core::mailbox::{is_session_key, normalize_timestamp, Intent, Message, Recipient};
use aida_core::mailbox_delivery::RecipientUuid;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Largest mailbox file and archive line read; largest archive unpacked.
const CAP: u64 = 1 << 20;
const LIMIT: u64 = 256 << 20;
// trace:STORY-4595 | ai:claude
fn limit() -> u64 {
    #[cfg(test)]
    let limit = tests::SMALL_LIMIT.get();
    #[cfg(not(test))]
    let limit = LIMIT;
    limit
}
/// Most bytes of a mail beside its body; real mail has under 1 KiB. The
/// choice holds these several times in memory, so a mail with more stays.
const HEADER: usize = 16 << 10;

// trace:STORY-4595 | ai:claude
/// The watermark inputs before the shared reader opens them: the mailbox
/// folder and `.read` must be owned folders, and every entry of `.read` an
/// owned regular file, opened without following a link or waiting on a pipe.
/// The watermarks, from the bytes read here: `<reader>.txt` holding a number.
fn check_marks(dir: &Path) -> Result<HashMap<String, i64>> {
    for folder in [dir.to_path_buf(), dir.join(".read")] {
        let meta = folder.symlink_metadata();
        let ours = meta.map_or(true, |m| m.is_dir() && crate::show_negative::owned(&m));
        ensure!(ours, "{} is a link or not your folder", folder.display());
    }
    let mut marks = HashMap::new();
    for path in entries(&dir.join(".read"))? {
        let refused = || format!("read mark {} refused", path.display());
        let txt = path.extension() == Some("txt".as_ref());
        let Some(reader) = path.file_stem().and_then(|s| s.to_str()).filter(|_| txt) else {
            open(&path).with_context(refused)?;
            continue;
        };
        let bytes = read_owned_regular_file(&path, 4096, |_| true).with_context(refused)?;
        #[cfg(test)]
        tests::hook("marks");
        let text = std::str::from_utf8(&bytes).ok();
        let mark = text.and_then(|t| t.trim().parse::<i64>().ok());
        marks.extend(mark.map(|n| (reader.to_owned(), n)));
    }
    Ok(marks)
}

// trace:STORY-4595 | ai:claude
/// The names in the mailboxes of the other work folders of this repository,
/// and whether every one could be listed. Nothing in them is opened.
/// A list that git could not give, or that does not hold this checkout, is
/// not complete.
fn elsewhere(root: &Path, dir: &Path) -> (HashSet<std::ffi::OsString>, bool) {
    match aida_core::mailbox_logical::worktree_paths(root) {
        Ok(folders) => elsewhere_in(root, dir, folders),
        Err(_) => (HashSet::new(), false),
    }
}

/// [`elsewhere`] on a given list of work folders.
fn elsewhere_in(
    root: &Path,
    dir: &Path,
    folders: Vec<PathBuf>,
) -> (HashSet<std::ffi::OsString>, bool) {
    let id = |p: &Path| fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
    let (own, this) = (id(dir), id(root));
    // trace:STORY-4595 | ai:claude
    let holds_this = this.is_some() && folders.iter().any(|f| id(f) == this);
    let (mut names, mut complete) = (HashSet::new(), holds_this);
    let mut count = 0;
    for folder in folders {
        let other = mailbox_dir(&folder);
        match fs::metadata(&other) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // The main mailbox itself, also through a link.
            Ok(m) if own == Some((m.dev(), m.ino())) => continue,
            _ => (),
        }
        let Ok(list) = fs::read_dir(&other) else {
            complete = false;
            continue;
        };
        for entry in list {
            count += 1;
            match entry {
                Ok(_) if count > names_limit() => return (names, false),
                Ok(entry) => names.insert(entry.file_name()),
                Err(_) => {
                    complete = false;
                    break;
                }
            };
        }
    }
    (names, complete)
}

fn names_limit() -> usize {
    #[cfg(test)]
    let limit = tests::SMALL_NAMES.get();
    #[cfg(not(test))]
    let limit = 200_000;
    limit
}

// trace:STORY-4595 | ai:claude
/// The old mail of the local mailbox that may leave it, with every file that
/// belongs to it (`ID.json`, its delivery records and read receipts), and
/// the report. Old is the timestamp inside the mail, never the file time.
/// Every doubt keeps the mail: a later step deletes what this chooses.
fn select(root: &Path, store: &Path, cutoff: i64) -> Result<(Value, Vec<Value>)> {
    let dir = mailbox_dir(root);
    ensure!(!root.join(".aida").is_symlink(), "linked mailbox parent");
    let marks = check_marks(&dir)?;
    let readers = entries(&dir.join(".read-receipts"))?;
    let (mut stay, mut mail) = (BTreeMap::new(), Vec::new());
    let (mut recent, mut unsafe_names) = (HashSet::new(), Vec::new());
    for path in entries(&dir)? {
        if path.extension() != Some("json".as_ref()) {
            continue;
        }
        let Ok(row) = record(&dir, &path) else {
            unsafe_names.extend(path.file_name().map(|n| n.to_string_lossy().into_owned()));
            *stay.entry("unsafe_or_unreadable").or_insert(0) += 1;
            continue;
        };
        // Typed first: it refuses a field written twice, which a Value keeps.
        let content = row["content"].as_str().unwrap();
        let parsed = serde_json::from_str::<Message>(content);
        // A body with needless escapes looks smaller than it is: that mail stays.
        let body = |m: &Message| serde_json::to_string(&m.body).map_or(0, |b| b.len());
        let large = (parsed.as_ref()).is_ok_and(|m| content.len() > body(m) + HEADER);
        match parsed {
            Ok(mut m) if !large && m.timestamp > 0 && path.file_stem() == Some(m.id.as_ref()) => {
                m.timestamp = normalize_timestamp(Some(m.timestamp), None);
                if m.timestamp >= cutoff {
                    recent.insert(m.thread_id.clone());
                }
                // The row holds the one copy of the body; selection needs none.
                m.body = String::new();
                mail.push((m, light(&row)));
            }
            _ => {
                // An undated mail may be new: its thread stays whole. All mail
                // with a larger thread ID is too large itself, and stays.
                let raw = serde_json::from_str::<Value>(content).unwrap_or_default();
                let thread = raw["thread_id"].as_str().filter(|t| t.len() <= HEADER);
                // trace:STORY-4595 | ai:claude
                // Without one, the thread it may have begun: named after its ID.
                let own = path.file_stem().and_then(|s| s.to_str());
                recent.extend(thread.or(own).map(str::to_owned));
                let reasons = ["cannot_be_parsed", "header_too_large"];
                *stay.entry(reasons[usize::from(large)]).or_insert(0) += 1;
            }
        }
    }
    // The rule of `aida mailbox list`, on copies that hidden mail cannot skip.
    let (mail, rows): (Vec<Message>, Vec<Value>) = mail.into_iter().unzip();
    let mut copies: Vec<Message> = mail.iter().cloned().collect();
    copies
        .iter_mut()
        .for_each(|c| (c.archived, c.deleted, c.subject) = (false, false, None));
    let roles = crate::list_roles(root).unwrap_or_default();
    let roles: Vec<_> = roles.into_iter().map(|r| r.name).collect();
    let roles = super::protected_roles(&roles);
    // Both add only mail with a positive proof, so mail whose lookup failed
    // ("partial") already counts as unread; the report names it.
    let (mut reads, mut partial) = seat_reads(root, store, &copies, &roles);
    // The watermarks as checked, never read again by path.
    let evidence = ReadEvidence::load_with(root, marks);
    partial |= evidence.add_handle_reads(root, &copies, &mut reads) || evidence.partial();
    drop(copies);
    // Loaded once for the run, read-only: who is a person.
    let directory = crate::mailbox_resolver::RecipientDirectory::load(root, store).ok();
    use crate::mailbox_resolver::{PersonKind, RecipientDirectory as People};
    let (roster, who) = People::person_kinds(directory.as_ref(), store);
    let maybe_person = |a: &str| who(a) != PersonKind::NotPerson;
    let same_person = |a: &str, b: &str| matches!((who(a), who(b)), (PersonKind::Person(x), PersonKind::Person(y)) if x == y);
    let clean = |k: &str| sanitize_id(&crate::mail_key(k));
    // Broadcast readers: every known reader but a person or a session.
    let local = readers.iter().filter_map(|p| p.file_name()?.to_str());
    let mut everybody = crate::known_mail_keys(root);
    let marks = evidence.watermarks.keys().cloned();
    everybody.extend(local.map(str::to_owned).chain(marks));
    // A person can also read under the bare name; folders hold it cleaned.
    let person = |k: &String| clean(k).strip_prefix("person_").map(str::to_owned);
    let people: HashSet<String> = everybody.iter().filter_map(person).collect();
    everybody.retain(|k| {
        let person = person(k).is_some() || people.contains(&clean(k)) || maybe_person(k);
        !person && !is_session_key(&clean(k).replacen('_', ":", 1))
    });
    // A recipient reads under its address as written and its cleaned name;
    // the sender's own mark, under either, never counts.
    let read = |m: &Message| {
        let keys = match &m.to {
            // Mail to oneself, in any two spellings of one person, is unread.
            Recipient::Agent(to) if same_person(&m.from, to) => return false,
            Recipient::Agent(to) => vec![to.clone(), clean(to)],
            Recipient::Broadcast => everybody.iter().cloned().collect(),
        };
        let own = |k: &String| *k == m.from || clean(k) == clean(&m.from);
        let mut others = keys.iter().filter(|k| !own(k));
        others.any(|k| evidence.list_read_by(k, m, &reads))
    };
    // trace:STORY-4595 | ai:claude
    // A mail another work folder also holds may still be needed there.
    let (held, listed) = elsewhere(root, &dir);
    let mut replies: HashMap<&str, Vec<&Message>> = HashMap::new();
    for m in mail.iter().filter(|m| !m.deleted && !m.retracted) {
        let to = m.in_reply_to.as_deref().unwrap_or("");
        replies.entry(to).or_default().push(m);
    }
    // A question to a person closes by that person's reply, or by the asker's
    // ANSWERED / WITHDRAWN reply or retraction; nothing else closes it.
    // Both must be a person, the same one; an unclear name closes nothing.
    let closed = |q: &Message, to: &str| {
        let asker = |r: &&Message| {
            crate::mail_key(&r.from) == crate::mail_key(&q.from) || same_person(&r.from, &q.from)
        };
        let subject = |r: &&Message| r.subject.clone().unwrap_or_default();
        let marked = |r| subject(r).starts_with("ANSWERED") || subject(r).starts_with("WITHDRAWN");
        let mut answers = replies.get(q.id.as_str()).into_iter().flatten();
        q.retracted || answers.any(|r| same_person(&r.from, to) || asker(r) && marked(r))
    };
    let to_person = |m: &Message| match &m.to {
        Recipient::Agent(to) if maybe_person(to) => Some(to.clone()),
        _ => None,
    };
    let asks = |m: &&Message| {
        m.intent == Intent::Request && to_person(m).is_some_and(|to| !closed(m, &to))
    };
    // An open question protects its whole thread until it is closed.
    let open: HashSet<_> = mail.iter().filter(asks).map(|m| &m.thread_id).collect();
    // Why a mail stays, before any size: (nobody read it, the reason).
    let verdict = |m: &Message| {
        // An unclear name counts as a person for the sender and the asked.
        let unread = !read(m);
        let reason = if recent.contains(&m.thread_id) {
            Some("newer_mail_in_its_thread")
        } else if unread && m.urgent {
            Some("urgent_and_unread")
        } else if unread && maybe_person(&m.from) {
            Some("unread_from_a_person")
        } else if asks(&m) {
            Some("unanswered_question_to_a_person")
        } else if open.contains(&m.thread_id) {
            Some("open_question_in_its_thread")
        } else if held.contains(std::ffi::OsStr::new(&format!("{}.json", m.id))) {
            Some("also_in_a_work_folder")
        } else {
            None
        };
        (unread, reason)
    };
    let verdicts: Vec<_> = mail.iter().map(verdict).collect();
    let going = mail.iter().zip(&verdicts).filter(|(_, v)| v.1.is_none());
    let ids: HashSet<&str> = going.map(|(m, _)| m.id.as_str()).collect();
    // The files of each mail that goes, by the same listing `--archive`
    // repeats before it names the archive verified. The files of a mail that
    // stays are not opened: one that can not be read stops no other mail.
    let mut owned: HashMap<String, Vec<Value>> = HashMap::new();
    for (id, path) in belonging(&dir, |id| ids.contains(id))? {
        let row = record(&dir, &path).with_context(|| format!("cannot archive {path:?}"))?;
        let row = light(&row);
        owned.entry(id).or_default().push(row);
    }
    // The mail of a thread that would go is never split: over the limit it
    // stays, so a larger --older-than always finds a step that fits.
    let line = |r: &Value| r["line"].as_u64().unwrap();
    let mut size: HashMap<&str, u64> = HashMap::new();
    for (m, row) in (mail.iter().zip(&rows)).filter(|(m, _)| ids.contains(m.id.as_str())) {
        let theirs: u64 = owned.get(&m.id).into_iter().flatten().map(line).sum();
        *size.entry(m.thread_id.as_str()).or_default() += line(row) + theirs;
    }
    let (mut times, mut unread_going) = (Vec::new(), 0);
    // Unanswered requests: between seats, from a person to a seat, to everybody.
    let mut unanswered = [0; 3];
    let (mut senders, mut files) = (BTreeMap::new(), Vec::new());
    for ((m, row), &(unread, reason)) in mail.iter().zip(rows).zip(&verdicts) {
        let person = maybe_person(&m.from);
        let request = m.intent == Intent::Request;
        let to_person = to_person(m);
        let reason = if let Some(reason) = reason {
            reason
        } else if size.get(m.thread_id.as_str()).is_some_and(|&n| n > limit()) {
            "thread_too_large_to_archive"
        } else {
            if request && to_person.is_none() && !replies.contains_key(m.id.as_str()) {
                let everybody = matches!(m.to, Recipient::Broadcast);
                unanswered[[usize::from(person), 2][usize::from(everybody)]] += 1;
            }
            unread_going += usize::from(unread);
            *senders.entry(crate::mail_key(&m.from)).or_insert(0) += 1;
            times.push(m.timestamp);
            files.push(row);
            files.extend(owned.remove(&m.id).unwrap_or_default());
            continue;
        };
        *stay.entry(reason).or_insert(0) += 1;
    }
    // Receipt lookups inside the loop can find the evidence partial too.
    partial |= evidence.partial();
    let bytes: u64 = files.iter().map(|r| r["size"].as_u64().unwrap()).sum();
    // trace:STORY-4595 | ai:claude
    let complete = unsafe_names.is_empty() && listed && !partial && roster;
    unsafe_names.sort();
    let unsafe_names = &unsafe_names[..unsafe_names.len().min(10)];
    let report = json!({
        "cutoff": cutoff, "mails": times.len(), "bytes": bytes, "unanswered": {"between_seats": unanswered[0], "person_to_seat": unanswered[1], "to_everybody": unanswered[2]},
        "stay": stay.values().sum::<usize>(), "reasons": stay, "files": files.len(),
        "oldest": times.iter().min(), "newest": times.iter().max(), "unread": unread_going,
        "senders": senders, "partial": partial, "people_unreadable": !roster,
        "unsafe": unsafe_names, "complete": complete
    });
    Ok((report, files))
}

// trace:STORY-4595 | ai:claude
/// The files that belong to the mail `keep` accepts, `(ID, path)`, only by
/// the exact ID in the form its writer uses: `<ID>.txt` receipts,
/// `<ID>.json` delivery records and `<ID>.<recipient UUID>.json` handovers
/// (`handover_file_name`).
fn belonging(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<(String, PathBuf)>> {
    let deliveries = [
        (dir.join(".deliveries"), false),
        (dir.join(".deliveries/handover"), true),
    ];
    let readers = entries(&dir.join(".read-receipts"))?.into_iter();
    let mut found = Vec::new();
    for (folder, handover) in readers.map(|r| (r, false)).chain(deliveries) {
        let receipts = folder.parent() == Some(&dir.join(".read-receipts"));
        for path in entries(&folder)? {
            let name = path.file_name().and_then(|s| s.to_str()).context("name")?;
            let id = match (receipts, handover) {
                (true, _) => name.strip_suffix(".txt"),
                (_, false) => name.strip_suffix(".json"),
                (_, true) => (name.strip_suffix(".json").and_then(|n| n.rsplit_once('.')))
                    .filter(|(_, uuid)| RecipientUuid::parse(uuid).is_some())
                    .map(|(id, _)| id),
            };
            if let Some(id) = id.filter(|id| keep(id)) {
                found.push((id.to_owned(), path));
            }
        }
    }
    Ok(found)
}

/// What the choice keeps of an archive line: no content.
fn light(row: &Value) -> Value {
    let line = row.to_string().len() + 1;
    json!({"path": row["path"], "sha256": row["sha256"], "size": row["size"], "line": line})
}

/// One archive line: an owned, single-link regular file of at most [`CAP`].
fn record(dir: &Path, path: &Path) -> Result<Value> {
    let bytes = read_owned_regular_file(path, CAP, |m| m.nlink() == 1)?;
    let meta = path.symlink_metadata()?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let text = std::str::from_utf8(&bytes);
    // A folder name can hold bytes that are no text; `json!` would panic.
    let name = path.strip_prefix(dir)?.to_str().context("name")?;
    Ok(json!({
        "path": name, "mode": meta.mode() & 0o777, "mtime": meta.mtime(), "size": bytes.len(),
        "sha256": hash, "base64": text.is_err(), "content": text.map(str::to_owned).unwrap_or_else(|_| STANDARD.encode(bytes))
    }))
}

/// Read a whole archive back, bounded, checking every path and hash; with
/// `live`, every line must also equal the mailbox file now. The header, or
/// null when `id` is given and the archive does not hold it.
fn inspect(path: &Path, identity: &str, id: Option<&str>, live: Option<&Path>) -> Result<Value> {
    read_archive(&mut open_archive(path)?, identity, id, live, &mut |_, _| {
        Ok(())
    })
}

// trace:STORY-4595 | ai:claude
/// An archive opened once: an owned, private regular file within the limit.
fn open_archive(path: &Path) -> Result<fs::File> {
    let (file, meta) = open(path)?;
    private_archive(&meta)?;
    Ok(file)
}

// trace:STORY-4595 | ai:claude
/// What an archive must be when it is opened and before it is relied on:
/// an owned regular file, mode 0600, with one link, within the limit.
fn private_archive(meta: &fs::Metadata) -> Result<()> {
    let plain = meta.is_file() && crate::show_negative::owned(meta) && meta.nlink() == 1;
    let private = plain && meta.mode() & 0o777 == 0o600 && meta.len() <= limit();
    ensure!(private, "not a private file");
    Ok(())
}

// trace:STORY-4595 | ai:claude
/// [`inspect`] of an open archive from its start; `each` gets every line
/// once it is checked, with the bytes it holds.
type Each<'a> = &'a mut dyn FnMut(&Value, &[u8]) -> Result<()>;
fn read_archive(
    file: &mut fs::File,
    identity: &str,
    id: Option<&str>,
    live: Option<&Path>,
    each: Each,
) -> Result<Value> {
    file.rewind()?;
    let mut gzip = GzDecoder::new(BufReader::new(file));
    let mut lines = BufReader::new(gzip.by_ref().take(limit() + 1));
    let mut line = String::new();
    lines.by_ref().take(8 * CAP).read_line(&mut line)?;
    let header: Value = serde_json::from_str(&line)?;
    // trace:STORY-4595 | ai:claude
    ensure!(header["format"] != 1, "format 1, not checked in full");
    let ours = header["identity"] == identity && header["project"] == identity[..8];
    ensure!(header["format"] == 2 && ours, "foreign archive");
    let fields = "cutoff mails bytes unanswered stay reasons files oldest newest unread partial people_unreadable time";
    let missing = fields.split(' ').find(|f| header[f].is_null());
    ensure!(missing.is_none(), "header without {missing:?}");
    let (mut paths, mut found, mut mails, mut total) = (HashSet::new(), id.is_none(), 0, 0);
    line.clear();
    while lines.by_ref().take(8 * CAP).read_line(&mut line)? != 0 {
        ensure!(line.ends_with('\n'), "line too long or cut");
        let row: Value = serde_json::from_str(&line)?;
        line.clear();
        let name = row["path"].as_str().context("missing path")?;
        ensure!(paths.insert(name.to_owned()), "duplicate path");
        if shape(name)? {
            found |= name.strip_suffix(".json") == id;
            mails += 1;
        }
        let content = row["content"].as_str().context("missing content")?;
        let bytes = match row["base64"].as_bool() {
            Some(true) => STANDARD.decode(content)?,
            Some(false) => content.as_bytes().to_vec(),
            None => anyhow::bail!("invalid encoding"),
        };
        // trace:STORY-4595 | ai:claude
        // A name from a damaged archive reaches the terminal escaped.
        let shown = name.escape_debug();
        let numbers = ["mode", "mtime", "size"].iter().all(|k| row[k].is_i64());
        let sized = numbers && row["size"] == bytes.len();
        ensure!(sized, "{shown}: wrong size, or no mode or time");
        // trace:STORY-4595 | ai:claude
        let mode = row["mode"].as_i64().filter(|m| (0..=0o7777).contains(m));
        let possible = mode.is_some() && file_time(&row).is_some();
        ensure!(possible, "{shown}: impossible mode or time");
        total += bytes.len();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        ensure!(row["sha256"] == hash, "wrong hash");
        let now = live.map(|dir| record(dir, &dir.join(name)).ok());
        let same = now.is_none_or(|n| n.as_ref() == Some(&row));
        ensure!(same, "{shown} changed");
        each(&row, &bytes)?;
    }
    let small = lines.into_inner().limit() > 0;
    let rest = gzip.into_inner().fill_buf()?.is_empty();
    ensure!(small && rest, "too large or trailing data");
    ensure!(header["files"] == paths.len(), "files missing");
    let counts = header["mails"] == mails && header["bytes"] == total;
    ensure!(counts, "header counts differ");
    Ok(if found { header } else { Value::Null })
}

// trace:STORY-4595 | ai:claude
/// The shapes an archive line's path may have, also of a name in a
/// deletion's work folder: `true` a mail, `false` a record of one.
fn shape(name: &str) -> Result<bool> {
    let parts: Vec<_> = name.split('/').collect();
    let plain = parts.iter().all(|s| !matches!(*s, "" | "." | ".."));
    ensure!(plain, "bad path");
    match parts.as_slice() {
        [file] if file.ends_with(".json") => Ok(true),
        [".deliveries", _] | [".deliveries", "handover", _] | [".read-receipts", _, _] => Ok(false),
        _ => anyhow::bail!("path outside the mail folders"),
    }
}

/// `~/.local/share/aida/mail-archive/<project>`, created 0700 whatever the
/// umask. No level may be a link or belong to somebody else; the two levels
/// this command owns must also be writable by their owner only.
fn folder(main: &Path, project: &str, create: bool) -> Result<PathBuf> {
    let mut dir = crate::home_dir().context("missing home")?.canonicalize()?;
    let levels = [".local", "share", "aida", "mail-archive", project];
    // trace:STORY-4595 | ai:claude
    // The whole destination lies outside the project, before anything exists.
    let target = levels.iter().fold(dir.clone(), |d, l| d.join(l));
    ensure!(!target.starts_with(main), "archive inside project");
    for (level, part) in levels.iter().enumerate() {
        dir.push(part);
        if create && !dir.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        let meta = match dir.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            meta => meta?,
        };
        // Owned by the user this program runs as.
        let ours = meta.is_dir() && crate::show_negative::owned(&meta);
        ensure!(ours, "{} is a link or not your folder", dir.display());
        if level >= 3 {
            crate::land_bindings::private(&meta, &dir, true)?;
        }
    }
    Ok(dir)
}

// trace:STORY-4595 | ai:claude
/// The file time of an archive line, also before 1970; `None` for no possible time.
fn file_time(row: &Value) -> Option<std::time::SystemTime> {
    let secs = row["mtime"].as_i64()?;
    chrono::DateTime::from_timestamp(secs, 0)?;
    let (span, epoch) = (secs.unsigned_abs(), std::time::UNIX_EPOCH);
    let span = std::time::Duration::from_secs(span);
    [epoch.checked_add(span), epoch.checked_sub(span)][usize::from(secs < 0)]
}

fn day(t: &Value) -> String {
    let t = t.as_i64().and_then(chrono::DateTime::from_timestamp_millis);
    t.map_or("-".into(), |t| t.format("%Y-%m-%d").to_string())
}

fn report_text(r: &Value) -> String {
    let (old, new) = (day(&r["oldest"]), day(&r["newest"]));
    let (n, files, bytes) = (&r["mails"], &r["files"], &r["bytes"]);
    let mut out = format!("{n} old mails would be archived ({files} files, {bytes} bytes)");
    let (u, unread) = (&r["unanswered"], &r["unread"]);
    out += &format!(", dated {old} to {new}; nobody has read {unread} of them.");
    let (seats, people, all) = (
        &u["between_seats"],
        &u["person_to_seat"],
        &u["to_everybody"],
    );
    out += &format!("\nUnanswered requests: {seats} between seats, {people} from a person to a seat, {all} to everybody.");
    let mut senders: Vec<_> = r["senders"].as_object().into_iter().flatten().collect();
    senders.sort_by_key(|(name, n)| (std::cmp::Reverse(n.as_u64()), *name));
    let (top, rest) = senders.split_at(senders.len().min(5));
    // A sender's name is outside text: no control byte reaches the terminal.
    let mut by: Vec<_> = top
        .iter()
        .map(|(s, n)| format!("{} {n}", s.escape_debug()))
        .collect();
    let others: u64 = rest.iter().filter_map(|(_, n)| n.as_u64()).sum();
    by.extend((others > 0).then(|| format!("others {others}")));
    by.extend(by.is_empty().then(|| "none".to_owned()));
    out += &format!("\nBy sender: {}.", by.join(", "));
    if r["partial"] == true {
        out += "\nSome read marks could not be read; that mail counts as unread.";
    }
    if r["people_unreadable"] == true {
        out += "\nThe list of people could not be read; bare names count as people.";
    }
    // trace:STORY-4595 | ai:claude
    let names: Vec<_> = r["unsafe"].as_array().into_iter().flatten().collect();
    if !names.is_empty() {
        let n = &r["reasons"]["unsafe_or_unreadable"];
        let each = |s: &&Value| s.as_str().unwrap_or_default().escape_debug().to_string();
        let shown = names.iter().map(each).collect::<Vec<_>>().join(", ");
        out += &format!("\n{n} files could not be read safely, for example: {shown}.");
    }
    out += &format!("\n{} mails stay:", r["stay"]);
    for (reason, n) in r["reasons"].as_object().into_iter().flatten() {
        out += &format!("\n  {n}: {}", reason.replace('_', " "));
    }
    out += "\nNothing was changed.";
    if r["complete"] == false {
        out += "\nNot everything could be checked: some mail counted to be archived may still be needed, so more may have to stay.";
    }
    // trace:STORY-4595 | ai:claude
    if let Some(note) = r["unfinished"].as_str() {
        out += &format!("\n{note}");
    }
    out
}

fn list_text(rows: &Value) -> String {
    let mut out = Vec::new();
    for r in rows.as_array().into_iter().flatten() {
        let (path, time) = (r["path"].as_str().unwrap(), r["time"].as_str());
        let (old, new) = (day(&r["oldest"]), day(&r["newest"]));
        let written = time.and_then(|t| t.get(..10)).unwrap_or("-");
        let flag = [", NOT VERIFIED", ""][usize::from(r["verified"] == true)];
        let line = match r["error"].as_str() {
            Some(e) => format!("{path}: damaged ({e})"),
            None => format!(
                "{path}: written {written}, {} mails dated {old} to {new}",
                r["mails"]
            ),
        };
        out.push(line + flag);
    }
    if out.is_empty() {
        out.push("No matching archive.".into());
    }
    out.join("\n")
}

pub(super) fn run(root: &Path, store: &Path, args: &Purge) -> Result<String> {
    let (stdin, mut stdout, mut stderr) = (std::io::stdin(), std::io::stdout(), std::io::stderr());
    let io = &mut delete::Io {
        input: &mut stdin.lock(),
        out: &mut stdout,
        err: &mut stderr,
    };
    run_io(root, store, args, io)
}

/// [`run`] with the input and outputs a deletion asks and reports on.
fn run_io(root: &Path, store: &Path, args: &Purge, io: &mut delete::Io) -> Result<String> {
    let now = Utc::now();
    // trace:STORY-4595 | ai:claude
    // Before anything is read: a person, and an age that spares this week.
    if args.delete {
        delete::person()?;
        delete::young(&args.older_than, now)?;
    }
    let checkout = crate::find_project_root()?.canonicalize()?;
    let main = crate::main_worktree_root_from(&checkout);
    let local = checkout == main && checkout.join(".git").is_dir() && root.canonicalize()? == main;
    let at = main.display();
    ensure!(local, "a work folder or seat clone: run it in {at}");
    store_empty(store)?;
    let show = |v: Value, text: fn(&Value) -> String| match args.json {
        true => v.to_string(),
        false => text(&v),
    };
    // The project key the scheduler already uses for this main folder.
    let project = crate::schedule_driver::repo_hash8(&main.to_string_lossy());
    let identity = format!("{:x}", Sha256::digest(main.to_string_lossy().as_bytes()));
    // trace:STORY-4595 | ai:claude
    let note = delete::note(root);
    let noted = |text: String| match &note {
        Some(n) => format!("{text}\n{n}"),
        None => text,
    };
    if let Some(id) = &args.list {
        let mut rows = Vec::new();
        for path in entries(&folder(&main, &project, false)?)? {
            if path.extension() != Some("gz".as_ref()) {
                continue;
            }
            let result = inspect(&path, &identity, id.as_deref(), None);
            let mut row = result.unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
            if !row.is_null() {
                let pending = path.to_string_lossy().ends_with(".unverified.jsonl.gz");
                row["verified"] = json!(row["error"].is_null() && !pending);
                row["path"] = json!(path.to_string_lossy());
                rows.push(row);
            }
        }
        // A list stays a list: the note goes beside it.
        if let (true, Some(n)) = (args.json, &note) {
            writeln!(io.err, "{n}")?;
            return Ok(show(json!(rows), list_text));
        }
        return Ok(noted(show(json!(rows), list_text)));
    }
    if let Some(path) = &args.restore {
        let home = folder(&main, &project, false)?;
        return restore(root, &home, &identity, path, args);
    }
    let age =
        crate::queue_cmd::parse_lookback_at(&args.older_than, "--older-than", now, &chrono::Local)?;
    let cutoff = (now - age).timestamp_millis();
    if args.delete {
        let at = delete::At {
            root,
            store,
            main: &main,
            project: &project,
            identity: &identity,
            now,
            cutoff,
        };
        return delete::delete(&at, io);
    }
    let (mut report, files) = select(root, store, cutoff)?;
    if !args.archive {
        if let Some(n) = &note {
            report["unfinished"] = json!(n);
        }
        return Ok(show(report, report_text));
    }
    if files.is_empty() {
        return Ok(noted("No old mail to archive; no file was written.".into()));
    }
    let (path, report) = archive_step(root, &main, &project, &identity, now, report, &files)?;
    let (n, path) = (&report["mails"], path.display());
    let done = format!("{n} mails archived in {path}.");
    Ok(noted(done + " Nothing was deleted."))
}

// trace:STORY-4595 | ai:claude
/// The line `mailbox read` and `mailbox thread` add for an unknown ID when
/// this project has an archive folder: the mail may be in an archive.
pub(super) fn archive_hint(root: &Path, id: &str) -> Option<String> {
    let main = crate::main_worktree_root_from(&root.canonicalize().ok()?);
    let project = crate::schedule_driver::repo_hash8(&main.to_string_lossy());
    let dir = folder(&main, &project, false).ok()?;
    let id = crate::cast_recording::shell_quote(id);
    dir.is_dir()
        .then(|| format!("Old mail may be in an archive: aida mailbox purge --list {id}"))
}

// trace:STORY-4595 | ai:claude
/// The store holds no mail, in its folder or on its branch: at the start and
/// again right before a deletion moves its first file.
fn store_empty(store: &Path) -> Result<()> {
    let store_mail = entries(&canonical_dir(store))?;
    ensure!(store_mail.is_empty(), "the store holds mail");
    let mut git = aida_core::git_ops::host_fetch_git_command(store);
    // Inherited selectors would ask another repository, as `merge_head_present` knows.
    for key in aida_core::mailbox_logical::GIT_REPOSITORY_SELECTORS {
        git.env_remove(key);
    }
    let tree = git.args(["ls-tree", "HEAD", "--", "mailbox"]).output()?;
    ensure!(tree.status.success(), "cannot inspect the store branch");
    ensure!(tree.stdout.is_empty(), "the store branch holds mail");
    Ok(())
}

// trace:STORY-4595 | ai:claude
/// The archive step that `--archive` and `--delete` share: the chosen files
/// written, flushed, read back in full and named verified. Its path and header.
fn archive_step(
    root: &Path,
    main: &Path,
    project: &str,
    identity: &str,
    now: chrono::DateTime<Utc>,
    mut report: Value,
    files: &[Value],
) -> Result<(PathBuf, Value)> {
    // The header holds nothing whose size a sender chooses.
    report.as_object_mut().unwrap().remove("senders");
    // trace:STORY-4595 | ai:claude
    report.as_object_mut().unwrap().remove("unsafe");
    report["format"] = json!(2);
    report["project"] = json!(project);
    report["identity"] = json!(identity);
    report["time"] = json!(now);
    // trace:STORY-4595 | ai:claude
    let lines: u64 = files.iter().map(|r| r["line"].as_u64().unwrap()).sum();
    let size = lines + report.to_string().len() as u64 + 1;
    let (step, max) = ("archive a smaller step with a larger --older-than", limit());
    ensure!(
        size <= max,
        "the archive would hold {size} bytes, over {max}; {step}"
    );
    let folder = folder(main, project, true)?;
    let bytes = report["bytes"].as_u64().unwrap();
    let room = fs2::available_space(&folder)? / 2 >= bytes;
    ensure!(room, "less free space than twice {bytes} bytes");
    let dir = mailbox_dir(root);
    #[cfg(test)]
    tests::hook("write");
    let mut tmp = tempfile::NamedTempFile::new_in(&folder)?;
    let private = fs::Permissions::from_mode(0o600);
    tmp.as_file().set_permissions(private)?;
    let mut gzip = GzEncoder::new(&mut tmp, Compression::fast());
    writeln!(gzip, "{report}")?;
    // Each file read again: one that differs from the choice is not archived.
    for chosen in files {
        let name = chosen["path"].as_str().unwrap();
        let row = record(&dir, &dir.join(name));
        let same = row.as_ref().is_ok_and(|r| r["sha256"] == chosen["sha256"]);
        ensure!(
            same,
            "not verified, run it again: {} changed; nothing was deleted",
            name.escape_debug()
        );
        writeln!(gzip, "{}", row?)?;
    }
    gzip.finish()?.as_file().sync_all()?;
    let random = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), &random[..8]);
    let pending = folder.join(format!("{name}.unverified.jsonl.gz"));
    tmp.persist_noclobber(&pending)?;
    #[cfg(test)]
    tests::hook("verify");
    let p = pending.display();
    let retry = format!("not verified, run it again; {p} can be deleted. Nothing was deleted");
    // The files of the chosen mail listed again: one that came or went is missed.
    let known: HashSet<_> = files.iter().filter_map(|r| r["path"].as_str()).collect();
    let again = belonging(&dir, |id| known.contains(format!("{id}.json").as_str()))?;
    let path = |p: &PathBuf| {
        p.strip_prefix(&dir)
            .ok()?
            .to_str()
            .map(|p| known.contains(p))
    };
    let kept = again.iter().all(|(_, p)| path(p) == Some(true));
    let all = report["files"] == again.len() as u64 + report["mails"].as_u64().unwrap();
    ensure!(
        kept && all,
        "a file of the chosen mail came or went; {retry}"
    );
    let checked = inspect(&pending, &identity, None, Some(&dir));
    ensure!(checked.context(retry.clone())? == report, "{retry}");
    let final_path = folder.join(format!("{name}.jsonl.gz"));
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, &pending, CWD, &final_path, RenameFlags::NOREPLACE)?;
    // Both names live in this folder: flush it so the rename survives a crash.
    fs::File::open(&folder)?.sync_all()?;
    Ok((final_path, report))
}

// trace:STORY-4595 | ai:claude
/// The ID a mailbox file belongs to, by the names [`belonging`] knows.
fn owner(name: &str) -> Option<&str> {
    match name.split('/').collect::<Vec<_>>()[..] {
        [file] | [".deliveries", file] => file.strip_suffix(".json"),
        [".read-receipts", _, file] => file.strip_suffix(".txt"),
        [".deliveries", "handover", file] => Some(file.strip_suffix(".json")?.rsplit_once('.')?.0),
        _ => None,
    }
}

// trace:STORY-4595 | ai:claude
/// Write one archived file back in its place, never over another: 0 when
/// written, 1 when the same bytes are there, 2 when something else stays.
fn put(dir: &Path, row: &Value, bytes: &[u8], written: &mut BTreeSet<PathBuf>) -> Result<usize> {
    let target = dir.join(row["path"].as_str().context("path")?);
    let parent = target.parent().context("no folder")?;
    let folders: Vec<_> = parent
        .ancestors()
        .take_while(|a| a.starts_with(dir))
        .collect();
    for folder in folders.into_iter().rev() {
        // One that is there, or could not be made, is checked below.
        let _ = fs::DirBuilder::new().mode(0o700).create(folder);
        let meta = folder.symlink_metadata()?;
        let ours = meta.is_dir() && crate::show_negative::owned(&meta);
        ensure!(ours, "{} is a link or not your folder", folder.display());
    }
    // Bytes as archived; never writable by others, always by the owner.
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    let mode = row["mode"].as_u64().context("mode")? as u32 & 0o644 | 0o600;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    let time = file_time(row).context("time")?;
    tmp.as_file().set_modified(time)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&target) {
        Ok(_) => {
            written.insert(parent.to_path_buf());
            Ok(0)
        }
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let now = read_owned_regular_file(&target, CAP, |m| m.nlink() == 1);
            Ok([2, 1][usize::from(now.is_ok_and(|b| b == bytes))])
        }
        Err(e) => Err(e.error.into()),
    }
}

// trace:STORY-4595 | ai:claude
/// Bring back from a verified archive of `home` what is not in the mailbox:
/// side files first, then the mail, so no mail shows before its receipt.
fn restore(root: &Path, home: &Path, identity: &str, path: &Path, args: &Purge) -> Result<String> {
    let shown = path.to_string_lossy().escape_debug().to_string();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let here = path.parent() == Some(home);
    ensure!(here, "{shown} does not lie in {}", home.display());
    let unverified = name.ends_with(".unverified.jsonl.gz");
    ensure!(!unverified, "{shown} was never verified; archive again");
    ensure!(!root.join(".aida").is_symlink(), "linked mailbox parent");
    let mut file = open_archive(path).with_context(|| format!("cannot open {shown}"))?;
    // trace:STORY-4595 | ai:claude
    // Never beside a deletion, nor into a mailbox one left unfinished.
    let _lock = delete::lock(home)?;
    let id = args.id.as_deref();
    let header = read_archive(&mut file, identity, id, None, &mut |_, _| Ok(()));
    let header = header.with_context(|| format!("{shown} is damaged; nothing was written"))?;
    let asked = id.unwrap_or_default().escape_debug();
    let held = !header.is_null();
    ensure!(held, "{shown} does not hold {asked}; nothing was written");
    let need = 2 * (header["bytes"].as_u64().unwrap() + 4096 * header["files"].as_u64().unwrap());
    let room = fs2::available_space(root)? >= need;
    ensure!(room, "less free space than {need} bytes");
    let dir = mailbox_dir(root);
    // trace:STORY-4595 | ai:claude
    // A missing mailbox is made as the message writer makes it, with its
    // identity, so the restore holds a permit; what is there is our folder.
    let meta = dir.symlink_metadata();
    let absent = (meta.as_ref()).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let ours = absent || meta.is_ok_and(|m| m.is_dir() && crate::show_negative::owned(&m));
    let why = format!("{} is a link or not your folder", dir.display());
    ensure!(ours, "{why}; nothing was written");
    // trace:STORY-4595 | ai:claude
    if let Some(note) = delete::note(root) {
        anyhow::bail!("{note} Nothing was written.");
    }
    aida_core::mailbox::mailbox_dir_guard(&dir)?;
    aida_core::mailbox::ensure_local_mailbox_dir(root)?;
    #[cfg(test)]
    tests::hook("restore");
    let coverage = aida_core::mailbox_lifecycle::cover_local_write(root)?;
    // Files written, already there, other there; mails written.
    let (mut counts, mut differ, mut written) = ([0; 4], Vec::new(), BTreeSet::new());
    let mut passes = Ok(Value::Null);
    for mails in [false, true] {
        passes = read_archive(&mut file, identity, None, None, &mut |row, bytes| {
            let name = row["path"].as_str().unwrap_or_default();
            if name.contains('/') == mails || id.is_some_and(|id| owner(name) != Some(id)) {
                return Ok(());
            }
            let state = put(&dir, row, bytes, &mut written)?;
            counts[state] += 1;
            counts[3] += usize::from(mails && state == 0);
            // A receipt or record that differs is newer than the archive.
            if mails && state == 2 {
                differ.push(name.escape_debug().to_string());
            }
            Ok(())
        });
        if passes.is_err() {
            break;
        }
        #[cfg(test)]
        tests::hook("mails");
    }
    let flushed = (written.iter()).try_for_each(|f| fs::File::open(f)?.sync_all());
    // trace:STORY-4595 | ai:claude
    if let Err(e) = passes {
        let n = counts[0];
        anyhow::bail!("stopped after {n} files were written; what is there stays, run it again after the cause is gone: {e:#}");
    }
    flushed?;
    // Every file is in place; a row left behind is reaped later.
    if let aida_core::mailbox_lifecycle::AdmissionCoverage::Admitted(permit) = coverage {
        let _ = permit.complete();
    }
    let [files, there, other, mails] = counts;
    let (s, they) = [("", "they are"), ("s", "it is")][usize::from(other == 1)];
    let mut out = format!("{mails} mails restored ({files} files); {there} files were already there; {other} differ{s} and stay{s} as {they}.");
    if mails > 0 {
        out += "\nMail that nobody had read counts as unread again, and its seat can be reminded of it.";
    }
    let differ = differ.join(", ");
    ensure!(
        differ.is_empty(),
        "{out}\nThis mail differs from its archive and stays: {differ}"
    );
    Ok(out)
}

#[cfg(test)]
#[path = "tests/story_4595_mailbox_purge.rs"]
mod tests;

// trace:STORY-4595 | ai:claude
#[path = "mailbox_purge_delete.rs"]
mod delete;
