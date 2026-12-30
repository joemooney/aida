// trace:STORY-4595 | ai:claude
//! `aida mailbox purge --delete`: old mail deleted for good after a verified
//! archive. Nothing is moved. Each mail and its records are read in place
//! and compared with their archive lines, their handles held open; then,
//! under the writers' lock while no other writer holds a permit, each name
//! is looked at once more and removed directly after, or left untouched.
use super::*;
use aida_core::mailbox_lifecycle::LocalPermit;
use rustix::fd::OwnedFd;
use rustix::fs::{self as rfs, AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::time::{Duration, Instant};

/// How long one mail waits for the other writers of its mailbox.
pub(super) const QUIET: Duration = Duration::from_secs(10);

/// Where a deletion reads its answer and writes its report and question.
pub(super) struct Io<'a> {
    pub(super) input: &'a mut dyn BufRead,
    pub(super) out: &'a mut dyn Write,
    pub(super) err: &'a mut dyn Write,
}

/// What `run` resolved before the deletion: one cutoff for both choices.
pub(super) struct At<'a> {
    pub(super) root: &'a Path,
    pub(super) store: &'a Path,
    pub(super) main: &'a Path,
    pub(super) project: &'a str,
    pub(super) identity: &'a str,
    pub(super) now: chrono::DateTime<Utc>,
    pub(super) cutoff: i64,
}

// trace:STORY-4595 | ai:claude
/// Only a person at a plain terminal: `interactive_operator_context` judges;
/// the refusal says which of its conditions failed.
pub(super) fn person() -> Result<()> {
    let env = aida_core::exec_context::Environment::capture();
    if crate::gate::seat_authority::interactive_operator_context(&env).is_ok() {
        return Ok(());
    }
    use crate::gate::{kernel_deps as k, seat_authority as s};
    let set = |key| env.get(key).map(|v| v.to_string_lossy().trim().to_owned());
    let agent = [set("AIDA_AGENT_NAME"), set("AIDA_AGENT_TYPE")];
    let agent = agent.iter().flatten().any(|v| !v.is_empty());
    let tty = k::authority_stdin_is_terminal() && k::authority_stderr_is_terminal();
    let grant = s::current_grant_selector().is_some() || env.get(s::GRANT_FILE_ENV).is_some();
    let headless = env.get("AIDA_HEADLESS").is_some_and(|v| !v.is_empty());
    let deputy = [k::DEPUTY_JOB_ENV, k::DEPUTY_SHELL_JOB_ENV];
    let causes = [
        (agent, "a managed agent session"),
        (!tty, "no terminal at input or error output"),
        (grant, "a seat grant"),
        (headless, "a headless session"),
        (deputy.iter().any(|d| env.get(d).is_some()), "a deputy job"),
        (crate::gate::ledger::contained(), "a contained session"),
    ];
    let found: Vec<_> = causes.iter().filter(|c| c.0).map(|c| c.1).collect();
    let why = match found.is_empty() {
        true => "no single cause was found".to_owned(),
        false => found.join(", "),
    };
    anyhow::bail!("only a person at a plain terminal can delete mail ({why}); open a plain terminal outside a seat and run it there. Nothing was changed.")
}

/// An age below 7 days is refused: a typing error must not reach this week.
pub(super) fn young(older_than: &str, now: chrono::DateTime<Utc>) -> Result<()> {
    let age = crate::queue_cmd::parse_lookback_at(older_than, "--older-than", now, &chrono::Local)?;
    let week = "--delete takes only mail older than 7 days, so that a typing error cannot reach this week's mail; nothing was changed";
    ensure!(age >= chrono::Duration::days(7), "{week}");
    Ok(())
}

// trace:STORY-4595 | ai:claude
/// The one lock of deletion and restore: the handle of the mailbox folder
/// itself, opened without following a link; one try, nothing written.
pub(super) fn lock(dir: &Path) -> Result<OwnedFd> {
    // Its parent only walked through, where the system can. trace:STORY-4595 | ai:claude
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    let search = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    let search = OFlags::RDONLY;
    let aida = opendir(rfs::CWD, dir.parent().context("no folder")?, search)?;
    let fd = opendir(&aida, dir.file_name().context("no folder")?, OFlags::RDONLY)?;
    let busy = "another deletion or restore of this mail is running; nothing was changed";
    match rfs::flock(&fd, rfs::FlockOperation::NonBlockingLockExclusive) {
        Err(Errno::WOULDBLOCK) => anyhow::bail!("{busy}"),
        taken => taken?,
    }
    Ok(fd)
}

// trace:STORY-4595 | ai:claude
/// Delete old mail: the choice first; nothing to delete writes nothing.
/// Then lock, permit and the choice again, the archive written from it and
/// the typed number deletes. `wait`: per mail, for other writers.
pub(super) fn delete(at: &At, io: &mut Io, wait: Duration) -> Result<String> {
    let (report, files) = select(at.root, at.store, at.cutoff)?;
    ensure!(
        report["complete"] == true,
        "{}",
        incomplete(at.root, &report)
    );
    if files.is_empty() {
        writeln!(io.out, "{}", report_text(&report))?;
        return Ok("No old mail to delete; no archive was written.".into());
    }
    let held = lock(&mailbox_dir(at.root))?;
    let mailbox = Mailbox(HashMap::from([(String::new(), held)]));
    use aida_core::mailbox_lifecycle::{cover_local_write, AdmissionCoverage as Cover};
    let permit = match cover_local_write(at.root)? {
        Cover::Admitted(permit) => permit,
        Cover::Uncovered(why) => {
            let why = why.unwrap_or_else(|| "no Git repository".into());
            anyhow::bail!("this mailbox gives no write permit ({why}); nothing was changed")
        }
    };
    let done = fresh(at, &permit, mailbox, io, wait)?;
    let _ = permit.complete();
    Ok(done)
}

fn fresh(
    at: &At,
    permit: &LocalPermit,
    mut mailbox: Mailbox,
    io: &mut Io,
    wait: Duration,
) -> Result<String> {
    let (root, (report, files)) = (at.root, select(at.root, at.store, at.cutoff)?);
    ensure!(report["complete"] == true, "{}", incomplete(root, &report));
    writeln!(io.out, "{}", report_text(&report))?;
    if files.is_empty() {
        return Ok("No old mail to delete; no archive was written.".into());
    }
    let (main, project, identity) = (at.main, at.project, at.identity);
    let (path, header) = archive_step(root, main, project, identity, at.now, report, &files)?;
    let shown = path.display();
    writeln!(io.out, "{} mails archived in {shown}.", header["mails"])?;
    #[cfg(test)]
    tests::hook("archived");
    let kept = |e: anyhow::Error| anyhow::anyhow!("{e:#}; nothing was deleted. Archive: {shown}");
    let archive = checked(&path, identity).map_err(kept)?;
    // Its rows are the files of the choice shown: each once, same bytes.
    let text = |r: &Value, k: &str| r[k].as_str().unwrap_or_default().to_owned();
    let chosen = files.iter();
    let mut chosen: Vec<_> = chosen
        .map(|r| (text(r, "path"), text(r, "sha256"), r["size"].as_u64()))
        .collect();
    let rows = archive.rows.iter();
    let mut rows: Vec<_> = rows
        .map(|(p, l)| (p.clone(), l.0.clone(), Some(l.1)))
        .collect();
    chosen.sort();
    rows.sort();
    let changed = "the archive is not the choice that was shown";
    ensure!(
        archive.header == header && rows == chosen,
        "{changed}; nothing was deleted. Archive: {shown}"
    );
    let n = header["mails"].as_u64().unwrap_or_default();
    let question = format!("Type the number of mails to delete them ({n}): ");
    typed(io, &question, n, &path)?;
    #[cfg(test)]
    tests::hook("typed");
    // The choice again with the first cutoff: what stays now, stays.
    let (again, going) = select(root, at.store, at.cutoff)?;
    let why = format!(
        "{}\nNothing was deleted. Archive: {shown}",
        incomplete(root, &again)
    );
    ensure!(again["complete"] == true, "{why}");
    let going: HashMap<_, _> = going
        .iter()
        .map(|r| (r["path"].as_str(), r["sha256"].as_str()))
        .collect();
    #[cfg(test)]
    tests::hook("chosen");
    // The person, the archive and the store again, before the first removal.
    person()?;
    archive.same(&path)?;
    store_empty(at.store).map_err(kept)?;
    let mut records: HashMap<&str, Vec<(&str, &Line)>> = HashMap::new();
    for (p, line) in archive.rows.iter().filter(|(p, _)| p.contains('/')) {
        let id = owner(p).unwrap_or_default();
        records.entry(id).or_default().push((p, line));
    }
    // trace:BUG-3117 | ai:codex
    let mut deleted = Vec::with_capacity(files.len());
    let mut c = [0; 4]; // Deleted mails, deleted files, stays now, differs.
    let passes = (|| -> Result<()> {
        for (p, line) in archive.rows.iter().filter(|(p, _)| !p.contains('/')) {
            if going.get(&Some(p.as_str())) != Some(&Some(line.0.as_str())) {
                c[2] += 1;
                continue;
            }
            // Outside the lock: everything slow, each handle kept open.
            let Some(mail) = mailbox.look(p, line, &mut c[3])? else {
                continue;
            };
            let (mut held, of) = (Vec::new(), owner(p).and_then(|id| records.get(id)));
            for (r, line) in of.into_iter().flatten() {
                held.extend(mailbox.look(r, line, &mut 0)?);
            }
            #[cfg(test)]
            tests::hook("read");
            let (deadline, mailbox) = (Instant::now() + wait, &mailbox);
            let gone = permit.while_quiet(deadline, || -> Result<()> {
                archive.sealed(&path)?;
                if !mailbox.remove(&mail)? {
                    c[3] += 1;
                    return Ok(());
                }
                deleted.push(p.as_str());
                c[0] += 1;
                c[1] += 1;
                #[cfg(test)]
                tests::hook("removed");
                // Never while a file of its mail's name is there.
                for record in &held {
                    if mailbox.there(p)? || !mailbox.remove(record)? {
                        continue;
                    }
                    c[1] += 1;
                    #[cfg(test)]
                    tests::hook("record");
                }
                Ok(())
            });
            gone??;
            #[cfg(test)]
            tests::hook("mail");
        }
        Ok(())
    })();
    // Count once, outside the lock. A stopped run reports only the last deletion.
    let result = passes.and(mailbox.flush());
    let scope = if result.is_err() {
        &deleted[deleted.len().saturating_sub(1)..]
    } else {
        &deleted[..]
    };
    let ids: HashSet<_> = scope.iter().copied().filter_map(owner).collect();
    let remaining = if ids.is_empty() {
        Ok(0)
    } else {
        belonging(&mailbox_dir(root), |id| ids.contains(id)).map(|rows| rows.len())
    };
    if let Err(e) = result {
        let left = match remaining {
            Ok(0) => String::new(),
            Ok(n) => format!(" {n} receipts or delivery records of the last mail stay; without their mail they have no effect."),
            Err(_) => " The number of receipts or delivery records of the last mail that stay is not known.".into(),
        };
        anyhow::bail!("stopped after {} mails were deleted; the rest is in place.{left} Archive: {shown}. The same command goes on: {e:#}", c[0]);
    }
    let back = crate::cast_recording::shell_quote(&path.to_string_lossy());
    let mut out = format!("{} mails deleted ({} files). Archive: {shown}. Bring them back with: aida mailbox purge --restore {back}", c[0], c[1]);
    if c[2] + c[3] > 0 {
        out += &format!("\n{} archived mails stay: {} have a reason to stay now or changed after the archive was written, {} differ from the archive or a new file took their place.", c[2] + c[3], c[2], c[3]);
    }
    match remaining {
        Ok(0) => {}
        Ok(n) => out += &format!("\n{n} receipts or delivery records stay: they differ from the archive, or a new mail has their mail's name, or came during the deletion."),
        Err(_) => out += "\nThe number of receipts or delivery records that stay is not known.",
    }
    Ok(out)
}

/// Why nothing is deleted on an incomplete choice: the report's causes and
/// the work folders git lists that are gone from disk.
fn incomplete(root: &Path, report: &Value) -> String {
    let text = report_text(report);
    let mut out = format!("{text}\nNothing is deleted while not everything could be checked.");
    let folders = aida_core::mailbox_logical::worktree_paths(root).unwrap_or_default();
    let missing = |p: &&PathBuf| {
        p.symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let gone = folders.iter().filter(missing);
    let gone: Vec<_> = gone
        .map(|p| p.to_string_lossy().escape_debug().to_string())
        .collect();
    if !gone.is_empty() {
        out += &format!("\nGit still lists work folders that are gone from disk: {}. `git worktree prune` takes them off its list, if you decide to run it.", gone.join(", "));
    }
    out
}

/// Asks for the number; only exactly it, blanks around it, goes on.
fn typed(io: &mut Io, question: &str, n: u64, path: &Path) -> Result<()> {
    write!(io.err, "{question}")?;
    io.err.flush()?;
    let mut line = Vec::new();
    let read = Read::take(&mut *io.input, 65).read_until(b'\n', &mut line);
    let line = line.strip_suffix(b"\n").unwrap_or(&line);
    let answer = std::str::from_utf8(line).ok().filter(|_| line.len() <= 64);
    let answer = answer.map(|a| a.trim_matches([' ', '\t', '\r']));
    let right = read.is_ok() && answer == Some(n.to_string().as_str());
    ensure!(right, "Nothing was changed. Archive: {}", path.display());
    Ok(())
}

/// What an archive line says of its file: its sha256 and its size.
struct Line(String, u64);

/// A verified archive held open: its lines as checked, and the file itself.
struct Archive {
    file: fs::File,
    id: (u64, u64),
    stamp: Stamp,
    hash: Vec<u8>,
    rows: Vec<(String, Line)>,
    header: Value,
}

/// The full check of the flushed archive on the handle that stays open.
fn checked(path: &Path, identity: &str) -> Result<Archive> {
    let (mut file, mut rows) = (open_archive(path)?, Vec::new());
    let hash = whole(&file)?;
    let header = read_archive(&mut file, identity, None, None, &mut |row, _| {
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
        let line = Line(text("sha256"), row["size"].as_u64().unwrap_or_default());
        rows.push((text("path"), line));
        Ok(())
    })?;
    let meta = file.metadata()?;
    // Only an archive a deletion relies on must have one link.
    ensure!(meta.nlink() == 1, "the archive has more than one link");
    ensure!(
        whole(&file)? == hash,
        "the archive changed while it was checked"
    );
    let (id, stamp) = ((meta.dev(), meta.ino()), stamp(&rfs::fstat(&file)?));
    Ok(Archive {
        file,
        id,
        stamp,
        hash,
        rows,
        header,
    })
}

/// What the last look compares of a file: device, inode and links; size,
/// mtime and ctime with nanoseconds. trace:STORY-4595 | ai:claude
type Stamp = ([u64; 3], [i64; 5]);

#[allow(clippy::unnecessary_cast)] // the field types differ between platforms
fn stamp(st: &rfs::Stat) -> Stamp {
    let ids = [st.st_dev as u64, st.st_ino as u64, st.st_nlink as u64];
    let m = [st.st_mtime as i64, st.st_mtime_nsec as i64];
    let c = [st.st_ctime as i64, st.st_ctime_nsec as i64];
    (ids, [st.st_size as i64, m[0], m[1], c[0], c[1]])
}

/// Whether the bytes of `file`, read from its start, are those of `line`.
fn holds(mut file: &fs::File, line: &Line) -> Result<bool> {
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(CAP + 1).read_to_end(&mut bytes)?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    Ok(bytes.len() as u64 == line.1 && hash == line.0)
}

fn whole(mut file: &fs::File) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut sha = Sha256::new();
    std::io::copy(&mut file.take(limit() + 1), &mut sha)?;
    Ok(sha.finalize().to_vec())
}

impl Archive {
    /// The path is still this file, with the bytes that were checked, and
    /// both pass the checks of the opening. trace:STORY-4595 | ai:claude
    fn same(&self, path: &Path) -> Result<()> {
        let (held, meta) = (self.file.metadata()?, path.symlink_metadata()?);
        let private = [&held, &meta]
            .iter()
            .all(|m| private_archive(m).is_ok() && m.nlink() == 1);
        let ids = [&held, &meta].map(|m| (m.dev(), m.ino()));
        let here = private && ids == [self.id; 2] && whole(&self.file)? == self.hash;
        let shown = path.display();
        ensure!(
            here,
            "the archive {shown} changed after its check; nothing was deleted"
        );
        Ok(())
    }

    /// The archive's path is still the file `checked` saw: a metadata look,
    /// made under the lock before each mail. trace:STORY-4595 | ai:claude
    fn sealed(&self, path: &Path) -> Result<()> {
        let now = rfs::lstat(path).ok().map(|st| stamp(&st));
        let shown = path.display();
        ensure!(
            now == Some(self.stamp),
            "the archive {shown} changed after its check"
        );
        Ok(())
    }
}

/// An owned folder opened without following a link.
fn opendir<P: rustix::path::Arg + std::fmt::Debug + Copy>(
    at: impl rustix::fd::AsFd,
    name: P,
    access: OFlags,
) -> Result<OwnedFd> {
    let flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rfs::openat(at, name, flags, Mode::empty())?;
    let ours = rfs::fstat(&fd)?.st_uid == unsafe { libc::geteuid() };
    ensure!(ours, "{name:?} is not your own folder");
    Ok(fd)
}

/// A file read in place that equals its archive line: its folder and name,
/// its stamp then, and its handle, open until it is removed or left.
struct Held(String, String, Stamp, #[allow(dead_code)] fs::File);

/// The open folders of the mailbox; all work is relative to them.
struct Mailbox(HashMap<String, OwnedFd>);

impl Mailbox {
    /// The file `path` opened without following a link: an own regular file
    /// with one link whose bytes, read from this handle, are `line`'s. Not
    /// there: `None`; there but other: `None`, and counted in `differs`.
    fn look(&mut self, path: &str, line: &Line, differs: &mut usize) -> Result<Option<Held>> {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        if !self.0.contains_key(folder) {
            let mut fd = opendir(&self.0[""], ".", OFlags::RDONLY)?;
            for part in folder.split('/') {
                fd = match opendir(&fd, part, OFlags::RDONLY) {
                    Err(e) if e.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(None),
                    fd => fd?,
                };
            }
            self.0.insert(folder.to_owned(), fd);
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match rfs::openat(&self.0[folder], name, flags, Mode::empty()) {
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => None,
            fd => Some(fd?),
        };
        if let Some(fd) = fd {
            let (st, uid) = (rfs::fstat(&fd)?, unsafe { libc::geteuid() });
            let plain = FileType::from_raw_mode(st.st_mode) == FileType::RegularFile;
            let file = fs::File::from(fd);
            if plain && st.st_nlink == 1 && st.st_uid == uid && holds(&file, line)? {
                return Ok(Some(Held(folder.into(), name.into(), stamp(&st), file)));
            }
        }
        *differs += 1;
        Ok(None)
    }

    /// The name of `held`, not followed, still has its whole stamp: then it
    /// is removed. The look and the removal stand directly beside each
    /// other; nothing goes between them. trace:STORY-4595 | ai:claude
    fn remove(&self, held: &Held) -> Result<bool> {
        let (at, name) = (&self.0[&held.0], held.1.as_str());
        let now = match rfs::statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(false),
            now => now?,
        };
        if stamp(&now) != held.2 {
            return Ok(false);
        }
        rfs::unlinkat(at, name, AtFlags::empty())?;
        Ok(true)
    }

    /// Whether a file of the mail `name` is there now; only ENOENT is
    /// absence, every other error stops. trace:STORY-4595 | ai:claude
    fn there(&self, name: &str) -> Result<bool> {
        #[cfg(test)]
        if delete_tests::FAILS.with_borrow(|f| f.as_deref() == Some(name)) {
            return Err(Errno::IO.into());
        }
        match rfs::statat(&self.0[""], name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Every folder a file was removed from flushed, outside the lock.
    fn flush(&self) -> Result<()> {
        self.0.values().try_for_each(|fd| Ok(rfs::fsync(fd)?))
    }
}

#[cfg(test)]
#[path = "tests/story_4595_mailbox_purge_delete.rs"]
mod delete_tests;
