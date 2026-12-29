// trace:STORY-4595 | ai:claude
//! `aida mailbox purge --delete`: old mail deleted for good after a verified
//! archive. Each file is moved into `.purge/<archive>/` without replacing,
//! compared there with its archive line from the moved file itself, and
//! removed only when equal; anything else goes back. That folder marks an
//! unfinished run, which the next `--delete` finishes first.
use super::*;
use rustix::fd::OwnedFd;
use rustix::fs::{self as rfs, AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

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

const PURGE: &str = ".purge";

// trace:STORY-4595 | ai:claude
/// Only a person at a plain terminal: `interactive_operator_context` judges;
/// the refusal says which of its conditions failed.
pub(super) fn person() -> Result<()> {
    let env = aida_core::exec_context::Environment::capture();
    if crate::gate::seat_authority::interactive_operator_context(&env).is_ok() {
        return Ok(());
    }
    use crate::gate::{kernel_deps as k, seat_authority as s};
    let set = |key: &str| {
        env.get(key)
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty())
    };
    let causes = [
        (
            set("AIDA_AGENT_NAME") || set("AIDA_AGENT_TYPE"),
            "a managed agent session",
        ),
        (
            !k::authority_stdin_is_terminal() || !k::authority_stderr_is_terminal(),
            "no terminal at input or error output",
        ),
        (
            s::current_grant_selector().is_some() || env.get(s::GRANT_FILE_ENV).is_some(),
            "a seat grant",
        ),
        (
            env.get("AIDA_HEADLESS").is_some_and(|v| !v.is_empty()),
            "a headless session",
        ),
        (
            env.get(k::DEPUTY_JOB_ENV)
                .or(env.get(k::DEPUTY_SHELL_JOB_ENV))
                .is_some(),
            "a deputy job",
        ),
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
/// The one lock of deletion and restore, beside the archives: one try.
pub(super) fn lock(home: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = home.join("delete.lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).mode(0o600);
    let file = (options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path))
    .with_context(|| format!("cannot open {}", path.display()))?;
    let meta = file.metadata()?;
    let mine = meta.is_file() && crate::show_negative::owned(&meta) && meta.mode() & 0o777 == 0o600;
    ensure!(
        mine,
        "{} is not your private file; nothing was changed",
        path.display()
    );
    let free = fs2::FileExt::try_lock_exclusive(&file).is_ok();
    ensure!(
        free,
        "another deletion or restore of this mail is running; nothing was changed"
    );
    Ok(file)
}

/// The archive name in `.purge/` when a run is unfinished; anything else
/// there is refused and named.
pub(super) fn unfinished(dir: &Path) -> Result<Option<String>> {
    let purge = dir.join(PURGE);
    let meta = match purge.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        meta => meta?,
    };
    let shown = purge.display();
    let ours = meta.is_dir() && crate::show_negative::owned(&meta);
    ensure!(
        ours,
        "{shown} is a link or not your folder; nothing was changed"
    );
    let names = entries(&purge)?;
    let name = |p: &PathBuf| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .escape_debug()
            .to_string()
    };
    let run = |p: &PathBuf| {
        p.symlink_metadata().is_ok_and(|m| m.is_dir())
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(archive_name)
    };
    match &names[..] {
        [] => Ok(None),
        [one] if run(one) => Ok(Some(name(one))),
        _ => {
            let all = names.iter().map(name).collect::<Vec<_>>().join(", ");
            anyhow::bail!("{shown} holds what no deletion left: {all}; nothing was changed")
        }
    }
}

/// The line every other form of the command shows for an unfinished run.
pub(super) fn note(dir: &Path) -> Option<String> {
    match unfinished(dir) {
        Ok(None) => None,
        Ok(Some(n)) => Some(format!("A deletion is unfinished: {} holds its files; `aida mailbox purge --delete` finishes it.", dir.join(PURGE).join(n).display())),
        Err(e) => Some(format!("{e:#}")),
    }
}

/// `20261228T101010Z-0123abcd`, as the archive step names an archive.
fn archive_name(n: &str) -> bool {
    let b = n.as_bytes();
    let digits = b.len() == 25 && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit);
    let hex = b
        .get(17..)
        .is_some_and(|h| h.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
    digits && hex && (b[8], b[15], b[16]) == (b'T', b'Z', b'-')
}

// trace:STORY-4595 | ai:claude
/// Delete old mail: lock, permit and the person first, then an unfinished
/// run is finished, or the archive is written and the typed number deletes.
pub(super) fn delete(at: &At, io: &mut Io) -> Result<String> {
    let home = folder(at.main, at.project, true)?;
    let _lock = lock(&home)?;
    use aida_core::mailbox_lifecycle::{cover_local_write, AdmissionCoverage as Cover};
    let permit = match cover_local_write(at.root)? {
        Cover::Admitted(permit) => permit,
        Cover::Uncovered(why) => {
            let why = why.unwrap_or_else(|| "no Git repository".into());
            anyhow::bail!("this mailbox gives no write permit ({why}); nothing was changed")
        }
    };
    let dir = mailbox_dir(at.root);
    let done = match unfinished(&dir)? {
        Some(name) => finish(at, &home, &dir, &name, io)?,
        None => fresh(at, &dir, io)?,
    };
    let _ = permit.complete();
    Ok(done)
}

fn fresh(at: &At, dir: &Path, io: &mut Io) -> Result<String> {
    let (report, files) = select(at.root, at.store, at.cutoff)?;
    ensure!(
        report["complete"] == true,
        "{}",
        incomplete(at.root, &report)
    );
    writeln!(io.out, "{}", report_text(&report))?;
    if files.is_empty() {
        return Ok("No old mail to delete; no file was written.".into());
    }
    let (path, header) = archive_step(
        at.root,
        at.main,
        at.project,
        at.identity,
        at.now,
        report,
        &files,
    )?;
    writeln!(
        io.out,
        "{} mails archived in {}.",
        header["mails"],
        path.display()
    )?;
    #[cfg(test)]
    tests::hook("archived");
    let archive = checked(&path, at.identity)?;
    ensure!(
        archive.header == header,
        "the archive changed after it was written; nothing was deleted"
    );
    let n = header["mails"].as_u64().unwrap_or_default();
    typed(
        io,
        &format!("Type the number of mails to delete them ({n}): "),
        n,
        &path,
    )?;
    #[cfg(test)]
    tests::hook("typed");
    // The choice again with the first cutoff: what stays now, stays.
    let (again, going) = select(at.root, at.store, at.cutoff)?;
    let why = incomplete(at.root, &again);
    ensure!(
        again["complete"] == true,
        "{why}\nNothing was deleted. Archive: {}",
        path.display()
    );
    let going: HashMap<_, _> = going
        .iter()
        .map(|r| (r["path"].as_str(), r["sha256"].as_str()))
        .collect();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut work = Work::open(dir, name.trim_end_matches(".jsonl.gz"), true)?;
    #[cfg(test)]
    tests::hook("folder");
    if let Err(e) = person().and_then(|_| archive.same(&path)) {
        work.abandon();
        return Err(e);
    }
    // Deleted, its files, stays now, differs; records that differ.
    let mut c = [0; 5];
    let passes = (|| {
        let mut deleted = HashSet::new();
        for (p, line) in archive.rows.iter().filter(|(p, _)| !p.contains('/')) {
            if going.get(&Some(p.as_str())) != Some(&Some(line.sha.as_str())) {
                c[2] += 1;
                continue;
            }
            match work.take(p, line)? {
                Took::Deleted => {
                    (c[0], c[1]) = (c[0] + 1, c[1] + 1);
                    deleted.extend(owner(p).map(str::to_owned));
                }
                Took::Kept | Took::Replaced => c[3] += 1,
                Took::Gone => (),
            }
            #[cfg(test)]
            tests::hook("mail");
        }
        // After its mail, so that no read mail is unread for a moment.
        for (p, line) in &archive.rows {
            if p.contains('/') && owner(p).is_some_and(|id| deleted.contains(id)) {
                match work.take(p, line)? {
                    Took::Deleted => c[1] += 1,
                    Took::Kept | Took::Replaced => c[4] += 1,
                    Took::Gone => (),
                }
            }
        }
        #[cfg(test)]
        tests::hook("records");
        work.end()
    })();
    let shown = path.display();
    if let Err(e) = passes {
        if c[0] == 0 && e.is::<NoReplace>() {
            work.abandon();
            anyhow::bail!("{e}; nothing was deleted. Archive: {shown}");
        }
        anyhow::bail!("stopped after {} mails were deleted; the rest is in place. Archive: {shown}. The same command finishes it: {e:#}", c[0]);
    }
    let back = crate::cast_recording::shell_quote(&path.to_string_lossy());
    let mut out = format!("{} mails deleted ({} files). Archive: {shown}. Bring them back with: aida mailbox purge --restore {back}", c[0], c[1]);
    if c[2] + c[3] > 0 {
        out += &format!("\n{} archived mails stay: {} have a reason to stay now or changed after the archive was written, {} differ from the archive or a new file took their place.", c[2] + c[3], c[2], c[3]);
    }
    if c[4] > 0 {
        out += &format!(
            "\n{} receipts or delivery records stay: they differ from the archive.",
            c[4]
        );
    }
    Ok(out)
}

/// Why nothing is deleted on an incomplete choice: the report's causes and
/// the work folders git lists that are gone from disk.
fn incomplete(root: &Path, report: &Value) -> String {
    let mut out = format!(
        "{}\nNothing is deleted while not everything could be checked.",
        report_text(report)
    );
    let folders = aida_core::mailbox_logical::worktree_paths(root).unwrap_or_default();
    let gone = folders.iter().filter(|p| {
        p.symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    });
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

/// What an archive line says of its file.
#[derive(Clone)]
struct Line {
    sha: String,
    size: u64,
}

/// A verified archive held open: its lines as checked, and the file itself.
struct Archive {
    file: fs::File,
    id: (u64, u64),
    hash: Vec<u8>,
    rows: Vec<(String, Line)>,
    header: Value,
}

/// The full check of the flushed archive on the handle that stays open.
fn checked(path: &Path, identity: &str) -> Result<Archive> {
    let mut file = open_archive(path)?;
    let hash = whole(&file)?;
    let mut rows = Vec::new();
    let header = read_archive(&mut file, identity, None, None, &mut |row, _| {
        let line = Line {
            sha: row["sha256"].as_str().unwrap_or_default().into(),
            size: row["size"].as_u64().unwrap_or_default(),
        };
        rows.push((row["path"].as_str().unwrap_or_default().to_owned(), line));
        Ok(())
    })?;
    let meta = file.metadata()?;
    ensure!(
        whole(&file)? == hash,
        "the archive changed while it was checked"
    );
    Ok(Archive {
        file,
        id: (meta.dev(), meta.ino()),
        hash,
        rows,
        header,
    })
}

fn whole(mut file: &fs::File) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut sha = Sha256::new();
    std::io::copy(&mut file.take(limit() + 1), &mut sha)?;
    Ok(sha.finalize().to_vec())
}

impl Archive {
    /// The path is still this file, with the bytes that were checked.
    fn same(&self, path: &Path) -> Result<()> {
        let meta = path.symlink_metadata()?;
        let here = (meta.dev(), meta.ino()) == self.id && whole(&self.file)? == self.hash;
        ensure!(
            here,
            "the archive {} changed after its check; nothing was deleted",
            path.display()
        );
        Ok(())
    }
}

enum Took {
    Gone,
    Deleted,
    Kept,
    Replaced,
}

/// The file system can not rename without replacing.
#[derive(Debug)]
struct NoReplace;
impl std::fmt::Display for NoReplace {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "this file system cannot move a file without replacing another"
        )
    }
}
impl std::error::Error for NoReplace {}

/// An owned folder opened without following a link; `private`: 0700.
fn opendir<P: rustix::path::Arg + std::fmt::Debug + Copy>(
    at: impl rustix::fd::AsFd,
    name: P,
    private: bool,
) -> Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rfs::openat(at, name, flags, Mode::empty())?;
    let st = rfs::fstat(&fd)?;
    let ours = st.st_uid == unsafe { libc::geteuid() } && (!private || st.st_mode & 0o077 == 0);
    ensure!(ours, "{name:?} is not your own folder");
    Ok(fd)
}

/// A mailbox path as one name in the purge folder, and back.
fn encode(path: &str) -> String {
    path.replace('%', "%25").replace('/', "%2F")
}
fn decode(name: &str) -> Option<String> {
    let path = name.replace("%2F", "/").replace("%25", "%");
    Some(path).filter(|p| encode(p) == name && owner(p).is_some())
}

/// The open folders of one run: the mailbox, `.purge/`, `.purge/<name>/` and
/// every folder a file came from; all work is relative to them.
struct Work {
    mailbox: OwnedFd,
    top: OwnedFd,
    purge: OwnedFd,
    name: String,
    shown: PathBuf,
    folders: HashMap<String, OwnedFd>,
}

impl Work {
    fn open(dir: &Path, name: &str, make: bool) -> Result<Self> {
        let mailbox = opendir(rfs::CWD, dir, false)?;
        // Made 0700 when asked, checked as our own, and its parent flushed.
        let made = |at: &OwnedFd, n: &str| -> Result<OwnedFd> {
            if make {
                match rfs::mkdirat(at, n, Mode::RWXU) {
                    Err(e) if e != Errno::EXIST => return Err(e.into()),
                    _ => (),
                }
            }
            let fd = opendir(at, n, true)?;
            if make {
                rfs::fsync(at)?;
            }
            Ok(fd)
        };
        let top = made(&mailbox, PURGE)?;
        let purge = made(&top, name)?;
        let here = HashMap::from([(String::new(), opendir(&mailbox, ".", false)?)]);
        let shown = dir.join(PURGE).join(name);
        Ok(Work {
            mailbox,
            top,
            purge,
            name: name.into(),
            shown,
            folders: here,
        })
    }

    /// The folder `folder` of the mailbox, opened part by part.
    fn folder(&mut self, folder: &str) -> Result<()> {
        if !self.folders.contains_key(folder) {
            let mut fd = opendir(&self.mailbox, ".", false)?;
            for part in folder.split('/') {
                fd = opendir(&fd, part, false)?;
            }
            self.folders.insert(folder.to_owned(), fd);
        }
        Ok(())
    }

    /// Move `path` into the purge folder without replacing, then settle it.
    fn take(&mut self, path: &str, line: &Line) -> Result<Took> {
        let (folder, file) = path.rsplit_once('/').unwrap_or(("", path));
        match self.folder(folder) {
            Err(e) if e.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(Took::Gone),
            done => done?,
        }
        let from = &self.folders[folder];
        let flags = RenameFlags::NOREPLACE;
        let renamed = match () {
            // A file system without NOREPLACE, as the kernel answers it.
            #[cfg(test)]
            () if delete_tests::NOREPLACE_REFUSED.get() => Err(Errno::INVAL),
            () => rfs::renameat_with(from, file, &self.purge, encode(path).as_str(), flags),
        };
        match renamed {
            Err(Errno::NOENT) => return Ok(Took::Gone),
            Err(Errno::INVAL | Errno::NOSYS) => return Err(NoReplace.into()),
            moved => moved?,
        }
        #[cfg(test)]
        tests::hook("moved");
        self.settle(path, &encode(path), Some(line))
    }

    /// A moved file: removed when it equals its line, else put back without
    /// replacing; it stays here, named, when a new file took its place.
    fn settle(&mut self, path: &str, moved: &str, line: Option<&Line>) -> Result<Took> {
        let (folder, file) = path.rsplit_once('/').unwrap_or(("", path));
        self.folder(folder)?;
        let from = &self.folders[folder];
        let equal = match line {
            Some(line) => self.equals(moved, line)?,
            None => None,
        };
        if let Some(same) = equal {
            ensure!(
                same,
                "{} changed while it was compared",
                path.escape_debug()
            );
            rfs::unlinkat(&self.purge, moved, AtFlags::empty())?;
            return match rfs::statat(from, file, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(Took::Replaced),
                Err(Errno::NOENT) => Ok(Took::Deleted),
                Err(e) => Err(e.into()),
            };
        }
        match rfs::renameat_with(&self.purge, moved, from, file, RenameFlags::NOREPLACE) {
            Err(Errno::EXIST) => anyhow::bail!(
                "{} differs from the archive and a new file took its place; it stays in {}",
                path.escape_debug(),
                self.shown.display()
            ),
            put => put.map(|_| Took::Kept).map_err(Into::into),
        }
    }

    /// Whether the moved file equals its line, read from one handle; `None`
    /// when it differs. The name must still be that handle's file.
    fn equals(&self, moved: &str, line: &Line) -> Result<Option<bool>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match rfs::openat(&self.purge, moved, flags, Mode::empty()) {
            Err(Errno::LOOP) => return Ok(None),
            fd => fd?,
        };
        let st = rfs::fstat(&fd)?;
        let plain = FileType::from_raw_mode(st.st_mode) == FileType::RegularFile;
        if !(plain && st.st_nlink == 1 && st.st_uid == unsafe { libc::geteuid() }) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        fs::File::from(fd).take(CAP + 1).read_to_end(&mut bytes)?;
        let hash = format!("{:x}", Sha256::digest(&bytes));
        if bytes.len() as u64 != line.size || hash != line.sha {
            return Ok(None);
        }
        let now = rfs::statat(&self.purge, moved, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(Some((now.st_dev, now.st_ino) == (st.st_dev, st.st_ino)))
    }

    /// Every folder flushed, then `.purge/<name>/` removed, then `.purge/`.
    fn end(&self) -> Result<()> {
        for fd in self.folders.values().chain([&self.purge, &self.top]) {
            rfs::fsync(fd)?;
        }
        rfs::unlinkat(&self.top, self.name.as_str(), AtFlags::REMOVEDIR)?;
        match rfs::unlinkat(&self.mailbox, PURGE, AtFlags::REMOVEDIR) {
            Err(e) if e != Errno::NOTEMPTY && e != Errno::EXIST => return Err(e.into()),
            _ => (),
        }
        Ok(rfs::fsync(&self.mailbox)?)
    }

    /// Takes away the folders of a run that moved nothing.
    fn abandon(&self) {
        let _ = rfs::unlinkat(&self.top, self.name.as_str(), AtFlags::REMOVEDIR);
        let _ = rfs::unlinkat(&self.mailbox, PURGE, AtFlags::REMOVEDIR);
    }
}

// trace:STORY-4595 | ai:claude
/// Finish the unfinished run `name`: a moved file that equals the archive is
/// removed, any other goes back; then the records of its deleted mail. With
/// the archive gone or damaged everything goes back and nothing is removed.
fn finish(at: &At, home: &Path, dir: &Path, name: &str, io: &mut Io) -> Result<String> {
    let path = home.join(format!("{name}.jsonl.gz"));
    let archive = checked(&path, at.identity);
    let shown = dir.join(PURGE).join(name);
    let mut moved = Vec::new();
    for p in entries(&shown)? {
        let m = p.file_name().and_then(|n| n.to_str()).map(str::to_owned);
        let original = m.as_deref().and_then(decode);
        let what = p.to_string_lossy().escape_debug().to_string();
        let (Some(m), Some(original)) = (m, original) else {
            anyhow::bail!("{what} is no file a deletion moved; nothing was changed")
        };
        moved.push((m, original));
    }
    let rows: HashMap<String, Line> = archive.iter().flat_map(|a| a.rows.clone()).collect();
    let there = |p: &str| dir.join(p).symlink_metadata().is_ok();
    let gone = |rows: &HashMap<String, Line>| -> HashSet<String> {
        let mails = rows.keys().filter(|p| !p.contains('/') && !there(p));
        mails.filter_map(|p| owner(p).map(str::to_owned)).collect()
    };
    let orphans = gone(&rows);
    let held = |p: &&String| {
        p.contains('/') && there(p) && owner(p).is_some_and(|id| orphans.contains(id))
    };
    let with_records: HashSet<_> = rows.keys().filter(held).filter_map(|p| owner(p)).collect();
    let k = (moved.len() + with_records.len()) as u64;
    let question =
        format!("Type the number of files to finish the unfinished deletion {name} ({k}): ");
    typed(io, &question, k, &path)?;
    #[cfg(test)]
    tests::hook("typed");
    let mut work = Work::open(dir, name, false)?;
    person()?;
    if let Ok(a) = &archive {
        a.same(&path)?;
    }
    let (mut removed, mut back) = (0, 0);
    let mut steps = || -> Result<()> {
        for (m, original) in &moved {
            match work.settle(original, m, rows.get(original))? {
                Took::Kept => back += 1,
                _ => removed += 1,
            }
        }
        let deleted = gone(&rows);
        for p in rows.keys().filter(|p| p.contains('/')) {
            if owner(p).is_some_and(|id| deleted.contains(id)) {
                if let Took::Deleted = work.take(p, &rows[p])? {
                    removed += 1;
                }
            }
        }
        work.end()
    };
    let shown = path.display();
    if let Err(e) = steps() {
        anyhow::bail!("stopped after {removed} files were removed; the rest is in place. Archive: {shown}. The same command finishes it: {e:#}");
    }
    match archive {
        Ok(_) => Ok(format!("The unfinished deletion {name} is finished: {removed} files removed, {back} put back. Archive: {shown}. Run the command again for a new deletion.")),
        Err(e) => Ok(format!("The archive {shown} is gone or damaged ({e:#}): all {back} files of the unfinished deletion were put back and nothing was removed.")),
    }
}

#[cfg(test)]
#[path = "tests/story_4595_mailbox_purge_delete.rs"]
mod delete_tests;
