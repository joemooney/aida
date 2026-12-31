// trace:STORY-4551 | ai:codex
use super::*;
use crate::cast_recording::shell_quote;
use crate::drain_caps::parse_duration;
use anyhow::Context;
use rustix::fs::{openat, renameat, unlinkat, AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{
    ErrorKind::{NotFound, WouldBlock},
    Read,
};
use std::os::unix::fs::MetadataExt;
use std::time::Instant;

const VERBS: &str = "ci-terminal phase-done-pr spec-shelved spec-skipped spec-retried
reclassified-needs-human punt-filed advisor-escalated pr-merged merge-hold-changed
mandate-changed mandate-drive-due land-mode-changed review-left review-watch-ready review-verdict-recorded
disposition-changed execution-mode-changed spec-completed run-completed queue-drained unread-mail
unshipped-work-detected compete-outcome cron-job-fired cron-job-failed mail-received shift-tick
completion-withheld unknown relay-parent-grant-renewal drain-crashed drain-stopped";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Mark {
    inode: u64,
    offset: u64,
    #[serde(default)]
    archive: Option<u64>,
    drain: Option<(u32, String)>,
}

fn open(path: &Path) -> std::io::Result<Option<File>> {
    match File::open(path) {
        Err(e) if e.kind() == NotFound => Ok(None),
        r => r.map(Some),
    }
}

fn directory(root: &Path) -> rustix::io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::open(root.join(".aida"), flags, Mode::empty()).map(File::from)
}

fn state_file(dir: &File, name: &str, flags: OFlags) -> Result<Option<File>> {
    let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(dir, name, flags, Mode::RUSR | Mode::WUSR) {
        Err(Errno::NOENT) => return Ok(None),
        result => File::from(result.with_context(|| name.to_owned())?),
    };
    let meta = file.metadata().with_context(|| name.to_owned())?;
    // SAFETY: geteuid takes no arguments and returns the caller's effective uid.
    let uid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == uid,
        "unsafe {name}"
    );
    Ok(Some(file))
}

fn read_state(dir: &File, name: &str) -> Result<Option<Vec<u8>>> {
    let Some(file) = state_file(dir, name, OFlags::RDONLY)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    const LIMIT: usize = 64 * 1024;
    file.take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| name.to_owned())?;
    anyhow::ensure!(bytes.len() <= LIMIT, "{name} too big");
    Ok(Some(bytes))
}

fn replace(dir: &File, name: &str, bytes: &[u8]) -> Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    for n in 0..16 {
        let tmp = format!(".{name}.tmp.{}.{n}", std::process::id());
        let mut file = match openat(dir, tmp.as_str(), flags, Mode::RUSR | Mode::WUSR) {
            Err(Errno::EXIST) => continue,
            result => File::from(result.with_context(|| name.to_owned())?),
        };
        let result = file
            .write_all(bytes)
            .and_then(|()| Ok(renameat(dir, tmp.as_str(), dir, name)?));
        if result.is_err() {
            let _ = unlinkat(dir, tmp.as_str(), AtFlags::empty());
        }
        return result.with_context(|| name.to_owned());
    }
    anyhow::bail!("{name}: 16 staging names taken")
}

// trace:STORY-4551 | ai:codex
pub(crate) fn wait_running(root: &Path, seat: &str) -> bool {
    checked_wait_running(root, seat).unwrap_or(false)
}

// A missing lock means no wait. A failed probe must suppress a continuation.
pub(super) fn checked_wait_running(root: &Path, seat: &str) -> Result<bool> {
    let name = seat_name(seat).context("invalid wait seat")?;
    let lock = format!("wait-seat-{name}.lock");
    let dir = directory(root)?;
    let Some(file) = state_file(&dir, &lock, OFlags::RDONLY)? else {
        return Ok(false);
    };
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => {
            fs2::FileExt::unlock(&file)?;
            Ok(false)
        }
        Err(e) if e.kind() == WouldBlock => Ok(true),
        Err(e) => Err(e.into()),
    }
}

#[derive(Default)]
struct Wakes {
    lines: VecDeque<String>,
    skipped: usize,
}

impl Wakes {
    fn push(&mut self, line: String, only: &[String]) -> bool {
        let verb = line.split_whitespace().nth(1).unwrap();
        if !only.is_empty() && !only.iter().any(|v| v == verb) {
            return false;
        }
        if self.lines.len() == 50 {
            self.lines.pop_front();
            self.skipped += 1;
        }
        self.lines.push_back(line);
        true
    }
}

impl Mark {
    fn scan(&mut self, file: File, feed: Feed, wakes: &mut Wakes, only: &[String]) -> Result<()> {
        let meta = file.metadata()?;
        if self.inode != meta.ino() || meta.len() < self.offset {
            self.offset = 0;
        }
        self.inode = meta.ino();
        let mut reader = BufReader::new(file);
        reader.seek(SeekFrom::Start(self.offset))?;
        let mut row = String::new();
        while reader.read_line(&mut row)? > 0 && row.ends_with('\n') {
            self.offset += row.len() as u64;
            if let Some(line) = render_one(&row, feed) {
                wakes.push(line, only);
            }
            row.clear();
        }
        Ok(())
    }
}

pub(super) fn run(
    root: &Path,
    args: &WatchArgs,
    collect: Duration,
    mut print: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    self::run_with(root, args, collect, |line| line.map_or(Ok(()), &mut print))
}

// The output callback also gets a boundary before the first line.
fn run_with(
    root: &Path,
    args: &WatchArgs,
    collect: Duration,
    mut print: impl FnMut(Option<&str>) -> Result<()>,
) -> Result<()> {
    let seat = args
        .seat
        .as_deref()
        .map(|s| seat_filter(root, s))
        .transpose()?;
    let base = seat.as_ref().map_or_else(
        || "wait-all".to_owned(),
        |s| format!("wait-seat-{}", s.selected),
    );
    let feed = Feed {
        seat: seat.as_ref(),
        ..Feed::default()
    };
    let time = args.limit.as_deref().unwrap_or("2h");
    let invalid = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    anyhow::ensure!(!time.chars().any(invalid), "invalid duration");
    let limit = parse_duration(time).ok_or_else(|| anyhow::anyhow!("invalid duration {time}"))?;
    let mut cmd = String::from("aida watch --until-wake");
    if args.emit_wakes {
        cmd.push_str(" --emit-wakes");
    }
    let mut add = |flag: &str, v: &str| cmd.push_str(&format!(" --{flag}={}", shell_quote(v)));
    args.seat.iter().for_each(|s| add("seat", s));
    args.limit.iter().for_each(|t| add("for", t));
    for v in &args.only {
        let known = VERBS.split_whitespace().any(|w| w == v);
        anyhow::ensure!(
            known,
            "unknown verb {v}, known verbs: {}",
            VERBS.replace('\n', " ")
        );
        add("only", v);
    }
    let path = events::events_path(root);
    let archive = events::events_archive_path(root);
    let token = uuid::Uuid::new_v4().to_string();
    let owner = format!("{base}.token");
    let mark = format!("{base}.mark");
    let replaced = |dir: &File| -> Result<bool> {
        Ok(read_state(dir, &owner)?.as_deref() != Some(token.as_bytes()))
    };
    let mut held = None;
    let mut result = (|| -> Result<bool> {
        fs::create_dir_all(root.join(".aida"))?;
        let dir = directory(root).context(".aida")?;
        let name = format!("{base}.lock");
        let file = state_file(&dir, &name, OFlags::RDWR | OFlags::CREATE)?
            .with_context(|| name.clone())?;
        read_state(&dir, &owner)?;
        self::replace(&dir, &owner, token.as_bytes())?;
        let start = Instant::now();
        while let Err(e) = fs2::FileExt::try_lock_exclusive(&file) {
            let left = Duration::from_secs(10).saturating_sub(start.elapsed());
            anyhow::ensure!(e.kind() == WouldBlock && !left.is_zero(), "{name}: {e}");
            std::thread::sleep(left.min(FOLLOW_POLL));
        }
        let (dir, _) = held.insert((dir, file));
        let saved = read_state(dir, &mark);
        let parsed = match &saved {
            Ok(Some(bytes)) => serde_json::from_slice::<Mark>(bytes).ok(),
            _ => None,
        };
        let mut warning = None;
        let mut m = match parsed {
            Some(m) => m,
            None => {
                // Pin EOF before the first wait so a killed wait can replay.
                let mut m = Mark::default();
                if let Some(f) = open(&path)? {
                    let meta = f.metadata()?;
                    (m.inode, m.offset) = (meta.ino(), meta.len());
                } else if let Some(old) = open(&archive)? {
                    m.archive = Some(old.metadata()?.ino());
                }
                if matches!(saved, Ok(None)) {
                    self::replace(dir, &mark, &serde_json::to_vec(&m)?)?;
                } else {
                    warning = Some("events may be missing: the saved place could not be read");
                }
                m
            }
        };
        let start = Instant::now();
        let mut wakes = Wakes::default();
        let mut deadline = None;
        loop {
            if replaced(dir)? {
                return Ok(true);
            }
            if let Some(f) = open(&path)? {
                if m.inode != 0 && m.inode != f.metadata()?.ino() {
                    match open(&archive)? {
                        Some(old) if old.metadata()?.ino() == m.inode => {
                            m.scan(old, feed, &mut wakes, &args.only)?
                        }
                        _ => warning = Some("events may be missing after rotation"),
                    }
                } else if m.inode == 0 {
                    if let Some(old) = open(&archive)? {
                        if Some(old.metadata()?.ino()) != m.archive {
                            m.scan(old, feed, &mut wakes, &args.only)?;
                        }
                    }
                }
                m.scan(f, feed, &mut wakes, &args.only)?;
            }
            let status = drain_state::probe(root);
            if let DrainStatus::Stale(s) | DrainStatus::Stopped(s) = &status {
                let time = s.stopped_at.as_ref().unwrap_or(&s.started_at);
                let id = Some((s.orchestrator_pid, time.clone()));
                let line = stale_wake_line(&status).unwrap();
                if m.drain != id && wakes.push(line, &args.only) {
                    m.drain = id;
                }
            }
            if !wakes.lines.is_empty() {
                deadline.get_or_insert(start.elapsed() + collect);
            }
            let left = deadline.unwrap_or(limit).saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(FOLLOW_POLL));
        }
        print(None)?;
        // A replacement can still arrive between either check and its print.
        if replaced(dir)? {
            return Ok(true);
        }
        if let Some(line) = warning {
            print(Some(line))?;
        }
        let Wakes { lines, skipped } = wakes;
        if skipped > 0 {
            print(Some(&format!("{skipped} older events left out")))?;
        }
        if lines.is_empty() {
            print(Some(&format!("no event in {time}")))?;
        }
        for line in &lines {
            print(Some(line))?;
        }
        self::replace(dir, &mark, &serde_json::to_vec(&m)?)?;
        Ok(false)
    })();
    if let Some((dir, _)) = &held {
        match replaced(dir) {
            Ok(false) => {}
            other => result = other,
        }
    }
    if matches!(result, Ok(true)) {
        print(Some(
            "another wait of this seat took over; do not start a new one",
        ))?;
    } else {
        if let Err(error) = &result {
            eprintln!("wait failed: {error:#}");
        }
        print(Some(&format!("start the wait again: {cmd}")))?;
    }
    // A fork can retain a descriptor until exec. Release the lock explicitly
    // after the last line, while the wait still owns the open file description.
    // trace:STORY-4551 | ai:codex
    if let Some((_, file)) = held {
        fs2::FileExt::unlock(&file)?;
    }
    result
        .map(drop)
        .map_err(|_| crate::TypedPayloadEmitted.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::thread;

    const POLL: &str = "watch --until-wake --for 0";
    const RESTART: &str = "start the wait again: aida watch --until-wake --for=0\n";
    const QUIET: &str = "no event in 0\nstart the wait again: aida watch --until-wake --for=0\n";
    const WARNING: &str = "events may be missing: the saved place could not be read";
    const TAKEN: &str = "another wait of this seat took over; do not start a new one";

    fn mail(root: &Path, n: impl ToString) {
        let event = Event::new(None, "", EventKind::MailReceived { to: n.to_string() });
        let path = events::events_path(root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        events::append_event(file, &event).unwrap();
    }

    fn wait(root: &Path, flags: &str) -> String {
        let args = WatchArgs::parse_from(flags.split_whitespace());
        let mut text = String::new();
        let print = |line: &str| {
            if let Some(seat) = &args.seat {
                assert!(wait_running(root, seat));
            }
            text.push_str(&format!("{line}\n"));
            Ok(())
        };
        run(root, &args, Duration::ZERO, print).unwrap();
        text
    }

    fn poll(root: &Path) -> String {
        wait(root, POLL)
    }

    fn armed() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(poll(tmp.path()), QUIET);
        tmp
    }

    fn await_start(root: &Path, base: &str) {
        let until = Instant::now() + Duration::from_secs(60);
        let mark = root.join(".aida").join(format!("{base}.mark"));
        while !mark.exists() && Instant::now() < until {
            thread::yield_now();
        }
        assert!(mark.exists());
    }

    #[test]
    fn story_4551_event_during_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        thread::scope(|scope| {
            let active = scope.spawn(|| wait(root, "watch --until-wake --for 60s"));
            await_start(root, "wait-all");
            mail(root, 7);
            let wake = active.join().unwrap();
            assert!(wake.starts_with("WAKE mail-received — mail sent to 7\n"));
            assert!(wake.ends_with("start the wait again: aida watch --until-wake --for=60s\n"));
        });
    }

    #[test]
    fn story_4551_mail_between_waits() {
        let tmp = armed();
        let root = tmp.path();
        mail(root, 1);
        assert_eq!(
            poll(root),
            format!("WAKE mail-received — mail sent to 1\n{RESTART}")
        );
    }

    #[test]
    fn story_4551_third_wait_is_quiet() {
        let tmp = armed();
        let root = tmp.path();
        mail(root, 1);
        assert!(poll(root).contains("mail sent to 1"));
        assert_eq!(poll(root), QUIET);
    }

    #[test]
    fn story_4551_timeout_starts_at_eof() {
        let tmp = tempfile::tempdir().unwrap();
        mail(tmp.path(), 0);
        assert_eq!(poll(tmp.path()), QUIET);
    }

    #[test]
    fn story_4551_interrupted_output_replays() {
        use std::os::unix::process::ExitStatusExt;
        if crate::test_env::is_path_isolated_process() {
            let root = Path::new(".");
            assert!(root.join("wait-kill-fixture").is_file());
            let args = WatchArgs::parse_from(["watch", "--until-wake"]);
            run(root, &args, Duration::ZERO, |line| {
                println!("{line}");
                std::io::stdout().flush()?;
                // SAFETY: raise targets only this isolated test child.
                unsafe { libc::raise(libc::SIGKILL) };
                unreachable!()
            })
            .unwrap();
            return;
        }
        let tmp = armed();
        let root = tmp.path();
        mail(root, 3);
        fs::write(root.join("wait-kill-fixture"), "").unwrap();
        let thread = thread::current();
        let name = thread.name().unwrap();
        let child = std::process::Command::new(crate::test_exec::current_test_runner())
            .current_dir(root)
            .env("TMPDIR", root)
            .env("AIDA_TEST_PATH_CHILD", name)
            .args(["--exact", "--nocapture", "--test-threads=1", name])
            .output()
            .unwrap();
        assert_eq!(child.status.signal(), Some(libc::SIGKILL));
        assert!(
            String::from_utf8_lossy(&child.stdout).contains("WAKE mail-received — mail sent to 3")
        );
        assert!(poll(root).contains("mail sent to 3"));
    }

    #[test]
    fn story_4551_rotation_keeps_both_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        mail(root, 0);
        assert_eq!(poll(root), QUIET);
        let archive = events::events_archive_path(root);
        mail(root, 4);
        fs::rename(events::events_path(root), &archive).unwrap();
        mail(root, 5);
        assert!(poll(root).contains("to 4\nWAKE mail-received — mail sent to 5"));
    }

    #[test]
    fn story_4551_rotation_missing_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        mail(root, 1);
        assert_eq!(poll(root), QUIET);
        let archive = events::events_archive_path(root);
        fs::rename(events::events_path(root), &archive).unwrap();
        mail(root, 6);
        fs::remove_file(&archive).unwrap();
        let gap = poll(root);
        assert_eq!(gap.matches("events may be missing").count(), 1);
        assert!(gap.contains("to 6"));
    }

    #[test]
    fn story_4551_newest_fifty() {
        let tmp = armed();
        let root = tmp.path();
        for n in 0..60 {
            mail(root, n);
        }
        let batch = poll(root);
        assert!(batch.starts_with("10 older events left out\nWAKE mail-received — mail sent to 10"));
        assert_eq!(batch.matches("WAKE ").count(), 50);
        assert!(batch.contains("to 59\n"));
        assert_eq!(poll(root), QUIET);
    }

    #[test]
    fn story_4551_takeover() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let flags = "watch --until-wake --seat advisor --for 60s";
        thread::scope(|scope| {
            let old = scope.spawn(|| wait(root, flags));
            await_start(root, "wait-seat-advisor");
            assert!(wait_running(root, "advisor"));
            let new = scope.spawn(|| wait(root, flags));
            assert_eq!(
                old.join().unwrap(),
                "another wait of this seat took over; do not start a new one\n"
            );
            mail(root, 7);
            let wake = new.join().unwrap();
            assert!(wake.starts_with("WAKE mail-received"));
            assert!(wake.ends_with("aida watch --until-wake --seat=advisor --for=60s\n"));
        });
        assert!(!wait_running(root, "advisor"));
    }

    #[test]
    fn story_4551_drain_identity() {
        let tmp = armed();
        let root = tmp.path();
        let mut state = drain_state::DrainState::new_single("S", "r", false);
        state.orchestrator_pid = u32::MAX - 1;
        state.write(root).unwrap();
        assert!(poll(root).contains("WAKE drain-crashed"));
        assert_eq!(poll(root), QUIET);
        state.stopped_at = Some("2026-12-29T00:00:00Z".into());
        state.write(root).unwrap();
        assert!(poll(root).contains("WAKE drain-stopped"));
        assert_eq!(poll(root), QUIET);
    }

    #[test]
    fn story_4551_only_advances_past_other_events() {
        let tmp = armed();
        let root = tmp.path();
        mail(root, 2);
        let flags = "watch --until-wake --for 0 --only drain-crashed --only drain-stopped";
        assert!(wait(root, flags).starts_with("no event in 0\n"));
        assert_eq!(poll(root), QUIET);
    }

    #[test]
    fn story_4551_repeatable_only_and_quoted_restart() {
        let tmp = armed();
        mail(tmp.path(), 2);
        let args = WatchArgs::parse_from([
            "watch",
            "--until-wake",
            "--for",
            "1 min",
            "--only",
            "drain-stopped",
            "--only",
            "mail-received",
        ]);
        let mut lines = Vec::new();
        run(tmp.path(), &args, Duration::ZERO, |line| {
            lines.push(line.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(lines[0], "WAKE mail-received — mail sent to 2");
        assert_eq!(lines[1], "start the wait again: aida watch --until-wake --for='1 min' --only=drain-stopped --only=mail-received");
    }

    #[test]
    fn story_4551_incompatible_options() {
        for flag in ["--once", "--backlog", "--all", "--verbose", "--json"] {
            assert!(WatchArgs::try_parse_from(["watch", "--until-wake", flag]).is_err());
        }
        assert!(WatchArgs::try_parse_from(["watch", "--only", "mail-received"]).is_err());
        assert!(WatchArgs::try_parse_from(["watch", "--for", "0"]).is_err());
    }

    fn cli(root: &Path) -> std::process::Command {
        fs::create_dir(root.join(".git")).unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        let mut cli = std::process::Command::new(crate::test_exec::matching_aida_cli());
        cli.current_dir(root).env_clear().env("HOME", home).args([
            "watch",
            "--until-wake",
            "--for",
            "0",
        ]);
        cli
    }

    #[test]
    fn story_4551_mark_error_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".aida/wait-all.mark")).unwrap();
        let mut cli = cli(root);
        let failed = cli.output().unwrap();
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stdout).ends_with(RESTART));
    }

    #[test]
    fn story_4551_mark_write_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mark = root.join(".aida/wait-all.mark");
        let args = WatchArgs::parse_from(POLL.split_whitespace());
        let mut lines = Vec::new();
        let result = run(root, &args, Duration::ZERO, |line| {
            if lines.is_empty() {
                fs::remove_file(&mark)?;
                fs::create_dir(&mark)?;
            }
            lines.push(line.to_owned());
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(lines.last().unwrap(), RESTART.trim_end());
    }

    #[test]
    fn story_4551_unknown_verb_lists_choices() {
        let tmp = tempfile::tempdir().unwrap();
        let invalid = cli(tmp.path()).args(["--only", "bad"]).output().unwrap();
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stdout).contains("mail-received"));
    }

    #[test]
    fn story_4551_cli_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let output = cli(tmp.path())
            .args(["--seat", "advisor"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "no event in 0\nstart the wait again: aida watch --until-wake --seat=advisor --for=0\n"
        );
        assert!(tmp.path().join(".aida/wait-seat-advisor.mark").exists());
    }

    // trace:STORY-4551 | ai:codex
    fn checked_cli(root: &Path, error: Option<&str>) -> String {
        let output = crate::kernel::command_output_with_timeout(cli(root), Duration::from_secs(60))
            .expect("wait must finish within 60 seconds");
        assert_eq!(output.status.success(), error.is_none());
        if let Some(name) = error {
            assert!(String::from_utf8_lossy(&output.stderr).contains(name));
        }
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.ends_with(RESTART));
        text
    }

    #[test]
    fn story_4551_linked_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::os::unix::fs::symlink(outside.path(), root.join(".aida")).unwrap();
        checked_cli(root, Some(".aida"));
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn story_4551_linked_state() {
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), "keep").unwrap();
        for kind in ["lock", "token", "mark"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let dir = root.join(".aida");
            fs::create_dir(&dir).unwrap();
            let name = format!("wait-all.{kind}");
            std::os::unix::fs::symlink(outside.path(), dir.join(&name)).unwrap();
            if kind == "mark" {
                assert_eq!(checked_cli(root, None), format!("{WARNING}\n{QUIET}"));
                assert!(!dir.join(name).is_symlink());
            } else {
                checked_cli(root, Some(&name));
            }
            assert_eq!(fs::read_to_string(outside.path()).unwrap(), "keep");
        }
    }

    #[test]
    fn story_4551_taken_staging_names() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let root = tmp.path();
        let dir = root.join(".aida");
        fs::create_dir(&dir).unwrap();
        let first = |name: &str| dir.join(format!(".wait-all.{name}.tmp.{}.0", std::process::id()));
        fs::write(first("token"), "keep").unwrap();
        fs::write(outside.path(), "outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), first("mark")).unwrap();
        assert_eq!(poll(root), QUIET);
        assert_eq!(fs::read_to_string(first("token")).unwrap(), "keep");
        assert_eq!(fs::read_link(first("mark")).unwrap(), outside.path());
        assert_eq!(fs::read_to_string(outside.path()).unwrap(), "outside");
    }

    #[test]
    fn story_4551_fifo_state() {
        for kind in ["mark", "token", "lock"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let dir = root.join(".aida");
            fs::create_dir(&dir).unwrap();
            let name = format!("wait-all.{kind}");
            rustix::fs::mkfifoat(rustix::fs::CWD, dir.join(&name), Mode::RUSR | Mode::WUSR)
                .unwrap();
            if kind == "mark" {
                assert_eq!(checked_cli(root, None), format!("{WARNING}\n{QUIET}"));
                assert!(dir.join(name).is_file());
            } else {
                checked_cli(root, Some(&name));
            }
        }
    }

    #[test]
    fn story_4551_broken_mark_recovers() {
        let mut oversized = serde_json::to_vec(&Mark::default()).unwrap();
        oversized.resize(65 * 1024, b' ');
        for bytes in [b"{".to_vec(), oversized] {
            let tmp = armed();
            let root = tmp.path();
            mail(root, 1);
            fs::write(root.join(".aida/wait-all.mark"), bytes).unwrap();
            assert_eq!(checked_cli(root, None), format!("{WARNING}\n{QUIET}"));
            assert_eq!(poll(root), QUIET);
            mail(root, 2);
            assert_eq!(
                poll(root),
                format!("WAKE mail-received — mail sent to 2\n{RESTART}")
            );
        }
    }

    #[test]
    fn story_4551_first_feed_rotated() {
        let tmp = armed();
        let root = tmp.path();
        mail(root, 1);
        fs::rename(events::events_path(root), events::events_archive_path(root)).unwrap();
        mail(root, 2);
        assert_eq!(poll(root), format!("WAKE mail-received — mail sent to 1\nWAKE mail-received — mail sent to 2\n{RESTART}"));
    }

    #[test]
    fn story_4551_old_archive_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        mail(root, 1);
        fs::rename(events::events_path(root), events::events_archive_path(root)).unwrap();
        assert_eq!(poll(root), QUIET);
        mail(root, 2);
        assert_eq!(
            poll(root),
            format!("WAKE mail-received — mail sent to 2\n{RESTART}")
        );
    }

    #[test]
    fn story_4551_all_seat_is_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(!wait_running(root, "all"));
        assert!(!root.join(".aida").exists());
        fs::create_dir_all(root.join(".aida/handoff/all")).unwrap();
        wait(root, "watch --until-wake --seat all --for 0");
        assert!(!root.join(".aida/wait-all.mark").exists());
        fs::remove_file(root.join(".aida/wait-seat-all.mark")).unwrap();
        thread::scope(|scope| {
            let seat = scope.spawn(|| wait(root, "watch --until-wake --seat all --for 60s"));
            await_start(root, "wait-seat-all");
            assert!(wait_running(root, "all"));
            assert_eq!(poll(root), QUIET);
            assert!(wait_running(root, "all"));
            mail(root, "seat:product");
            mail(root, "seat:all");
            let wakes = seat.join().unwrap();
            assert!(wakes.starts_with("WAKE mail-received — mail sent to seat:all\n"));
            assert!(!wakes.contains(TAKEN));
        });
        assert!(!wait_running(root, "all"));
        let wakes = poll(root);
        assert!(wakes.contains("mail sent to seat:product"));
        assert!(wakes.contains("mail sent to seat:all"));
    }

    fn takeover_at_output(before: bool) {
        let tmp = armed();
        let root = tmp.path();
        let token = root.join(".aida/wait-all.token");
        let mark = root.join(".aida/wait-all.mark");
        let saved = fs::read(&mark).unwrap();
        mail(root, 7);
        let args = WatchArgs::parse_from(POLL.split_whitespace());
        let mut lines = Vec::new();
        run_with(root, &args, Duration::ZERO, |line| {
            let lock = File::open(root.join(".aida/wait-all.lock"))?;
            assert_eq!(
                fs2::FileExt::try_lock_exclusive(&lock).unwrap_err().kind(),
                WouldBlock
            );
            if line.is_none() == before && lines.is_empty() {
                fs::write(&token, "successor")?;
            }
            if let Some(line) = line {
                lines.push(line.to_owned());
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(lines.last().unwrap(), TAKEN);
        assert_eq!(fs::read(mark).unwrap() == saved, before);
        assert_eq!(lines.len(), if before { 1 } else { 2 });
        assert_eq!(poll(root).contains("mail sent to 7"), before);
    }

    #[test]
    fn story_4551_takeover_before_output() {
        takeover_at_output(true);
    }

    #[test]
    fn story_4551_takeover_at_first_line() {
        takeover_at_output(false);
    }

    #[cfg(unix)]
    #[test]
    fn story_4551_restart_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".aida/handoff/-ops")).unwrap();
        let args = WatchArgs::parse_from([
            "watch",
            "--until-wake",
            "--seat=-ops",
            "--for",
            "0 min",
            "--only",
            "drain-stopped",
            "--only",
            "mail-received",
        ]);
        let mut last = String::new();
        run(root, &args, Duration::ZERO, |line| {
            last = line.to_owned();
            Ok(())
        })
        .unwrap();
        let cmd = last.strip_prefix("start the wait again: aida ").unwrap();
        let script = format!("set -- {cmd}\nprintf '%s\\n' \"$@\"");
        let words = std::process::Command::new("/bin/sh")
            .current_dir(root)
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(words.status.success());
        let parsed = WatchArgs::parse_from(String::from_utf8(words.stdout).unwrap().lines());
        assert!(parsed.until_wake);
        assert_eq!(parsed.seat, args.seat);
        assert_eq!(parsed.limit, args.limit);
        assert_eq!(parsed.only, args.only);
    }

    #[test]
    fn story_4551_control_duration_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for time in ["0\nmin", "0\tmin", "0\u{2028}min"] {
            let args = WatchArgs::parse_from(["watch", "--until-wake", "--for", time]);
            assert!(run(root, &args, Duration::ZERO, |_| panic!("unexpected output")).is_err());
            assert!(!root.join(".aida").exists());
        }
    }

    #[test]
    fn story_4551_verbs_match_actionable_rendering() {
        // The exhaustive matches hold the variants and their rendered verbs.
        let classifier = include_str!("../events.rs")
            .split_once("pub fn is_actionable")
            .unwrap()
            .1;
        let classifier = classifier.split_once("pub fn is_terminal").unwrap().0;
        let actionable = classifier.split_once("=> false,").unwrap().1;
        let variants = actionable
            .split("EventKind::")
            .skip(1)
            .map(|arm| arm.split_whitespace().next().unwrap())
            .collect::<BTreeSet<_>>();
        let describe = include_str!("../watch.rs")
            .split_once("fn describe(")
            .unwrap()
            .1;
        let describe = describe.split_once("fn stale_wake_line(").unwrap().0;
        let mut verbs = BTreeSet::new();
        for arm in describe.split("EventKind::").skip(1) {
            if variants.contains(arm.split_whitespace().next().unwrap()) {
                let verb = arm.split_once("=>").unwrap().1.split('"').nth(1).unwrap();
                verbs.insert(verb);
            }
        }
        let state = drain_state::DrainState::new_single("S", "r", false);
        let mut stopped = state.clone();
        stopped.stopped_at = Some("now".into());
        let stale = stale_wake_line(&DrainStatus::Stale(state)).unwrap();
        let stopped = stale_wake_line(&DrainStatus::Stopped(stopped)).unwrap();
        verbs.insert(stale.split_whitespace().nth(1).unwrap());
        verbs.insert(stopped.split_whitespace().nth(1).unwrap());
        assert_eq!(verbs, VERBS.split_whitespace().collect());
    }
}
