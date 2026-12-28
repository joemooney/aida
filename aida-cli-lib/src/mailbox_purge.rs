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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

/// Largest mailbox file and archive line read; largest archive unpacked.
const CAP: u64 = 1 << 20;
const LIMIT: u64 = 256 << 20;
/// Most bytes of a mail beside its body; real mail has under 1 KiB. The
/// choice holds these several times in memory, so a mail with more stays.
const HEADER: usize = 16 << 10;

// trace:STORY-4595 | ai:claude
/// The watermark inputs before the shared reader opens them: the mailbox
/// folder and `.read` must be owned folders, and every entry of `.read` an
/// owned regular file, opened without following a link or waiting on a pipe.
fn check_marks(dir: &Path) -> Result<()> {
    for folder in [dir.to_path_buf(), dir.join(".read")] {
        let meta = folder.symlink_metadata();
        let ours = meta.map_or(true, |m| m.is_dir() && crate::show_negative::owned(&m));
        ensure!(ours, "{} is a link or not your folder", folder.display());
    }
    for path in entries(&dir.join(".read"))? {
        open(&path).with_context(|| format!("read mark {} refused", path.display()))?;
    }
    Ok(())
}

// trace:STORY-4595 | ai:claude
/// The old mail of the local mailbox that may leave it, with every file that
/// belongs to it (`ID.json`, its delivery records and read receipts), and
/// the report. Old is the timestamp inside the mail, never the file time.
/// Every doubt keeps the mail: a later step deletes what this chooses.
fn select(root: &Path, store: &Path, cutoff: i64) -> Result<(Value, Vec<Value>)> {
    let dir = mailbox_dir(root);
    ensure!(!root.join(".aida").is_symlink(), "linked mailbox parent");
    check_marks(&dir)?;
    let readers = entries(&dir.join(".read-receipts"))?;
    let (mut stay, mut mail) = (BTreeMap::new(), Vec::new());
    let mut recent = HashSet::new();
    for path in entries(&dir)? {
        if path.extension() != Some("json".as_ref()) {
            continue;
        }
        let Ok(row) = record(&dir, &path) else {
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
                mail.push((m, row));
            }
            _ => {
                // An undated mail may be new: its thread stays whole. All mail
                // with a larger thread ID is too large itself, and stays.
                let raw = serde_json::from_str::<Value>(content).unwrap_or_default();
                let thread = raw["thread_id"].as_str().filter(|t| t.len() <= HEADER);
                recent.extend(thread.map(str::to_owned));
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
    let evidence = ReadEvidence::load(root)?;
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
            Recipient::Agent(to) => vec![to.clone(), clean(to)],
            Recipient::Broadcast => everybody.iter().cloned().collect(),
        };
        let own = |k: &String| *k == m.from || clean(k) == clean(&m.from);
        let mut others = keys.iter().filter(|k| !own(k));
        others.any(|k| evidence.list_read_by(k, m, &reads))
    };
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
    let (mut times, mut unread_going) = (Vec::new(), 0);
    // Unanswered requests: between seats, from a person to a seat, to everybody.
    let mut unanswered = [0; 3];
    let (mut senders, mut chosen, mut files) = (BTreeMap::new(), HashSet::new(), Vec::new());
    for (m, row) in mail.iter().zip(rows) {
        // An unclear name counts as a person for the sender and the asked.
        let person = maybe_person(&m.from);
        let request = m.intent == Intent::Request;
        let to_person = match &m.to {
            Recipient::Agent(to) if maybe_person(to) => Some(to),
            _ => None,
        };
        let unread = !read(m);
        let reason = if recent.contains(&m.thread_id) {
            "newer_mail_in_its_thread"
        } else if unread && m.urgent {
            "urgent_and_unread"
        } else if unread && person {
            "unread_from_a_person"
        } else if request && to_person.is_some_and(|to| !closed(m, to)) {
            "unanswered_question_to_a_person"
        } else {
            if request && to_person.is_none() && !replies.contains_key(m.id.as_str()) {
                let everybody = matches!(m.to, Recipient::Broadcast);
                unanswered[[usize::from(person), 2][usize::from(everybody)]] += 1;
            }
            unread_going += usize::from(unread);
            *senders.entry(crate::mail_key(&m.from)).or_insert(0) += 1;
            times.push(m.timestamp);
            chosen.insert(m.id.as_str());
            files.push(row);
            continue;
        };
        *stay.entry(reason).or_insert(0) += 1;
    }
    // Receipt lookups inside the loop can find the evidence partial too.
    partial |= evidence.partial();
    // A file belongs to a mail only by its exact ID, in the form its writer
    // uses: `<ID>.txt` receipts, `<ID>.json` delivery records and
    // `<ID>.<recipient UUID>.json` handovers (`handover_file_name`).
    let deliveries = [
        (dir.join(".deliveries"), false),
        (dir.join(".deliveries/handover"), true),
    ];
    for (folder, handover) in readers.into_iter().map(|r| (r, false)).chain(deliveries) {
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
            if id.is_some_and(|id| chosen.contains(id)) {
                files.push(record(&dir, &path)?);
            }
        }
    }
    let bytes: u64 = files.iter().map(|r| r["size"].as_u64().unwrap()).sum();
    let report = json!({
        "cutoff": cutoff, "mails": times.len(), "bytes": bytes, "unanswered": {"between_seats": unanswered[0], "person_to_seat": unanswered[1], "to_everybody": unanswered[2]},
        "stay": stay.values().sum::<usize>(), "reasons": stay, "files": files.len(),
        "oldest": times.iter().min(), "newest": times.iter().max(), "unread": unread_going,
        "senders": senders, "partial": partial, "people_unreadable": !roster
    });
    Ok((report, files))
}

/// One archive line: an owned, single-link regular file of at most [`CAP`].
fn record(dir: &Path, path: &Path) -> Result<Value> {
    let bytes = read_owned_regular_file(path, CAP, |m| m.nlink() == 1)?;
    let meta = path.symlink_metadata()?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let text = std::str::from_utf8(&bytes);
    Ok(json!({
        "path": path.strip_prefix(dir)?, "mode": meta.mode() & 0o777, "mtime": meta.mtime(), "size": bytes.len(),
        "sha256": hash, "base64": text.is_err(), "content": text.map(str::to_owned).unwrap_or_else(|_| STANDARD.encode(bytes))
    }))
}

/// Read a whole archive back, bounded, checking every path and hash; with
/// `live`, every line must also equal the mailbox file now. The header, or
/// null when `id` is given and the archive does not hold it.
fn inspect(path: &Path, project: &str, id: Option<&str>, live: Option<&Path>) -> Result<Value> {
    let (file, meta) = open(path)?;
    let private = meta.mode() & 0o777 == 0o600 && meta.len() <= LIMIT;
    ensure!(private, "not a private file");
    let mut gzip = GzDecoder::new(BufReader::new(file));
    let mut lines = BufReader::new(gzip.by_ref().take(LIMIT + 1));
    let mut line = String::new();
    lines.by_ref().take(8 * CAP).read_line(&mut line)?;
    let header: Value = serde_json::from_str(&line)?;
    let ours = header["format"] == 1 && header["project"] == project;
    ensure!(ours, "foreign archive");
    let (mut paths, mut found) = (HashSet::new(), id.is_none());
    line.clear();
    while lines.by_ref().take(8 * CAP).read_line(&mut line)? != 0 {
        ensure!(line.ends_with('\n'), "line too long or cut");
        let row: Value = serde_json::from_str(&line)?;
        line.clear();
        let name = row["path"].as_str().context("missing path")?;
        ensure!(paths.insert(name.to_owned()), "duplicate path");
        let parts: Vec<_> = name.split('/').collect();
        let plain = parts.iter().all(|s| !matches!(*s, "" | "." | ".."));
        ensure!(plain, "bad path");
        match parts.as_slice() {
            [file] if file.ends_with(".json") => found |= file.strip_suffix(".json") == id,
            [".deliveries", _] | [".deliveries", "handover", _] | [".read-receipts", _, _] => (),
            _ => anyhow::bail!("path outside the mail folders"),
        }
        let content = row["content"].as_str().context("missing content")?;
        let bytes = match row["base64"].as_bool() {
            Some(true) => STANDARD.decode(content)?,
            Some(false) => content.as_bytes().to_vec(),
            None => anyhow::bail!("invalid encoding"),
        };
        let hash = format!("{:x}", Sha256::digest(bytes));
        ensure!(row["sha256"] == hash, "wrong hash");
        let now = live.map(|dir| record(dir, &dir.join(name)).ok());
        let same = now.is_none_or(|n| n.as_ref() == Some(&row));
        ensure!(same, "{name} changed");
    }
    let small = lines.into_inner().limit() > 0;
    let rest = gzip.into_inner().fill_buf()?.is_empty();
    ensure!(small && rest, "too large or trailing data");
    ensure!(header["files"] == paths.len(), "files missing");
    Ok(if found { header } else { Value::Null })
}

/// `~/.local/share/aida/mail-archive/<project>`, created 0700 whatever the
/// umask. No level may be a link or belong to somebody else; the two levels
/// this command owns must also be writable by their owner only.
fn folder(main: &Path, project: &str, create: bool) -> Result<std::path::PathBuf> {
    let mut dir = crate::home_dir().context("missing home")?.canonicalize()?;
    ensure!(!dir.starts_with(main), "archive inside project");
    let owner = dir.metadata()?.uid();
    let levels = [".local", "share", "aida", "mail-archive", project];
    for (level, part) in levels.iter().enumerate() {
        dir.push(part);
        if create && !dir.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        let Ok(meta) = dir.symlink_metadata() else {
            continue;
        };
        let ours = meta.is_dir() && meta.uid() == owner;
        ensure!(ours, "{} is a link or not your folder", dir.display());
        if level >= 3 {
            crate::land_bindings::private(&meta, &dir, true)?;
        }
    }
    Ok(dir)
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
    out += &format!("\n{} mails stay:", r["stay"]);
    for (reason, n) in r["reasons"].as_object().into_iter().flatten() {
        out += &format!("\n  {n}: {}", reason.replace('_', " "));
    }
    out + "\nNothing was changed."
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
    let checkout = crate::find_project_root()?.canonicalize()?;
    let main = crate::main_worktree_root_from(&checkout);
    let local = checkout == main && checkout.join(".git").is_dir() && root.canonicalize()? == main;
    let at = main.display();
    ensure!(local, "a work folder or seat clone: run it in {at}");
    let store_mail = entries(&canonical_dir(store))?;
    ensure!(store_mail.is_empty(), "the store holds mail");
    let mut git = aida_core::git_ops::host_fetch_git_command(store);
    let tree = git.args(["ls-tree", "HEAD", "--", "mailbox"]).output()?;
    ensure!(tree.status.success(), "cannot inspect the store branch");
    ensure!(tree.stdout.is_empty(), "the store branch holds mail");
    let show = |v: Value, text: fn(&Value) -> String| match args.json {
        true => v.to_string(),
        false => text(&v),
    };
    // The project key the scheduler already uses for this main folder.
    let project = crate::schedule_driver::repo_hash8(&main.to_string_lossy());
    if let Some(id) = &args.list {
        let mut rows = Vec::new();
        for path in entries(&folder(&main, &project, false)?)? {
            if path.extension() != Some("gz".as_ref()) {
                continue;
            }
            let result = inspect(&path, &project, id.as_deref(), None);
            let mut row = result.unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
            if !row.is_null() {
                let pending = path.to_string_lossy().ends_with(".unverified.jsonl.gz");
                row["verified"] = json!(row["error"].is_null() && !pending);
                row["path"] = json!(path);
                rows.push(row);
            }
        }
        return Ok(show(json!(rows), list_text));
    }
    let now = Utc::now();
    let age =
        crate::queue_cmd::parse_lookback_at(&args.older_than, "--older-than", now, &chrono::Local)?;
    let (mut report, files) = select(root, store, (now - age).timestamp_millis())?;
    if !args.archive {
        return Ok(show(report, report_text));
    }
    if files.is_empty() {
        return Ok("No old mail to archive; no file was written.".into());
    }
    let folder = folder(&main, &project, true)?;
    let bytes = report["bytes"].as_u64().unwrap();
    let room = fs2::available_space(&folder)? / 2 >= bytes;
    ensure!(room, "less free space than twice {bytes} bytes");
    // The header holds nothing whose size a sender chooses.
    report.as_object_mut().unwrap().remove("senders");
    report["format"] = json!(1);
    report["project"] = json!(project);
    report["time"] = json!(now);
    let mut tmp = tempfile::NamedTempFile::new_in(&folder)?;
    let private = fs::Permissions::from_mode(0o600);
    tmp.as_file().set_permissions(private)?;
    let mut gzip = GzEncoder::new(&mut tmp, Compression::fast());
    writeln!(gzip, "{report}")?;
    for row in &files {
        writeln!(gzip, "{row}")?;
    }
    gzip.finish()?.as_file().sync_all()?;
    let random = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), &random[..8]);
    let pending = folder.join(format!("{name}.unverified.jsonl.gz"));
    tmp.persist_noclobber(&pending)?;
    #[cfg(test)]
    tests::before_verify();
    let p = pending.display();
    let retry = format!("not verified, run it again; {p} can be deleted. Nothing was deleted");
    let checked = inspect(&pending, &project, None, Some(&mailbox_dir(root)));
    ensure!(checked.context(retry.clone())? == report, "{retry}");
    let final_path = folder.join(format!("{name}.jsonl.gz"));
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, &pending, CWD, &final_path, RenameFlags::NOREPLACE)?;
    // Both names live in this folder: flush it so the rename survives a crash.
    fs::File::open(&folder)?.sync_all()?;
    let (n, path) = (&report["mails"], final_path.display());
    let done = format!("{n} mails archived in {path}.");
    Ok(done + " Nothing was deleted.")
}

#[cfg(test)]
#[path = "tests/story_4595_mailbox_purge.rs"]
mod tests;
