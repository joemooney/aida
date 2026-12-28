// trace:STORY-4595 | ai:claude
use super::{mailbox_migration::directory_entries as entries, Purge};
use crate::mailbox_store::*;
use crate::show_negative::{open_owned_regular_file as open, read_owned_regular_file};
use aida_core::mailbox::{normalize_timestamp, Intent, Message, Recipient};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

/// Largest mailbox file and archive line read; largest archive unpacked.
const CAP: u64 = 1 << 20;
const LIMIT: u64 = 256 << 20;

/// The old mail of the local mailbox that may leave it, with every file that
/// belongs to it (`ID.json`, its delivery records and read receipts), and
/// the report. Old is the timestamp inside the mail, never the file time.
fn select(root: &Path, cutoff: i64) -> Result<(Value, Vec<Value>)> {
    let dir = mailbox_dir(root);
    ensure!(!root.join(".aida").is_symlink(), "linked mailbox parent");
    let evidence = ReadEvidence::load(root)?;
    let readers = entries(&dir.join(".read-receipts"))?;
    let keys = crate::known_mail_keys(root);
    let (mut stay, mut mail) = (BTreeMap::new(), Vec::new());
    let (mut recent, mut replies) = (HashSet::new(), HashSet::new());
    for path in entries(&dir)? {
        if path.extension() != Some("json".as_ref()) {
            continue;
        }
        let parse = |r: &Value| serde_json::from_str::<Message>(r["content"].as_str().unwrap());
        match record(&dir, &path).map(|r| (parse(&r), r)) {
            Ok((Ok(mut m), row)) if m.timestamp > 0 && path.file_stem() == Some(m.id.as_ref()) => {
                m.timestamp = normalize_timestamp(Some(m.timestamp), None);
                if m.timestamp >= cutoff {
                    recent.insert(m.thread_id.clone());
                }
                replies.extend(m.in_reply_to.clone());
                mail.push((m, row));
            }
            Ok(_) => *stay.entry("cannot_be_parsed").or_insert(0) += 1,
            Err(_) => *stay.entry("unsafe_or_unreadable").or_insert(0) += 1,
        }
    }
    let (mut times, mut unanswered) = (Vec::new(), 0);
    let (mut chosen, mut files) = (HashSet::new(), Vec::new());
    for (m, row) in mail {
        let person = crate::is_person_address(&m.from);
        let question = m.intent == Intent::Request && !replies.contains(&m.id);
        let human = matches!(&m.to, Recipient::Agent(to) if crate::is_person_address(to));
        // The sender's own receipt is no evidence that anybody read the mail.
        let sender = sanitize_id(&crate::mail_key(&m.from));
        let local = readers.iter().filter_map(|p| p.file_name()?.to_str());
        let known = keys.iter().chain(evidence.watermarks.keys());
        let mut all = local.chain(known.map(String::as_str));
        let reader = |k: &&str| sanitize_id(&crate::mail_key(k)) != sender;
        let unread = (m.urgent || person) && !all.filter(reader).any(|k| evidence.read_by(k, &m));
        let reason = if recent.contains(&m.thread_id) {
            "newer_mail_in_its_thread"
        } else if unread && m.urgent {
            "urgent_and_unread"
        } else if unread {
            "unread_from_a_person"
        } else if question && human {
            "unanswered_question_to_a_person"
        } else {
            unanswered += usize::from(question);
            times.push(m.timestamp);
            chosen.insert(m.id);
            files.push(row);
            continue;
        };
        *stay.entry(reason).or_insert(0) += 1;
    }
    let deliveries = [dir.join(".deliveries"), dir.join(".deliveries/handover")];
    for folder in readers.into_iter().chain(deliveries) {
        for path in entries(&folder)? {
            let name = path.file_stem().and_then(|s| s.to_str()).context("name")?;
            if chosen.contains(name.split('.').next().unwrap()) {
                files.push(record(&dir, &path)?);
            }
        }
    }
    let bytes: u64 = files.iter().map(|r| r["size"].as_u64().unwrap()).sum();
    let report = json!({
        "cutoff": cutoff, "mails": times.len(), "bytes": bytes, "unanswered": unanswered,
        "stay": stay.values().sum::<usize>(), "reasons": stay, "files": files.len(),
        "oldest": times.iter().min(), "newest": times.iter().max()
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
    out += &format!(", dated {old} to {new}; {} are unanswered", r["unanswered"]);
    out += &format!(" requests between seats.\n{} mails stay:", r["stay"]);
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
    let age = crate::queue_cmd::parse_lookback(&args.older_than, "--older-than")?;
    let (mut report, files) = select(root, (now - age).timestamp_millis())?;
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
