// trace:STORY-4551 | ai:codex
use super::*;
use crate::cast_recording::shell_quote;
use crate::drain_caps::parse_duration;
use aida_core::write_atomic;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::ErrorKind::{NotFound, WouldBlock};
use std::os::unix::fs::MetadataExt;
use std::time::Instant;

const VERBS: &str = "ci-terminal phase-done-pr spec-shelved spec-skipped spec-retried
reclassified-needs-human punt-filed advisor-escalated pr-merged merge-hold-changed
mandate-changed mandate-drive-due land-mode-changed review-watch-ready review-verdict-recorded
disposition-changed execution-mode-changed spec-completed run-completed queue-drained unread-mail
unshipped-work-detected compete-outcome cron-job-fired cron-job-failed mail-received shift-tick
completion-withheld unknown relay-parent-grant-renewal drain-crashed drain-stopped";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Mark {
    inode: u64,
    offset: u64,
    drain: Option<(u32, String)>,
}

fn open(path: &Path) -> std::io::Result<Option<File>> {
    match File::open(path) {
        Err(e) if e.kind() == NotFound => Ok(None),
        r => r.map(Some),
    }
}

// Slices 2 and 3 use this lock probe.
#[allow(dead_code)]
pub(crate) fn wait_running(root: &Path, seat: &str) -> bool {
    let Some(name) = seat_name(seat) else {
        return false;
    };
    File::open(root.join(format!(".aida/wait-{name}.lock")))
        .and_then(|f| fs2::FileExt::try_lock_exclusive(&f))
        .is_err_and(|e| e.kind() == WouldBlock)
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
    let seat = args
        .seat
        .as_deref()
        .map(|s| seat_filter(root, s))
        .transpose()?;
    let name = seat.as_ref().map_or("all", |s| &s.selected);
    let feed = Feed {
        seat: seat.as_ref(),
        ..Feed::default()
    };
    let time = args.limit.as_deref().unwrap_or("2h");
    let limit = parse_duration(time).ok_or_else(|| anyhow::anyhow!("invalid duration {time}"))?;
    let mut cmd = String::from("aida watch --until-wake");
    if args.emit_wakes {
        cmd.push_str(" --emit-wakes");
    }
    let mut add = |flag: &str, v: &str| cmd.push_str(&format!(" --{flag} {}", shell_quote(v)));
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
    let base = root.join(format!(".aida/wait-{name}"));
    let token = uuid::Uuid::new_v4().to_string();
    let owner = base.with_extension("token");
    let mark = base.with_extension("mark");
    let mut lock = None;
    let result = (|| -> Result<bool> {
        fs::create_dir_all(root.join(".aida"))?;
        let file = File::options()
            .create(true)
            .append(true)
            .open(base.with_extension("lock"))?;
        write_atomic(&owner, &token)?;
        let start = Instant::now();
        while let Err(e) = fs2::FileExt::try_lock_exclusive(&file) {
            let left = Duration::from_secs(10).saturating_sub(start.elapsed());
            anyhow::ensure!(e.kind() == WouldBlock && !left.is_zero(), "wait lock: {e}");
            std::thread::sleep(left.min(FOLLOW_POLL));
        }
        lock = Some(file);
        let mut m = Mark::default();
        if let Some(f) = open(&mark)? {
            m = serde_json::from_reader(f)?;
        } else {
            // Pin EOF before the first wait so a killed wait can replay.
            if let Some(f) = open(&path)? {
                let meta = f.metadata()?;
                (m.inode, m.offset) = (meta.ino(), meta.len());
            }
            write_atomic(&mark, serde_json::to_vec(&m)?)?;
        }
        let start = Instant::now();
        let mut wakes = Wakes::default();
        let mut deadline = None;
        loop {
            if fs::read_to_string(&owner)? != token {
                return Ok(true);
            }
            if let Some(f) = open(&path)? {
                if m.inode != 0 && m.inode != f.metadata()?.ino() {
                    match open(&events::events_archive_path(root))? {
                        Some(old) if old.metadata()?.ino() == m.inode => {
                            m.scan(old, feed, &mut wakes, &args.only)?
                        }
                        _ => print("events may be missing after rotation")?,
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
        let Wakes { lines, skipped } = wakes;
        if skipped > 0 {
            print(&format!("{skipped} older events left out"))?;
        }
        if lines.is_empty() {
            print(&format!("no event in {time}"))?;
        }
        for line in &lines {
            print(line)?;
        }
        write_atomic(&mark, serde_json::to_vec(&m)?)?;
        Ok(false)
    })();
    if matches!(result, Ok(true)) {
        print("another wait of this seat took over; do not start a new one")?;
    } else {
        if let Err(error) = &result {
            eprintln!("wait failed: {error:#}");
        }
        print(&format!("start the wait again: {cmd}"))?;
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
    const RESTART: &str = "start the wait again: aida watch --until-wake --for 0\n";
    const QUIET: &str = "no event in 0\nstart the wait again: aida watch --until-wake --for 0\n";

    fn mail(root: &Path, n: u32) {
        let event = Event::new(None, "", EventKind::MailReceived { to: n.to_string() });
        events::emit_recorded(root, &event).unwrap();
    }

    fn wait(root: &Path, flags: &str) -> String {
        let args = WatchArgs::parse_from(flags.split_whitespace());
        let mut text = String::new();
        let print = |line: &str| {
            assert!(wait_running(root, "all"));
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

    fn await_start(root: &Path) {
        let until = Instant::now() + Duration::from_secs(1);
        while !root.join(".aida/wait-all.mark").exists() && Instant::now() < until {
            thread::yield_now();
        }
        assert!(wait_running(root, "all"));
    }

    #[test]
    fn story_4551_event_during_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        thread::scope(|scope| {
            let active = scope.spawn(|| wait(root, "watch --until-wake --for 2s"));
            await_start(root);
            mail(root, 7);
            let wake = active.join().unwrap();
            assert!(wake.starts_with("WAKE mail-received — mail sent to 7\n"));
            assert!(wake.ends_with("start the wait again: aida watch --until-wake --for 2s\n"));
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
        let flags = "watch --until-wake --for 2s";
        thread::scope(|scope| {
            let old = scope.spawn(|| wait(root, flags));
            await_start(root);
            let new = scope.spawn(|| wait(root, flags));
            assert_eq!(
                old.join().unwrap(),
                "another wait of this seat took over; do not start a new one\n"
            );
            mail(root, 7);
            let wake = new.join().unwrap();
            assert!(wake.starts_with("WAKE mail-received"));
            assert!(wake.ends_with("aida watch --until-wake --for 2s\n"));
        });
        assert!(!wait_running(root, "all"));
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
        assert_eq!(lines[1], "start the wait again: aida watch --until-wake --for '1 min' --only drain-stopped --only mail-received");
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
        let mut cli = std::process::Command::new(crate::test_exec::matching_aida_cli());
        cli.current_dir(root).env_clear().env("HOME", root).args([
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
            "no event in 0\nstart the wait again: aida watch --until-wake --seat advisor --for 0\n"
        );
        assert!(tmp.path().join(".aida/wait-advisor.mark").exists());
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
