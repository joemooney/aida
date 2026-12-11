//! Operator-facing progress shared by the command and script deputies.
// trace:STORY-2853 | ai:codex
// trace:STORY-2853 | ai:claude

use chrono::{DateTime, Local, NaiveDate, Utc};
use std::fmt::Arguments;
use std::io::Write;
use std::time::{Duration, Instant};

#[derive(clap::Args, Clone, Copy, Debug, Default)]
pub(crate) struct Progress {
    /// Show only refusals and errors.
    #[arg(long, conflicts_with = "verbose")]
    quiet: bool,
    /// Also relay live job output to this terminal.
    #[arg(long)]
    verbose: bool,
}

impl Progress {
    #[cfg(test)]
    pub(crate) fn verbose_mode() -> Self {
        Self {
            quiet: false,
            verbose: true,
        }
    }

    pub(crate) fn verbose(self) -> bool {
        self.verbose
    }

    pub(crate) fn event(self, now: DateTime<Utc>, message: Arguments<'_>) {
        if !self.quiet {
            diagnostic(now, message);
        }
    }
}

pub(crate) fn diagnostic(now: DateTime<Utc>, message: Arguments<'_>) {
    let local = now.with_timezone(&Local);
    let _ = writeln!(
        std::io::stderr().lock(),
        "[{}] {}",
        local.format("%H:%M:%S"),
        single_line(&message.to_string())
    );
}

pub(crate) fn single_line(message: &str) -> String {
    // Job records and scripts can contain terminal controls or line breaks.
    let mut line = String::with_capacity(message.len());
    for c in message.chars() {
        if c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

pub(crate) fn preview(text: &str) -> String {
    let mut chars = text.chars();
    let mut preview: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct Idle {
    since: Option<DateTime<Local>>,
    last_beat: Option<Instant>,
    day: Option<NaiveDate>,
    jobs_today: usize,
    handled: usize,
}

impl Idle {
    pub(crate) fn observe(
        &mut self,
        mode: Progress,
        now: DateTime<Utc>,
        running: bool,
        handled: usize,
    ) {
        if let Some(line) = self.tick(now, Instant::now(), running, handled) {
            mode.event(now, format_args!("{line}"));
        }
    }

    fn tick(
        &mut self,
        now: DateTime<Utc>,
        at: Instant,
        running: bool,
        handled: usize,
    ) -> Option<String> {
        let local = now.with_timezone(&Local);
        let day = local.date_naive();
        if self.day != Some(day) {
            self.day = Some(day);
            self.jobs_today = 0;
        }
        let new_jobs = handled - self.handled;
        self.handled = handled;
        self.jobs_today += new_jobs;
        if running {
            self.since = None;
            return None;
        }
        if self.since.is_none() || new_jobs > 0 {
            self.since = Some(local);
            self.last_beat = Some(at);
            return None;
        }
        let last = self.last_beat.get_or_insert(at);
        if at.duration_since(*last) < HEARTBEAT_INTERVAL {
            return None;
        }
        *last = at;
        Some(format!(
            "idle since {}, {} jobs today",
            self.since?.format("%H:%M"),
            self.jobs_today
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn story_2853_idle_heartbeat_resets_after_work_and_at_local_midnight() {
        let mut idle = Idle::default();
        let start = Instant::now();
        let now = Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap()
            .to_utc();
        let tick = |idle: &mut Idle, secs, running, handled| {
            idle.tick(
                now + chrono::Duration::seconds(secs as i64),
                start + Duration::from_secs(secs),
                running,
                handled,
            )
        };
        assert!(tick(&mut idle, 0, false, 0).is_none());
        assert!(tick(&mut idle, 599, false, 0).is_none());
        assert!(tick(&mut idle, 600, false, 0)
            .unwrap()
            .ends_with("0 jobs today"));
        assert!(tick(&mut idle, 601, false, 0).is_none());
        assert!(tick(&mut idle, 1200, false, 0).is_some());
        assert!(tick(&mut idle, 1900, true, 0).is_none());
        assert!(tick(&mut idle, 2000, false, 2).is_none());
        assert!(tick(&mut idle, 2599, false, 2).is_none());
        assert!(tick(&mut idle, 2600, false, 2)
            .unwrap()
            .ends_with("2 jobs today"));
        let next_day = now + chrono::Duration::days(2);
        let line = idle.tick(next_day, start + Duration::from_secs(3200), false, 2);
        assert!(line.unwrap().ends_with("0 jobs today"));
    }

    #[test]
    fn story_2853_progress_escapes_controls_on_one_line() {
        assert_eq!(
            single_line("echo café\r\n\x1b[2J\u{2028}"),
            r"echo café\r\n\u{1b}[2J\u{2028}"
        );
        assert_eq!(preview(&"é".repeat(200)), format!("{}…", "é".repeat(160)));
    }
}
