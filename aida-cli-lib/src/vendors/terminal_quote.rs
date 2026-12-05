//! Bounded display evidence from one headless invocation.
// trace:TASK-3978 | ai:codex
use aida_core::{exec_context::Environment, vendors::LaunchVendor};
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

const MAX_EVENT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_QUOTE_CHARS: usize = 4000;

pub(crate) enum RolloutHome<'a> {
    Native(&'a Path),
    Contained(&'a Path),
}

pub(crate) fn command_home(vendor: LaunchVendor, command: &mut Command) -> Option<PathBuf> {
    if vendor != LaunchVendor::Codex {
        return None;
    }
    let parent = (!super::profile::environment_is_cleared(command)).then(Environment::capture);
    let env = |name| match command.get_envs().find(|(key, _)| *key == name) {
        Some((_, value)) => value.map(PathBuf::from),
        None => parent
            .as_ref()
            .and_then(|env| env.get(name))
            .map(PathBuf::from),
    };
    let home = env("CODEX_HOME")
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| Some(env("HOME").or_else(crate::home_dir)?.join(".codex")))?;
    let home = match command.get_current_dir() {
        Some(cwd) => cwd.join(home),
        None => home,
    };
    Some(home.canonicalize().unwrap_or(home))
}

pub(crate) fn capture(
    vendor: LaunchVendor,
    log: &Path,
    worktree: &Path,
    vendor_home: Option<RolloutHome<'_>>,
    launched_at: DateTime<Utc>,
) -> Option<String> {
    let mut stream = StreamQuote::default();
    events(log, |event| stream.observe(vendor, event))?;
    if vendor == LaunchVendor::Codex {
        let canonical_worktree = worktree.canonicalize().ok();
        let worktree = canonical_worktree.as_deref().unwrap_or(worktree);
        let rollout_quote = stream
            .thread
            .as_deref()
            .zip(vendor_home)
            .and_then(|(id, home)| rollout_quote(home, id, worktree, launched_at));
        // A matching completed tool-only turn explicitly has no final text.
        return rollout_quote.unwrap_or(stream.terminal);
    }
    stream.terminal
}

#[derive(Default)]
struct StreamQuote {
    thread: Option<String>,
    in_turn: bool,
    candidate: Option<String>,
    terminal: Option<String>,
}

impl StreamQuote {
    fn observe(&mut self, vendor: LaunchVendor, event: Option<&Value>) {
        let Some(event) = event else {
            // A too-large event inside a turn may have replaced the candidate.
            self.candidate = None;
            return;
        };
        match (vendor, event["type"].as_str().unwrap_or_default()) {
            (LaunchVendor::Codex, "thread.started") => {
                self.thread = event["thread_id"]
                    .as_str()
                    .filter(|id| crate::codex_resume::valid_thread_id(id))
                    .map(str::to_owned);
            }
            (LaunchVendor::Codex, "turn.started") => {
                self.in_turn = true;
                self.candidate = None;
                self.terminal = None;
            }
            (LaunchVendor::Codex, "item.completed")
                if self.in_turn && event["item"]["type"] == "agent_message" =>
            {
                self.candidate = event["item"]["text"].as_str().and_then(quote_text);
            }
            (LaunchVendor::Codex, "turn.completed") if self.in_turn => self.finish(),
            (LaunchVendor::Codex, "turn.failed") => {
                self.in_turn = false;
                self.candidate = None;
                self.terminal = None;
            }
            (LaunchVendor::Claude, "user") => self.candidate = None,
            (LaunchVendor::Claude, "assistant") => {
                self.candidate = event["message"]["content"].as_array().and_then(|blocks| {
                    let chunks = blocks.iter().filter_map(|block| {
                        (block["type"] == "text")
                            .then(|| block["text"].as_str())
                            .flatten()
                    });
                    quote_chunks(chunks)
                });
            }
            (LaunchVendor::Claude, "result") => self.finish(),
            _ => {}
        }
    }

    fn finish(&mut self) {
        self.in_turn = false;
        self.terminal = self.candidate.take();
    }
}

fn rollout_quote(
    vendor_home: RolloutHome<'_>,
    thread: &str,
    worktree: &Path,
    launched_at: DateTime<Utc>,
) -> Option<Option<String>> {
    use std::os::fd::AsRawFd;

    let sessions = match vendor_home {
        RolloutHome::Native(home) => match open_sessions(home, true) {
            Ok(sessions) => sessions,
            Err(error) => {
                eprintln!("could not read terminal message from native Codex sessions: {error:#}");
                return None;
            }
        },
        RolloutHome::Contained(home) => open_sessions(home, false).ok()?,
    };
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", sessions.as_raw_fd()));
    let rollout = crate::codex_resume::find_unique_rollout(&pinned, thread)?;
    if rollout.cwd.as_deref() != Some(worktree) {
        return None;
    }

    let mut identity_matches = None;
    let mut starts = 0;
    let mut turn = None;
    let mut quote = None;
    events(&rollout.path, |event| {
        if identity_matches.is_none() {
            identity_matches = Some(event.is_some_and(|event| {
                event["type"] == "session_meta"
                    && event["payload"]["id"] == thread
                    && event["payload"]["cwd"].as_str().map(Path::new) == Some(worktree)
            }));
            return;
        }
        let Some(event) = event else {
            turn = None;
            return;
        };
        if event["type"] != "event_msg" {
            return;
        }
        let payload = &event["payload"];
        match payload["type"].as_str() {
            Some("task_started") => {
                quote = None;
                turn = None;
                if event["timestamp"]
                    .as_str()
                    .and_then(|value| value.parse::<DateTime<Utc>>().ok())
                    .is_some_and(|timestamp| timestamp >= launched_at)
                {
                    starts += 1;
                    turn = payload["turn_id"]
                        .as_str()
                        .filter(|id| !id.trim().is_empty())
                        .map(str::to_owned);
                }
            }
            Some("task_complete") => {
                let completion_id = payload["turn_id"].as_str();
                quote = turn
                    .take()
                    .filter(|id| completion_id == Some(id.as_str()))
                    .map(|_| payload["last_agent_message"].as_str().and_then(quote_text));
            }
            Some("turn_aborted") => {
                turn = None;
                quote = None;
            }
            _ => {}
        }
    })?;
    // The invocation emits a single turn. With competing rollout turns, its
    // own stdout is the only attributable evidence.
    (identity_matches == Some(true) && starts == 1)
        .then_some(quote)
        .flatten()
}

fn open_sessions(home: &Path, native: bool) -> anyhow::Result<File> {
    use std::os::fd::AsRawFd;

    let pin = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("opening directory {}", path.display()))
    };
    let home_dir = pin(home)?;
    let sessions = PathBuf::from(format!("/proc/self/fd/{}/sessions", home_dir.as_raw_fd()));
    if native {
        // The native user's sessions may live outside the configured home.
        // Resolve from the pinned home, then open the resolved directory.
        let sessions = sessions
            .canonicalize()
            .with_context(|| format!("resolving {}", home.join("sessions").display()))?;
        pin(&sessions)
    } else {
        pin(&sessions)
    }
}

fn events(path: &Path, mut observe: impl FnMut(Option<&Value>)) -> Option<()> {
    let file: File = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // Take a size snapshot so concurrent appends cannot keep a launcher here.
    let size = file.metadata().ok()?.len();
    let mut input = BufReader::new(file.take(size));
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(MAX_EVENT_BYTES)
            .read_until(b'\n', &mut line)
            .ok()?
            == 0
        {
            return Some(());
        }
        if line.last() != Some(&b'\n') && line.len() as u64 == MAX_EVENT_BYTES {
            input.skip_until(b'\n').ok()?;
            observe(None);
        } else {
            let event = serde_json::from_slice(&line).ok();
            observe(event.as_ref());
        }
    }
}

fn quote_text(text: &str) -> Option<String> {
    quote_chunks(std::iter::once(text))
}

fn quote_chunks<'a>(chunks: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut chars = chunks
        .enumerate()
        .flat_map(|(index, text)| (index > 0).then_some('\n').into_iter().chain(text.chars()));
    let excerpt: String = chars.by_ref().take(MAX_QUOTE_CHARS).collect();
    if excerpt.trim().is_empty() {
        return None;
    }
    let suffix = if chars.next().is_some() {
        " (excerpt)"
    } else {
        ""
    };
    Some(format!("{excerpt:?}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn write_quote_log(log: &Path) {
        let mut stream = File::create(log).unwrap();
        for event in [
            json!({"type":"thread.started", "thread_id":"thread-one"}),
            json!({"type":"turn.started"}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":"current stdout"}}),
            json!({"type":"turn.completed"}),
        ] {
            writeln!(stream, "{event}").unwrap();
        }
    }

    #[test]
    fn task_3978_native_quote_follows_relocated_sessions_directory() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let home = root.join("native-home");
        let relocated = root.join("relocated-sessions");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&relocated).unwrap();
        symlink("native-home", root.join("configured-home")).unwrap();
        symlink("../relocated-sessions", home.join("sessions")).unwrap();
        let mut command = Command::new("unused");
        command
            .current_dir(root)
            .env("CODEX_HOME", "configured-home");
        let command_home = command_home(LaunchVendor::Codex, &mut command).unwrap();
        assert_eq!(command_home, home.canonicalize().unwrap());

        let log = root.join("stream");
        write_quote_log(&log);
        let mut rollout = File::create(relocated.join("rollout-example-thread-one.jsonl")).unwrap();
        let started = "2026-11-30T00:01:00Z".parse().unwrap();
        for event in [
            json!({"type":"session_meta","payload":{"id":"thread-one","cwd":root.canonicalize().unwrap()}}),
            json!({"timestamp":"2026-11-30T00:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn","last_agent_message":"relocated rollout"}}),
        ] {
            writeln!(rollout, "{event}").unwrap();
        }
        symlink("native-home", root.join(".codex")).unwrap();
        command.env("HOME", root).env("CODEX_HOME", "");
        let command_home = super::command_home(LaunchVendor::Codex, &mut command).unwrap();
        let capture_quote = |home| capture(LaunchVendor::Codex, &log, root, Some(home), started);
        assert_eq!(
            capture_quote(RolloutHome::Native(&command_home)).as_deref(),
            Some(r#""relocated rollout""#),
        );
        assert_eq!(
            capture_quote(RolloutHome::Contained(&command_home)).as_deref(),
            Some(r#""current stdout""#),
        );
        std::fs::remove_file(home.join("sessions")).unwrap();
        symlink(&log, home.join("sessions")).unwrap();
        assert!(open_sessions(&command_home, true).is_err());
        assert_eq!(
            capture_quote(RolloutHome::Native(&command_home)).as_deref(),
            Some(r#""current stdout""#),
        );
    }

    #[test]
    fn task_3978_rollout_needs_two_present_matching_turn_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sessions = root.join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let log = root.join("stream");
        write_quote_log(&log);
        let meta = json!({"type":"session_meta","payload":{"id":"thread-one","cwd":root.canonicalize().unwrap()}});
        let started = "2026-11-30T00:01:00Z".parse().unwrap();
        for (start_id, end_id, message, expected) in [
            (
                None,
                None,
                Some("uncorroborated"),
                Some(r#""current stdout""#),
            ),
            (None, None, None, Some(r#""current stdout""#)),
            (Some("turn"), None, None, Some(r#""current stdout""#)),
            (None, Some("turn"), None, Some(r#""current stdout""#)),
            (Some(""), Some(""), None, Some(r#""current stdout""#)),
            (
                Some("turn"),
                Some("other"),
                None,
                Some(r#""current stdout""#),
            ),
            (Some("turn"), Some("turn"), None, None),
        ] {
            let mut rollout =
                File::create(sessions.join("rollout-example-thread-one.jsonl")).unwrap();
            let mut start = json!({"timestamp":"2026-11-30T00:01:01Z","type":"event_msg","payload":{"type":"task_started"}});
            if let Some(id) = start_id {
                start["payload"]["turn_id"] = json!(id);
            }
            let mut end = json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":message}});
            if let Some(id) = end_id {
                end["payload"]["turn_id"] = json!(id);
            }
            writeln!(rollout, "{meta}\n{start}\n{end}").unwrap();
            assert_eq!(
                capture(
                    LaunchVendor::Codex,
                    &log,
                    root,
                    Some(RolloutHome::Contained(root)),
                    started,
                )
                .as_deref(),
                expected,
                "start={start_id:?}, completion={end_id:?}",
            );
        }
    }

    #[test]
    fn task_3978_rollout_quote_uses_private_home_and_current_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        let private_home = tmp.path().join("private-home");
        let sessions = private_home.join("sessions").join("2026/11/30");
        std::fs::create_dir_all(&sessions).unwrap();
        let log = tmp.path().join("stream");
        let rollout = sessions.join("rollout-example-thread-one.jsonl");
        let started = "2026-11-30T00:01:00Z".parse::<DateTime<Utc>>().unwrap();
        write_quote_log(&log);
        let quote = || {
            capture(
                LaunchVendor::Codex,
                &log,
                &worktree,
                Some(RolloutHome::Contained(&private_home)),
                started,
            )
        };
        let mut file = File::create(&rollout).unwrap();
        let previous = json!({"type":"session_meta","payload":{"id":"thread-one","cwd":worktree,"timestamp":"2026-11-30T00:00:00Z"}});
        writeln!(file, "{previous}").unwrap();
        writeln!(file, "{}", json!({"timestamp":"2026-11-30T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}})).unwrap();
        writeln!(file, "{}", json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","last_agent_message":"stale"}})).unwrap();
        assert_eq!(quote().as_deref(), Some(r#""current stdout""#));

        let terminal = format!("stopped here {}", "x".repeat(400_000));
        writeln!(file, "{}", json!({"timestamp":"2026-11-30T00:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t2"}})).unwrap();
        writeln!(file, "{}", json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t2","last_agent_message":terminal}})).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"later-diagnostics","text":"x".repeat(500_000)})
        )
        .unwrap();
        let captured = quote().unwrap();
        assert!(captured.starts_with(r#""stopped here "#));
        assert!(captured.ends_with(r#"" (excerpt)"#));
        assert!(captured.len() < 4100);

        writeln!(file, "{}", json!({"timestamp":"2026-11-30T00:01:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t3"}})).unwrap();
        assert_eq!(quote().as_deref(), Some(r#""current stdout""#));
    }

    #[test]
    fn task_3978_claude_terminal_quote_escapes_controls_and_stays_one_line() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("stream");
        let mut file = File::create(&log).unwrap();
        for event in [
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"old tool preamble"}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","content":"ignored"}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"end\x1b[2J\0\r\u{009b}\u{202e} \"quote\""},{"type":"text","text":"another block"}]}}),
            json!({"type":"result","subtype":"success"}),
            json!({"type":"unrelated","text":"x".repeat(450_000)}),
        ] {
            writeln!(file, "{event}").unwrap();
        }
        let quote = capture(LaunchVendor::Claude, &log, tmp.path(), None, Utc::now()).unwrap();
        assert!(quote.starts_with('"') && quote.ends_with('"'), "{quote}");
        assert!(
            !quote.chars().any(|ch| ch.is_control() || ch == '\u{202e}'),
            "{quote}"
        );
        assert!(quote.contains(r#" \"quote\"\nanother block"#), "{quote}");
        assert!(!quote.contains("old tool preamble"), "{quote}");
    }

    #[test]
    fn task_3978_open_or_textless_turn_has_no_previous_quote() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("stream");
        let mut file = File::create(&log).unwrap();
        for event in [
            json!({"type":"turn.started"}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":"previous turn"}}),
            json!({"type":"turn.completed"}),
            json!({"type":"turn.started"}),
        ] {
            writeln!(file, "{event}").unwrap();
        }
        let quote = || capture(LaunchVendor::Codex, &log, tmp.path(), None, Utc::now());
        assert_eq!(quote(), None);
        writeln!(file, r#"{{"type":"turn.completed"}}"#).unwrap();
        assert_eq!(quote(), None);
    }
}
