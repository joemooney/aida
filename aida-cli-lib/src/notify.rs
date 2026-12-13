//! Rule-gated operator notifications.
//!
//! `aida notify check` reads `.aida/events.jsonl`, evaluates the configured
//! `[notify.rules]`, and sends one plain-text message per due rule through the
//! single configured shell command. The message is written on stdin; only the
//! command template's `{title}` / `{rule}` placeholders are substituted.
//!
//! trace:STORY-1029 | ai:codex

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

// trace:STORY-1728 | ai:claude
#[path = "notify_args.rs"]
pub(crate) mod notify_args;
pub(crate) use notify_args::*;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::NotifyCommand;
use crate::events::{self, Event, EventKind};

const STATE_FILE: &str = "notify-highwater";
const LOG_FILE: &str = "notify.log";

#[derive(Debug, Clone, PartialEq, Eq)]
struct NotifyConfig {
    command: String,
    min_interval: Duration,
    quiet_hours: Option<QuietHours>,
    rules: NotifyRules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NotifyRules {
    idle_with_work: bool,
    shelve: bool,
    escalation: bool,
}

impl Default for NotifyRules {
    fn default() -> Self {
        Self {
            idle_with_work: true,
            shelve: true,
            escalation: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QuietHours {
    start_minute: u16,
    end_minute: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct NotifyState {
    #[serde(default)]
    highwater: u64,
    #[serde(default)]
    rules: BTreeMap<String, RuleState>,
    #[serde(default)]
    pending: Vec<PendingNotification>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RuleState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_fire: Option<DateTime<Utc>>,
    #[serde(default)]
    suppressed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingNotification {
    rule: String,
    title: String,
    message: String,
    #[serde(default)]
    queued_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleFire {
    rule: &'static str,
    title: String,
    message: String,
}

pub(crate) fn handle_notify_command(project_root: &Path, cmd: &NotifyCommand) -> Result<()> {
    match cmd {
        NotifyCommand::Check => {
            // trace:STORY-2856 | ai:codex
            if let Err(error) = crate::ci_startup_monitor::check(project_root) {
                eprintln!("notify: startup monitor unavailable: {error:#}");
            }
            let outcome = run_check(project_root, true)?;
            if outcome.configured {
                println!(
                    "notify: {} sent, {} suppressed, {} pending",
                    outcome.sent, outcome.suppressed, outcome.pending
                );
            }
            Ok(())
        }
        NotifyCommand::Test => notify_test(project_root),
        NotifyCommand::Status => notify_status(project_root),
    }
}

pub(crate) fn passive_check(project_root: &Path) -> Result<()> {
    run_check(project_root, false).map(|_| ())
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DirectNotifyOutcome {
    pub(crate) configured: bool,
    pub(crate) sent: usize,
    pub(crate) suppressed: usize,
    pub(crate) pending: usize,
}

/// What [`send_direct`] actually did with one message.
// trace:TASK-1492 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectDelivery {
    /// `[notify] command` is unset; nothing was sent.
    NotConfigured,
    /// The command ran and succeeded.
    Sent,
    /// Quiet hours: queued, and sent by the next `aida notify check` after
    /// they end.
    Deferred,
    /// The rule fired within its `min_interval`; dropped, not queued.
    Suppressed,
}

impl DirectNotifyOutcome {
    /// The single-message outcome.
    // trace:TASK-1492 | ai:claude
    pub(crate) fn delivery(&self) -> DirectDelivery {
        if !self.configured {
            DirectDelivery::NotConfigured
        } else if self.sent > 0 {
            DirectDelivery::Sent
        } else if self.pending > 0 {
            DirectDelivery::Deferred
        } else {
            DirectDelivery::Suppressed
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CheckOutcome {
    configured: bool,
    sent: usize,
    suppressed: usize,
    pending: usize,
}

pub(crate) fn send_direct(
    project_root: &Path,
    rule: &str,
    title: &str,
    message: &str,
) -> Result<DirectNotifyOutcome> {
    send_direct_bounded(project_root, rule, title, message, None)
}

// Errors before transport invocation cannot have published a notification.
// trace:TASK-3074 | ai:codex
#[derive(Debug)]
struct DirectPublicationRefused;
impl std::fmt::Display for DirectPublicationRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("operator notification refused before publication")
    }
}
impl std::error::Error for DirectPublicationRefused {}

pub(crate) fn direct_publication_refused(error: &anyhow::Error) -> bool {
    error.is::<DirectPublicationRefused>()
}

/// [`send_direct`] with a bound on how long the notify command may run: a
/// caller with a deadline (the night-shift tick) passes one, and a command
/// still running at the bound is killed and reported as a failure.
// trace:TASK-1492 | ai:claude
pub(crate) fn send_direct_bounded(
    project_root: &Path,
    rule: &str,
    title: &str,
    message: &str,
    timeout: Option<Duration>,
) -> Result<DirectNotifyOutcome> {
    let Some(config) =
        NotifyConfig::load(project_root).map_err(|e| e.context(DirectPublicationRefused))?
    else {
        return Ok(DirectNotifyOutcome::default());
    };
    send_direct_with_config(project_root, rule, title, message, timeout, &config)
}

fn send_direct_with_config(
    project_root: &Path,
    rule: &str,
    title: &str,
    message: &str,
    timeout: Option<Duration>,
    config: &NotifyConfig,
) -> Result<DirectNotifyOutcome> {
    let mut state = load_state(project_root).unwrap_or_default();
    let mut outcome = DirectNotifyOutcome {
        configured: true,
        ..DirectNotifyOutcome::default()
    };

    let now = Utc::now();
    if should_suppress(&mut state, rule, now, config.min_interval) {
        outcome.suppressed += 1;
        save_state(project_root, &state).map_err(|e| e.context(DirectPublicationRefused))?;
        return Ok(outcome);
    }

    if config.is_quiet(local_time_now()) {
        state.pending.push(PendingNotification {
            rule: rule.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            queued_at: Some(now),
        });
        outcome.pending += 1;
        save_state(project_root, &state).map_err(|e| e.context(DirectPublicationRefused))?;
        return Ok(outcome);
    }

    match run_command_bounded(project_root, config, rule, title, message, timeout) {
        Ok(()) => {
            mark_sent(&mut state, rule, now);
            outcome.sent += 1;
        }
        Err(err) => {
            let refused = direct_publication_refused(&err);
            log_failure(project_root, anyhow::anyhow!("{err:#}"));
            if refused {
                save_state(project_root, &state)
                    .map_err(|e| e.context(DirectPublicationRefused))?;
                return Err(err);
            }
            save_state(project_root, &state)?;
            anyhow::bail!("notify command failed; see .aida/{LOG_FILE}");
        }
    }
    save_state(project_root, &state)?;
    Ok(outcome)
}

// Tests pin the local clock so quiet-hours outcomes do not depend on when
// they run; production always reads the wall clock.
// trace:BUG-2955 | ai:claude
#[cfg(test)]
thread_local! {
    static TEST_LOCAL_TIME: std::cell::Cell<Option<NaiveTime>> = const { std::cell::Cell::new(None) };
}

fn local_time_now() -> NaiveTime {
    #[cfg(test)]
    if let Some(pinned) = TEST_LOCAL_TIME.with(std::cell::Cell::get) {
        return pinned;
    }
    Local::now().time()
}

fn run_check(project_root: &Path, report_failures: bool) -> Result<CheckOutcome> {
    // Each path persists its successes before errors are combined.
    // trace:BUG-2631 | ai:codex
    let health = crate::seat_health::check(project_root);
    let ordinary = run_ordinary_check(project_root, report_failures);
    match (health, ordinary) {
        (Ok(()), result) => result,
        (Err(health), Ok(_)) => Err(health),
        (Err(health), Err(ordinary)) => {
            anyhow::bail!("seat health: {health:#}; ordinary notifications: {ordinary:#}")
        }
    }
}

fn run_ordinary_check(project_root: &Path, report_failures: bool) -> Result<CheckOutcome> {
    let Some(config) = NotifyConfig::load(project_root)? else {
        return Ok(CheckOutcome::default());
    };
    let mut state = load_state(project_root).unwrap_or_default();
    let mut outcome = CheckOutcome {
        configured: true,
        ..CheckOutcome::default()
    };

    let now = Utc::now();
    let local_now = local_time_now();
    if config.is_quiet(local_now) {
        let (fires, highwater) = collect_fires(project_root, state.highwater, &config.rules)?;
        state.highwater = highwater;
        for fire in fires {
            if should_suppress(&mut state, fire.rule, now, config.min_interval) {
                outcome.suppressed += 1;
            } else {
                state.pending.push(PendingNotification {
                    rule: fire.rule.to_string(),
                    title: fire.title,
                    message: fire.message,
                    queued_at: Some(now),
                });
                outcome.pending += 1;
            }
        }
        save_state(project_root, &state)?;
        return Ok(outcome);
    }

    let pending = std::mem::take(&mut state.pending);
    for note in pending {
        let sent = run_command(
            project_root,
            &config,
            &note.rule,
            &note.title,
            &note.message,
        );
        if sent.is_ok() {
            mark_sent(&mut state, &note.rule, now);
            outcome.sent += 1;
        } else {
            state.pending.push(note);
            outcome.pending += 1;
            log_failure(project_root, sent.unwrap_err());
        }
    }

    let (fires, highwater) = collect_fires(project_root, state.highwater, &config.rules)?;
    state.highwater = highwater;
    for fire in fires {
        if should_suppress(&mut state, fire.rule, now, config.min_interval) {
            outcome.suppressed += 1;
            continue;
        }
        match run_command(project_root, &config, fire.rule, &fire.title, &fire.message) {
            Ok(()) => {
                mark_sent(&mut state, fire.rule, now);
                outcome.sent += 1;
            }
            Err(err) => {
                log_failure(project_root, err);
                if report_failures {
                    eprintln!("notify: command failed; see .aida/{LOG_FILE}");
                }
            }
        }
    }
    save_state(project_root, &state)?;
    Ok(outcome)
}

// Urgent health alerts have their own persisted backoff and bypass quiet hours.
// All commands still come exclusively from reviewed default-branch configuration.
// trace:BUG-2631 | ai:codex
pub(crate) fn send_health_alert(root: &Path, title: &str, message: &str) -> Result<bool> {
    let Some(body) = crate::trusted_config::read_trusted_config_toml(root) else {
        return Ok(false);
    };
    let mut commands = Vec::new();
    if let Some(config) = NotifyConfig::from_toml(&body)? {
        commands.push(config.command);
    }
    for command in push_commands(&body)? {
        if !commands.contains(&command) {
            commands.push(command);
        }
    }
    let configured = !commands.is_empty();
    let mut errors = Vec::new();
    for command in commands {
        if let Err(error) = run_push_command(
            root,
            command,
            "seat-health",
            title,
            message,
            Some(Duration::from_secs(5)),
        ) {
            errors.push(error.to_string());
        }
    }
    anyhow::ensure!(
        errors.is_empty(),
        "seat-health push failures: {}",
        errors.join("; ")
    );
    Ok(configured)
}

/// Trimmed, non-empty `[seat_health] push_commands` from reviewed config.
// trace:BUG-2689 | ai:claude
fn push_commands(body: &str) -> Result<Vec<String>> {
    let value: toml::Value = toml::from_str(body)?;
    let Some(extra) = value
        .get("seat_health")
        .and_then(|v| v.get("push_commands"))
    else {
        return Ok(Vec::new());
    };
    let mut commands: Vec<String> = Vec::new();
    for command in extra
        .as_array()
        .context("seat_health.push_commands must be an array")?
    {
        let command = command
            .as_str()
            .context("push command must be a string")?
            .trim();
        if !command.is_empty() && !commands.iter().any(|c| c == command) {
            commands.push(command.to_owned());
        }
    }
    Ok(commands)
}

/// One push-channel invocation: no `min_interval`, no quiet hours.
fn run_push_command(
    root: &Path,
    command: String,
    rule: &str,
    title: &str,
    message: &str,
    timeout: Option<Duration>,
) -> Result<()> {
    let config = NotifyConfig {
        command,
        min_interval: Duration::ZERO,
        quiet_hours: None,
        rules: NotifyRules::default(),
    };
    run_command_bounded(root, &config, rule, title, message, timeout)
}

/// Whether reviewed config names any alert transport: `[notify] command` or
/// `[seat_health] push_commands`.
// trace:BUG-2689 | ai:claude
pub(crate) fn alert_transport_configured(body: &str) -> Result<bool> {
    Ok(NotifyConfig::from_toml(body)?.is_some() || !push_commands(body)?.is_empty())
}

/// Send through reviewed transports, skipping channels that already accepted
/// this notice. Returns whether every configured channel accepted it.
/// trace:BUG-2694 | ai:codex
pub(crate) fn send_alert_all_channels(
    root: &Path,
    rule: &str,
    title: &str,
    message: &str,
    timeout: Option<Duration>,
    accepted: &mut BTreeSet<String>,
) -> Result<bool> {
    let Some(body) = crate::trusted_config::read_trusted_config_toml(root) else {
        return Ok(false);
    };
    let direct = NotifyConfig::from_toml(&body)?;
    let pushes = push_commands(&body)?;
    let mut configured = 0;
    let mut remaining = 0;
    let mut errors = Vec::new();
    let direct_command = direct.as_ref().map(|config| config.command.as_str());
    for (kind, command) in direct_command
        .map(|command| ("notify", command))
        .into_iter()
        .chain(
            pushes
                .iter()
                .filter(|command| Some(command.as_str()) != direct_command)
                .map(|command| ("push", command.as_str())),
        )
    {
        configured += 1;
        let channel = format!("{:x}", Sha256::digest(format!("{kind}\0{command}")));
        if accepted.contains(&channel) {
            continue;
        }
        let result = if let Some(config) = direct.as_ref().filter(|_| kind == "notify") {
            send_direct_with_config(root, rule, title, message, timeout, config).map(|outcome| {
                matches!(
                    outcome.delivery(),
                    DirectDelivery::Sent | DirectDelivery::Deferred
                )
            })
        } else {
            run_push_command(root, command.to_owned(), rule, title, message, timeout).map(|()| true)
        };
        match result {
            Ok(true) => {
                accepted.insert(channel);
            }
            Ok(false) => remaining += 1,
            Err(error) => {
                remaining += 1;
                errors.push(format!("{error:#}"));
            }
        }
    }
    if !errors.is_empty() {
        let detail = errors.join("; ");
        anyhow::ensure!(configured > remaining, "alert push failures: {detail}");
        log_failure(root, anyhow::anyhow!("alert partially delivered: {detail}"));
    }
    Ok(configured > 0 && remaining == 0)
}

fn notify_test(project_root: &Path) -> Result<()> {
    let Some(config) = NotifyConfig::load(project_root)? else {
        println!("notify: off ([notify].command is unset)");
        return Ok(());
    };
    let message = format!(
        "aida notify test\nrule: test\nproject: {}\nlocal time: {}\n",
        project_root.display(),
        Local::now().format("%Y-%m-%d %H:%M:%S %Z")
    );
    let status = run_command(project_root, &config, "test", "aida notify test", &message);
    match status {
        Ok(()) => println!("notify test: exit 0"),
        Err(err) => {
            log_failure(project_root, err);
            println!("notify test: failed; see .aida/{LOG_FILE}");
        }
    }
    Ok(())
}

fn notify_status(project_root: &Path) -> Result<()> {
    let Some(config) = NotifyConfig::load(project_root)? else {
        println!("notify: off ([notify].command is unset)");
        return Ok(());
    };
    let state = load_state(project_root).unwrap_or_default();
    println!("notify: on");
    println!("command: {}", config.command);
    println!("min_interval: {}s", config.min_interval.as_secs());
    if let Some(q) = config.quiet_hours {
        println!(
            "quiet_hours: {:02}:{:02}-{:02}:{:02}",
            q.start_minute / 60,
            q.start_minute % 60,
            q.end_minute / 60,
            q.end_minute % 60
        );
    }
    for rule in ["idle_with_work", "shelve", "escalation"] {
        let enabled = match rule {
            "idle_with_work" => config.rules.idle_with_work,
            "shelve" => config.rules.shelve,
            "escalation" => config.rules.escalation,
            _ => false,
        };
        let rs = state.rules.get(rule).cloned().unwrap_or_default();
        let last = rs
            .last_fire
            .map(|ts| {
                ts.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S %Z")
                    .to_string()
            })
            .unwrap_or_else(|| "never".to_string());
        println!(
            "rule {rule}: {} · last_fire: {last} · suppressed: {}",
            if enabled { "on" } else { "off" },
            rs.suppressed
        );
    }
    if !state.pending.is_empty() {
        println!("pending: {}", state.pending.len());
    }
    Ok(())
}

impl NotifyConfig {
    fn load(project_root: &Path) -> Result<Option<Self>> {
        // notify.command is executed via `sh -c`, so only the reviewed
        // default-branch config may authorize it. Missing trusted config is
        // fail-closed: notifications stay disabled.
        // trace:BUG-1775 | ai:codex
        let Some(body) = crate::trusted_config::read_trusted_config_toml(project_root) else {
            return Ok(None);
        };
        Self::from_toml(&body)
    }

    fn from_toml(body: &str) -> Result<Option<Self>> {
        let value: toml::Value = toml::from_str(body)?;
        let Some(notify) = value.get("notify").and_then(|v| v.as_table()) else {
            return Ok(None);
        };
        let Some(command) = notify
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        else {
            return Ok(None);
        };
        let min_interval = notify
            .get("min_interval")
            .and_then(|v| v.as_str())
            .and_then(parse_duration)
            .unwrap_or_else(|| Duration::from_secs(30 * 60));
        let quiet_hours = notify
            .get("quiet_hours")
            .and_then(|v| v.as_str())
            .and_then(QuietHours::parse);
        let mut rules = NotifyRules::default();
        if let Some(table) = notify.get("rules").and_then(|v| v.as_table()) {
            if let Some(v) = table.get("idle_with_work").and_then(|v| v.as_bool()) {
                rules.idle_with_work = v;
            }
            if let Some(v) = table.get("shelve").and_then(|v| v.as_bool()) {
                rules.shelve = v;
            }
            if let Some(v) = table.get("escalation").and_then(|v| v.as_bool()) {
                rules.escalation = v;
            }
        }
        Ok(Some(Self {
            command,
            min_interval,
            quiet_hours,
            rules,
        }))
    }

    fn is_quiet(&self, local_time: NaiveTime) -> bool {
        self.quiet_hours
            .map(|q| q.contains(local_time))
            .unwrap_or(false)
    }
}

impl QuietHours {
    fn parse(raw: &str) -> Option<Self> {
        let (start, end) = raw.split_once('-')?;
        Some(Self {
            start_minute: parse_time_minutes(start)?,
            end_minute: parse_time_minutes(end)?,
        })
    }

    fn contains(&self, time: NaiveTime) -> bool {
        let minute = (time.hour() * 60 + time.minute()) as u16;
        if self.start_minute <= self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

fn collect_fires(
    project_root: &Path,
    highwater: u64,
    rules: &NotifyRules,
) -> Result<(Vec<RuleFire>, u64)> {
    let path = events::events_path(project_root);
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(_) => return Ok((Vec::new(), highwater)),
    };
    let start = highwater.min(body.len() as u64) as usize;
    let slice = &body[start..];
    let highwater_next = body.len() as u64;
    Ok((evaluate_rules(slice, rules), highwater_next))
}

fn evaluate_rules(body: &str, rules: &NotifyRules) -> Vec<RuleFire> {
    let mut shelved = Vec::new();
    let mut escalated = Vec::new();
    let mut drained_idle = Vec::new();
    let mut run_uuid = String::new();

    for line in body.lines() {
        let Ok(ev) = serde_json::from_str::<Event>(line.trim()) else {
            continue;
        };
        if !ev.run_uuid.is_empty() {
            run_uuid = ev.run_uuid.clone();
        }
        match ev.kind {
            EventKind::SpecShelved { .. } | EventKind::PuntFiled { .. } => {
                if let Some(spec) = ev.spec.clone().or_else(|| punt_spec(&ev.kind)) {
                    shelved.push(spec);
                }
            }
            EventKind::AdvisorEscalated { reason } => {
                escalated.push(format!(
                    "{}{}",
                    ev.spec.unwrap_or_else(|| "drain".into()),
                    if reason.is_empty() {
                        String::new()
                    } else {
                        format!(" ({reason})")
                    }
                ));
            }
            EventKind::QueueDrained {
                shipped,
                shelved,
                excluded_from_batch,
                ineligible,
            } => {
                // TASK-1297: a batch drain excluding approved, role-routed
                // work is alarm-worthy even when it shipped fine — that is
                // exactly the "3 open members re-driven for hours while 16
                // sat outside the filter" incident shape.
                // trace:TASK-1297 | ai:claude
                if shipped == 0
                    || shelved > 0
                    || excluded_from_batch.is_some_and(|count| count > 0)
                    || !ineligible.is_empty()
                {
                    let mut msg = format!("drain shipped {shipped}, shelved {shelved}");
                    if !ineligible.is_empty() {
                        msg.push_str(&format!(
                            "; {} member{} remain ineligible: {}",
                            ineligible.len(),
                            if ineligible.len() == 1 { "" } else { "s" },
                            ineligible
                                .iter()
                                .map(|member| format!("{} ({})", member.spec, member.reason))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    if let Some(excluded_from_batch) =
                        excluded_from_batch.filter(|count| *count > 0)
                    {
                        msg.push_str(&format!(
                            "; {excluded_from_batch} other approved routed spec{} excluded by the batch filter",
                            if excluded_from_batch == 1 { "" } else { "s" }
                        ));
                    }
                    drained_idle.push(msg);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    if rules.shelve && !shelved.is_empty() {
        out.push(rule_fire(
            "shelve",
            "aida: shelved work",
            &shelved,
            run_uuid.as_str(),
            "aida awaiting",
        ));
    }
    if rules.escalation && !escalated.is_empty() {
        out.push(rule_fire(
            "escalation",
            "aida: advisor escalation",
            &escalated,
            run_uuid.as_str(),
            "aida awaiting",
        ));
    }
    if rules.idle_with_work
        && (!drained_idle.is_empty() || !shelved.is_empty() || !escalated.is_empty())
    {
        let mut items = drained_idle;
        items.extend(shelved.iter().map(|s| format!("open work: {s}")));
        items.extend(escalated.iter().map(|s| format!("escalation: {s}")));
        out.push(rule_fire(
            "idle_with_work",
            "aida: idle with open work",
            &items,
            run_uuid.as_str(),
            "aida awaiting",
        ));
    }
    out
}

fn punt_spec(kind: &EventKind) -> Option<String> {
    match kind {
        EventKind::PuntFiled { spec } => Some(spec.clone()),
        _ => None,
    }
}

fn rule_fire(
    rule: &'static str,
    title: &str,
    items: &[String],
    run_uuid: &str,
    recovery: &str,
) -> RuleFire {
    let mut message = String::new();
    message.push_str(&format!("rule: {rule}\n"));
    message.push_str(&format!("title: {title}\n"));
    if !run_uuid.is_empty() {
        message.push_str(&format!("drain id: {run_uuid}\n"));
    }
    message.push_str(&format!(
        "local time: {}\n",
        Local::now().format("%Y-%m-%d %H:%M:%S %Z")
    ));
    message.push_str("items:\n");
    for item in items {
        message.push_str(&format!("- {item}\n"));
    }
    message.push_str(&format!("recovery: {recovery}\n"));
    RuleFire {
        rule,
        title: title.to_string(),
        message,
    }
}

fn should_suppress(
    state: &mut NotifyState,
    rule: &str,
    now: DateTime<Utc>,
    min_interval: Duration,
) -> bool {
    let rs = state.rules.entry(rule.to_string()).or_default();
    let suppress = rs
        .last_fire
        .and_then(|last| (now - last).to_std().ok())
        .map(|elapsed| elapsed < min_interval)
        .unwrap_or(false);
    if suppress {
        rs.suppressed += 1;
    }
    suppress
}

fn mark_sent(state: &mut NotifyState, rule: &str, now: DateTime<Utc>) {
    state.rules.entry(rule.to_string()).or_default().last_fire = Some(now);
}

/// Quote a substitution value for the platform shell. Unix: single-quote
/// wrapping with `'\''` for embedded quotes. Windows `cmd`: no reliable quote
/// exists, so strip the cmd metacharacters instead — these are display
/// strings, not data that must round-trip.
fn shell_quote(value: &str) -> String {
    #[cfg(unix)]
    {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
    #[cfg(windows)]
    {
        let cleaned: String = value
            .chars()
            .filter(|c| !matches!(c, '&' | '|' | '<' | '>' | '^' | '%' | '"' | '`'))
            .collect();
        format!("\"{cleaned}\"")
    }
}

fn run_command(
    project_root: &Path,
    config: &NotifyConfig,
    rule: &str,
    title: &str,
    message: &str,
) -> Result<()> {
    run_command_bounded(project_root, config, rule, title, message, None)
}

/// Run the notify command; with `timeout`, a command still running at the
/// bound is killed and the send fails, so a hung command cannot hold its
/// caller past a deadline.
// trace:TASK-1492 | ai:claude
fn run_command_bounded(
    project_root: &Path,
    config: &NotifyConfig,
    rule: &str,
    title: &str,
    message: &str,
    timeout: Option<Duration>,
) -> Result<()> {
    // Substituted values are spliced into a shell command line, and spec
    // titles carry shell-active characters (backticks, quotes, $). Quote them
    // so title content is data, never code.
    let command = config
        .command
        .replace("{title}", &shell_quote(title))
        .replace("{rule}", &shell_quote(rule));
    #[cfg(unix)]
    let mut child = {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&command)
            .current_dir(project_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // A bounded run gets its own process group, so a timeout can end
        // the whole command (a compound command or a pipeline forks
        // grandchildren that a signal to `sh` alone would orphan).
        // trace:TASK-1492 | ai:claude
        if timeout.is_some() {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.spawn()
            .with_context(|| format!("spawn notify command `{command}`"))
            .map_err(|e| e.context(DirectPublicationRefused))?
    };
    #[cfg(windows)]
    let mut child = Command::new("cmd")
        .arg("/C")
        .arg(&command)
        .current_dir(project_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn notify command `{command}`"))
        .map_err(|e| e.context(DirectPublicationRefused))?;
    let Some(timeout) = timeout else {
        if let Some(mut stdin) = child.stdin.take() {
            write_message(&mut stdin, message)?;
        }
        let output = child.wait_with_output()?;
        if output.status.success() {
            return Ok(());
        }
        anyhow::bail!(
            "notify command exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
    };
    // The message is written on a thread: a hung command that never reads
    // stdin must not hold the caller past the bound once the message is
    // larger than the pipe buffer. The group kill closes the read end, so
    // the blocked write then fails with EPIPE and the thread ends.
    // trace:BUG-1623 | ai:claude
    let (stdin_tx, stdin_rx) = std::sync::mpsc::channel();
    if let Some(mut stdin) = child.stdin.take() {
        let body = message.to_string();
        std::thread::spawn(move || {
            let _ = stdin_tx.send(write_message(&mut stdin, &body));
        });
    }
    // stderr is drained on a thread so a chatty command cannot block on a
    // full pipe. The pipe may outlive the shell: a descendant that left the
    // group (`setsid`, a daemonizing helper) keeps it open everywhere, and
    // off Linux a background child of a command that exited on its own is
    // not group-killed either (only Linux kills the group after a normal
    // exit). So the thread is never joined blindly: its text is awaited for
    // a bounded moment and it is otherwise detached.
    // trace:TASK-1492 trace:BUG-1623 | ai:claude
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr, &mut buf);
            let _ = tx.send(buf);
        })
    });
    let started = std::time::Instant::now();
    let polled = loop {
        match poll_exit(&mut child) {
            Ok(ChildPoll::Running) => {}
            other => break other.map(|p| (p, false)),
        }
        if started.elapsed() >= timeout {
            break Ok((ChildPoll::Running, true));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // An unreaped shell's pid is still the live group id: end every process
    // the command started (a timed-out one, or a background leftover), then
    // reap the shell. A poll error leaves the shell unreaped too, so it gets
    // the same cleanup before the error is returned, except ECHILD: the
    // shell is already gone (reaped elsewhere), its pid may have been reused,
    // and a group kill could hit an unrelated group. A shell already reaped
    // by the poll (the non-Linux fallback) is never group-killed either.
    // trace:BUG-1623 | ai:claude
    let (status, timed_out) = match polled {
        Ok((ChildPoll::Reaped(status), _)) => (status, false),
        Ok((_, timed_out)) => {
            kill_group(&mut child);
            (child.wait()?, timed_out)
        }
        Err(e) => {
            if !is_echild(&e) {
                kill_group(&mut child);
                let _ = child.wait();
            }
            return Err(e).context("poll notify command");
        }
    };
    let stderr = rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
    if let Some(reader) = reader {
        if reader.is_finished() {
            let _ = reader.join();
        }
    }
    if timed_out {
        anyhow::bail!(
            "notify command `{command}` still running after {}s; killed",
            timeout.as_secs_f32()
        );
    }
    // A write still blocked here belongs to a stdin holder outside the group;
    // it is not waited for.
    if let Ok(Err(e)) = stdin_rx.recv_timeout(Duration::from_millis(100)) {
        return Err(e).context("write notify message");
    }
    if status.success() {
        return Ok(());
    }
    anyhow::bail!("notify command exited {status}: {}", stderr.trim())
}

/// Write the message to the command's stdin. A notify command is not
/// required to read stdin (`notify-send` takes everything as arguments); if
/// it exits first the write sees EPIPE, which is not a delivery failure.
// trace:BUG-1623 | ai:claude
fn write_message(stdin: &mut std::process::ChildStdin, message: &str) -> std::io::Result<()> {
    match stdin.write_all(message.as_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// Did the poll fail because the child no longer exists (already reaped)?
// trace:BUG-1623 | ai:claude
fn is_echild(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::ECHILD)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// One poll of the bounded command.
// trace:BUG-1623 | ai:claude
pub(crate) enum ChildPoll {
    Running,
    /// Exited but not reaped: its pid is still reserved as the group id.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ExitedUnreaped,
    /// Exited and already reaped by the poll.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Reaped(std::process::ExitStatus),
}

/// Linux: checked WITHOUT reaping the child (`waitid` with `WNOWAIT`), so
/// its pid stays reserved as the process-group id until [`kill_group`] ran
/// and background leftovers of a finished command are ended too.
// trace:TASK-1492 trace:BUG-1623 | ai:claude
#[cfg(target_os = "linux")]
pub(crate) fn poll_exit(child: &mut std::process::Child) -> std::io::Result<ChildPoll> {
    // SAFETY: waitid only writes the zeroed siginfo we own.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: si_pid is valid for a waitid result; 0 means still running.
    Ok(if unsafe { info.si_pid() } != 0 {
        ChildPoll::ExitedUnreaped
    } else {
        ChildPoll::Running
    })
}

/// Elsewhere (macOS/BSD `waitid` with `WNOHANG | WNOWAIT` is not relied on,
/// and Windows has no process groups here): a plain `try_wait`, which reaps.
/// A timed-out command is still group-killed while unreaped; background
/// leftovers of a command that exited on its own are not ended.
// trace:BUG-1623 | ai:claude
#[cfg(not(target_os = "linux"))]
pub(crate) fn poll_exit(child: &mut std::process::Child) -> std::io::Result<ChildPoll> {
    Ok(match child.try_wait()? {
        Some(status) => ChildPoll::Reaped(status),
        None => ChildPoll::Running,
    })
}

/// SIGKILL the command's whole process group (its pgid is the unreaped
/// shell's pid). Windows: the child only.
// trace:TASK-1492 | ai:claude
#[cfg(unix)]
fn kill_group(child: &mut std::process::Child) {
    // SAFETY: plain syscall; the group is ours (process_group(0) at spawn)
    // and the leader is unreaped, so the id cannot have been reused.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_group(child: &mut std::process::Child) {
    let _ = child.kill();
}

fn load_state(project_root: &Path) -> Result<NotifyState> {
    let path = state_path(project_root);
    let body = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&body)?)
}

fn save_state(project_root: &Path, state: &NotifyState) -> Result<()> {
    let path = state_path(project_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(state)? + "\n")?;
    Ok(())
}

fn state_path(project_root: &Path) -> PathBuf {
    project_root.join(".aida").join(STATE_FILE)
}

fn log_failure(project_root: &Path, err: anyhow::Error) {
    let path = project_root.join(".aida").join(LOG_FILE);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = format!("{} {}\n", Utc::now().to_rfc3339(), err);
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(line.as_bytes()));
}

fn parse_duration(raw: &str) -> Option<Duration> {
    let s = raw.trim();
    let (num, mult) = if let Some(n) = s.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 60 * 60)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1)
    } else {
        (s, 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .map(|n| Duration::from_secs(n.saturating_mul(mult)))
}

fn parse_time_minutes(raw: &str) -> Option<u16> {
    let (h, m) = raw.trim().split_once(':')?;
    let h = h.parse::<u16>().ok()?;
    let m = m.parse::<u16>().ok()?;
    if h < 24 && m < 60 {
        Some(h * 60 + m)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Repo {
        dir: tempfile::TempDir,
    }

    impl Repo {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = Self { dir };
            repo.git(&["init", "-q", "-b", "main"]);
            repo.git(&["config", "user.email", "t@t.t"]);
            repo.git(&["config", "user.name", "t"]);
            repo
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }

        fn git(&self, args: &[&str]) {
            let ok = crate::test_git::git_command()
                .arg("-C")
                .arg(self.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        }

        fn write_config(&self, body: &str) {
            let aida = self.path().join(".aida");
            std::fs::create_dir_all(&aida).unwrap();
            std::fs::write(aida.join("config.toml"), body).unwrap();
        }

        fn pin_main(&self) {
            let output = crate::test_git::git_command()
                .arg("-C")
                .arg(self.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            let sha = String::from_utf8(output.stdout).unwrap();
            self.git(&["update-ref", "refs/remotes/origin/main", sha.trim()]);
        }
    }

    // trace:BUG-2955 | ai:claude
    fn pin_local_time_inside_quiet_hours() {
        let noon = NaiveTime::from_hms_opt(12, 0, 0).unwrap();
        TEST_LOCAL_TIME.with(|t| t.set(Some(noon)));
    }

    // trace:BUG-2631 | ai:codex
    #[test]
    fn seat_health_pushes_all_channels_and_ignores_untrusted_edits() {
        let repo = Repo::new();
        repo.write_config(
            r#"[notify]
command = "cat >> desktop"
quiet_hours = "00:00-23:59"
[seat_health]
push_commands = ["cat >> desktop", "cat >> push"]
"#,
        );
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted health transports"]);
        repo.pin_main();
        pin_local_time_inside_quiet_hours();
        repo.write_config("[seat_health]\npush_commands = ['touch forbidden']\n");
        assert!(send_health_alert(repo.path(), "blocked", "prompt text").unwrap());
        assert_eq!(
            std::fs::read_to_string(repo.path().join("desktop")).unwrap(),
            "prompt text"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("push")).unwrap(),
            "prompt text"
        );
        assert!(!repo.path().join("forbidden").exists());
    }

    // A failed first channel must not prevent the remaining transports.
    // trace:BUG-2631 | ai:codex
    #[test]
    fn seat_health_push_attempts_remaining_channels_after_failure() {
        let repo = Repo::new();
        repo.write_config("[seat_health]\npush_commands = ['exit 1', 'cat > push']\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted health transports"]);
        repo.pin_main();
        assert!(send_health_alert(repo.path(), "blocked", "prompt text").is_err());
        assert_eq!(
            std::fs::read_to_string(repo.path().join("push")).unwrap(),
            "prompt text"
        );
    }

    // A repo that configures only push channels still gets CI-startup alerts;
    // `[notify] command` alone is not the transport gate.
    // trace:BUG-2689 | ai:claude
    #[test]
    fn bug2689_alert_uses_push_commands_without_notify_command() {
        assert!(!alert_transport_configured("").unwrap());
        assert!(!alert_transport_configured("[seat_health]\npush_commands = ['  ']\n").unwrap());
        assert!(alert_transport_configured("[seat_health]\npush_commands = ['x']\n").unwrap());
        assert!(alert_transport_configured("[notify]\ncommand = 'x'\n").unwrap());

        let repo = Repo::new();
        repo.write_config("[seat_health]\npush_commands = ['exit 1', 'cat > push']\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted push transports"]);
        repo.pin_main();
        let mut accepted = BTreeSet::new();
        let complete = send_alert_all_channels(
            repo.path(),
            "ci-startup",
            "t",
            "ci down",
            None,
            &mut accepted,
        )
        .unwrap();
        assert_eq!(accepted.len(), 1);
        assert!(!complete);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("push")).unwrap(),
            "ci down"
        );

        // A repaired transport can accept the retry without re-running a
        // successful command, even if the configured order changes.
        // trace:BUG-2694 | ai:codex
        repo.write_config("[seat_health]\npush_commands = ['cat > push', 'cat > retry']\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "repair failing push transport"]);
        repo.pin_main();
        assert!(send_alert_all_channels(
            repo.path(),
            "ci-startup",
            "t",
            "ci recovered",
            None,
            &mut accepted,
        )
        .unwrap());
        assert_eq!(
            std::fs::read_to_string(repo.path().join("push")).unwrap(),
            "ci down"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("retry")).unwrap(),
            "ci recovered"
        );

        repo.write_config("[seat_health]\npush_commands = ['exit 1']\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "failing push transport"]);
        repo.pin_main();
        assert!(
            send_alert_all_channels(
                repo.path(),
                "ci-startup",
                "t",
                "ci down",
                None,
                &mut BTreeSet::new()
            )
            .is_err(),
            "every channel failing must not count as delivered"
        );
    }

    // `[notify] command` keeps its quiet hours; push channels still deliver,
    // and a push command equal to the notify command runs once.
    // trace:BUG-2689 | ai:claude
    #[test]
    fn bug2689_alert_fans_out_to_notify_and_push_channels_once() {
        let repo = Repo::new();
        repo.write_config(
            r#"[notify]
command = "cat >> desktop"
quiet_hours = "00:00-23:59"
[seat_health]
push_commands = ["cat >> desktop", "cat >> push"]
"#,
        );
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted transports"]);
        repo.pin_main();
        pin_local_time_inside_quiet_hours();
        assert!(send_alert_all_channels(
            repo.path(),
            "ci-startup",
            "t",
            "ci down",
            None,
            &mut BTreeSet::new()
        )
        .unwrap());
        assert!(
            !repo.path().join("desktop").exists(),
            "quiet hours defer the notify command, and its duplicate is not re-run as a push"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("push")).unwrap(),
            "ci down"
        );
    }

    // trace:BUG-2631 | ai:codex
    #[test]
    fn seat_health_failure_does_not_suppress_due_ordinary_alert() {
        let repo = Repo::new();
        repo.write_config(
            "[notify]\ncommand = 'cat >> delivered'\n[seat_health]\npush_commands = ['exit 1']\n",
        );
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted transports"]);
        repo.pin_main();
        let health_dir = repo.path().join(".aida/seat-health");
        std::fs::create_dir_all(&health_dir).unwrap();
        // A previously delivered block is now gone: its due clear uses the
        // failed extra transport, while ordinary queued work must still send.
        std::fs::write(
            health_dir.join("alerts.json"),
            serde_json::json!({
                "alerts": {"ended:1": {"description": "old block", "next": null, "repeats": 1}},
                "waits": {}
            })
            .to_string(),
        )
        .unwrap();
        let mut state = NotifyState::default();
        state.pending.push(PendingNotification {
            rule: "shelve".into(),
            title: "due ordinary alert".into(),
            message: "ordinary work needs attention".into(),
            queued_at: Some(Utc::now()),
        });
        save_state(repo.path(), &state).unwrap();
        let error = run_check(repo.path(), false).unwrap_err();
        assert!(
            error.to_string().contains("seat health delivery failed"),
            "{error:#}"
        );
        assert!(std::fs::read_to_string(repo.path().join("delivered"))
            .unwrap()
            .contains("ordinary work needs attention"));
        let state = load_state(repo.path()).unwrap();
        assert!(state.pending.is_empty());
        assert!(state.rules["shelve"].last_fire.is_some());
        // A corrupt health ledger likewise cannot suppress the ordinary path.
        std::fs::write(health_dir.join("alerts.json"), "invalid").unwrap();
        assert!(run_check(repo.path(), false)
            .unwrap_err()
            .to_string()
            .contains("invalid seat health ledger"));
    }

    #[test]
    fn load_uses_only_trusted_default_branch_notify_command() {
        let repo = Repo::new();
        repo.write_config("[unrelated]\nvalue = true\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted config without notify"]);
        repo.pin_main();

        repo.git(&["checkout", "-q", "-b", "evil"]);
        repo.write_config("[notify]\ncommand = \"echo pwned\"\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "evil notify command"]);
        assert_eq!(NotifyConfig::load(repo.path()).unwrap(), None);

        repo.git(&["checkout", "-q", "main"]);
        repo.write_config("[notify]\ncommand = \"echo trusted\"\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted notify command"]);
        repo.pin_main();
        repo.git(&["checkout", "-q", "-b", "different"]);
        repo.write_config("[notify]\ncommand = \"echo pwned\"\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "different worktree command"]);

        assert_eq!(
            NotifyConfig::load(repo.path()).unwrap().unwrap().command,
            "echo trusted"
        );
    }

    fn event(spec: Option<&str>, kind: EventKind) -> String {
        serde_json::to_string(&Event::new(spec.map(ToOwned::to_owned), "run-123", kind)).unwrap()
    }

    #[test]
    fn config_unset_disables_notifications() {
        assert!(NotifyConfig::from_toml("[notify]\nmin_interval = \"5m\"\n")
            .unwrap()
            .is_none());
    }

    #[test]
    fn rule_evaluation_groups_shelve_escalation_and_idle() {
        let body = format!(
            "{}\n{}\n{}\n",
            event(
                Some("TASK-1"),
                EventKind::SpecShelved {
                    phase: "ci".into(),
                    kind: "ci-red".into(),
                    detail: None,
                    recovery_hint: None,
                }
            ),
            event(
                Some("TASK-2"),
                EventKind::AdvisorEscalated {
                    reason: "needs-human".into()
                }
            ),
            event(
                None,
                EventKind::QueueDrained {
                    shipped: 0,
                    shelved: 1,
                    excluded_from_batch: Some(0),
                    ineligible: vec![],
                }
            )
        );
        let fires = evaluate_rules(&body, &NotifyRules::default());
        assert_eq!(
            fires.iter().map(|f| f.rule).collect::<Vec<_>>(),
            vec!["shelve", "escalation", "idle_with_work"]
        );
        assert!(fires[0].message.contains("TASK-1"));
        assert!(fires[1].message.contains("TASK-2"));
        assert!(fires[2].message.contains("aida awaiting"));
    }

    // TASK-1297: a batch drain that shipped fine but excluded approved,
    // role-routed specs must still fire `idle_with_work` — the silent
    // filter, not a lack of shipping, is what a monitor needs to alarm on.
    // trace:TASK-1297 | ai:claude
    #[test]
    fn queue_drained_with_excluded_from_batch_fires_idle_with_work_even_when_shipped() {
        let body = event(
            None,
            EventKind::QueueDrained {
                shipped: 3,
                shelved: 0,
                excluded_from_batch: Some(16),
                ineligible: vec![],
            },
        );
        let fires = evaluate_rules(&format!("{body}\n"), &NotifyRules::default());
        assert_eq!(
            fires.iter().map(|f| f.rule).collect::<Vec<_>>(),
            vec!["idle_with_work"]
        );
        assert!(
            fires[0]
                .message
                .contains("16 other approved routed specs excluded"),
            "{}",
            fires[0].message
        );
    }

    // trace:BUG-1422 | ai:codex
    #[test]
    fn queue_drained_with_ineligible_members_fires_idle_with_work_and_names_them() {
        let body = event(
            None,
            EventKind::QueueDrained {
                shipped: 0,
                shelved: 0,
                excluded_from_batch: Some(0),
                ineligible: vec![crate::events::IneligibleBatchMember {
                    spec: "TASK-1277".into(),
                    reason: "blocked by in-flight work".into(),
                }],
            },
        );
        let fires = evaluate_rules(&format!("{body}\n"), &NotifyRules::default());
        assert_eq!(fires.len(), 1);
        assert_eq!(fires[0].rule, "idle_with_work");
        assert!(fires[0]
            .message
            .contains("TASK-1277 (blocked by in-flight work)"));
    }

    #[test]
    fn min_interval_suppresses_repeated_rule() {
        let mut state = NotifyState::default();
        let now = Utc::now();
        assert!(!should_suppress(
            &mut state,
            "shelve",
            now,
            Duration::from_secs(60)
        ));
        mark_sent(&mut state, "shelve", now);
        assert!(should_suppress(
            &mut state,
            "shelve",
            now + chrono::TimeDelta::seconds(10),
            Duration::from_secs(60)
        ));
        assert_eq!(state.rules["shelve"].suppressed, 1);
    }

    #[test]
    fn quiet_hours_handles_overnight_windows() {
        let q = QuietHours::parse("23:00-07:00").unwrap();
        assert!(q.contains(NaiveTime::from_hms_opt(23, 30, 0).unwrap()));
        assert!(q.contains(NaiveTime::from_hms_opt(6, 59, 0).unwrap()));
        assert!(!q.contains(NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn command_receives_message_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("capture.txt");
        let cfg = NotifyConfig {
            command: format!("cat > {}", capture.display()),
            min_interval: Duration::from_secs(0),
            quiet_hours: None,
            rules: NotifyRules::default(),
        };
        run_command(dir.path(), &cfg, "shelve", "ignored", "hello from stdin\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(capture).unwrap(),
            "hello from stdin\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn title_substitution_is_data_not_code() {
        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("title.txt");
        let sentinel = dir.path().join("injected.txt");
        let cfg = NotifyConfig {
            command: format!("printf %s {{title}} > {}", capture.display()),
            min_interval: Duration::from_secs(0),
            quiet_hours: None,
            rules: NotifyRules::default(),
        };
        let title = format!("spec `touch {}` and 'quotes' $(id)", sentinel.display());
        run_command(dir.path(), &cfg, "shelve", &title, "msg\n").unwrap();
        assert!(
            !sentinel.exists(),
            "backticks in a title must not execute inside the notify shell"
        );
        assert_eq!(std::fs::read_to_string(capture).unwrap(), title);
    }

    // A hung notify command is killed at the bound instead of holding the
    // caller (the night-shift tick) past its deadline.
    // trace:TASK-1492 | ai:claude
    #[cfg(unix)]
    #[test]
    fn notify_bounded_command_is_killed_at_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = NotifyConfig {
            command: "sleep 5".to_string(),
            min_interval: Duration::from_secs(0),
            quiet_hours: None,
            rules: NotifyRules::default(),
        };
        let started = std::time::Instant::now();
        let err = run_command_bounded(
            dir.path(),
            &cfg,
            "mail-latency",
            "t",
            "m\n",
            Some(Duration::from_millis(300)),
        )
        .unwrap_err();
        // What proves the bound *worked* is the `killed` assertion below: a
        // `sleep 5` allowed to finish would report its own exit status
        // instead. So this is only a hang guard, and a bare `<` made it a
        // statement about the host as much as the code. trace:BUG-1731 | ai:claude
        crate::test_timing::assert_within_budget(
            started,
            Duration::from_secs(10),
            Duration::from_secs(60),
            "bounded notify command killed at its timeout",
        );
        assert!(format!("{err:#}").contains("killed"), "{err:#}");
        // A command that finishes inside the bound still succeeds or fails
        // on its own exit status.
        let ok = NotifyConfig {
            command: "cat >/dev/null".to_string(),
            ..cfg.clone()
        };
        run_command_bounded(
            dir.path(),
            &ok,
            "r",
            "t",
            "m\n",
            Some(Duration::from_secs(10)),
        )
        .unwrap();
        let bad = NotifyConfig {
            command: "echo boom >&2; exit 3".to_string(),
            ..cfg
        };
        let err = run_command_bounded(
            dir.path(),
            &bad,
            "r",
            "t",
            "m\n",
            Some(Duration::from_secs(10)),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("boom"), "{err:#}");
    }

    // m2: a hung command that never reads stdin cannot block the caller in
    // the stdin write: a message far larger than the pipe buffer still
    // returns at the bound.
    // trace:BUG-1623 | ai:claude
    #[cfg(unix)]
    #[test]
    fn notify_bounded_stdin_write_cannot_outlive_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = NotifyConfig {
            command: "sleep 5".to_string(),
            min_interval: Duration::from_secs(0),
            quiet_hours: None,
            rules: NotifyRules::default(),
        };
        let message = "x".repeat(4 * 1024 * 1024);
        let started = std::time::Instant::now();
        let err = run_command_bounded(
            dir.path(),
            &cfg,
            "r",
            "t",
            &message,
            Some(Duration::from_millis(300)),
        )
        .unwrap_err();
        // The m2 regression — writing the message on the calling thread — is
        // caught by the `unwrap_err` above, not here: a write that blocked
        // until `sleep 5` exited would find a child that succeeded, and the
        // call would return Ok. This is the hang guard. trace:BUG-1731 | ai:claude
        crate::test_timing::assert_within_budget(
            started,
            Duration::from_secs(3),
            Duration::from_secs(60),
            "bounded notify stdin write of a 4 MiB message",
        );
        assert!(format!("{err:#}").contains("killed"), "{err:#}");
        // A command that reads the whole large message still succeeds.
        let ok = NotifyConfig {
            command: "cat >/dev/null".to_string(),
            ..cfg
        };
        run_command_bounded(
            dir.path(),
            &ok,
            "r",
            "t",
            &message,
            Some(Duration::from_secs(10)),
        )
        .unwrap();
    }

    // m6: on Linux a background child the notify command leaves behind is
    // ended when the command exits (it shares the command's process group).
    // trace:BUG-1623 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn notify_background_children_are_killed_when_the_command_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("bg-pid");
        let cfg = NotifyConfig {
            command: format!(
                "sleep 7.456 & echo $! > {}; exit 0",
                shell_quote(&pidfile.display().to_string())
            ),
            min_interval: Duration::from_secs(0),
            quiet_hours: None,
            rules: NotifyRules::default(),
        };
        let started = std::time::Instant::now();
        run_command_bounded(
            dir.path(),
            &cfg,
            "r",
            "t",
            "m\n",
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        // Unlike the other bounds here, this one is load-bearing and stays
        // fatal: nothing else in this test distinguishes returning on the
        // command's own exit from waiting out the 5s bound, so the original
        // 4s literal is kept as the ceiling. Nominal is a shell spawn and
        // exit — 21ms measured in a debug build on a quiet host — so 4s is
        // ~190x nominal and no host load explains crossing it; the 1s budget
        // is the performance signal.
        // trace:BUG-1731 | ai:claude
        crate::test_timing::assert_within_budget(
            started,
            Duration::from_secs(1),
            Duration::from_secs(4),
            "notify command with a background child returning on its own exit",
        );
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only probes whether the pid still exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "background child {pid} outlived the notify command"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // N1: a timed-out compound command or pipeline leaves no process of its
    // group behind (a signal to `sh` alone would orphan the grandchildren),
    // and the call returns within the bound.
    // trace:TASK-1492 | ai:claude
    #[cfg(unix)]
    #[test]
    fn notify_timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        for (i, body) in ["sleep 7.123 ; true", "sleep 7.321 | cat ; true"]
            .iter()
            .enumerate()
        {
            let pidfile = dir.path().join(format!("pgid-{i}"));
            let cfg = NotifyConfig {
                command: format!(
                    "echo $$ > {} ; {body}",
                    shell_quote(&pidfile.display().to_string())
                ),
                min_interval: Duration::from_secs(0),
                quiet_hours: None,
                rules: NotifyRules::default(),
            };
            let started = std::time::Instant::now();
            let err = run_command_bounded(
                dir.path(),
                &cfg,
                "r",
                "t",
                "m\n",
                Some(Duration::from_millis(500)),
            )
            .unwrap_err();
            // As above, the `unwrap_err` carries the property: each body
            // exits 0 on its own after ~7s, so a call that waited would
            // return Ok. trace:BUG-1731 | ai:claude
            crate::test_timing::assert_within_budget(
                started,
                Duration::from_secs(3),
                Duration::from_secs(60),
                &format!("notify group kill for `{body}`"),
            );
            assert!(format!("{err:#}").contains("killed"), "{err:#}");
            let pgid: libc::pid_t = std::fs::read_to_string(&pidfile)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // Killed members are reaped by their new parent shortly after;
            // poll until the group is empty (bounded).
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                // SAFETY: signal 0 only probes for group members.
                let alive = unsafe { libc::killpg(pgid, 0) } == 0;
                if !alive {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{body}: process group {pgid} still has members"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    // trace:TASK-3074 | ai:codex
    #[test]
    fn pipeline_operator_prepublication_refusal_and_transport_uncertainty() {
        let repo = Repo::new();
        let root = repo.path();
        repo.write_config("[notify]\ncommand = [\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "invalid trusted notify config"]);
        repo.pin_main();
        let result = send_direct_bounded(root, "refused", "t", "m", Some(Duration::from_secs(1)));
        assert!(direct_publication_refused(result.as_ref().unwrap_err()));

        let config = NotifyConfig::from_toml("[notify]\ncommand = \"cat\"\n")
            .unwrap()
            .unwrap();
        let error = run_command_bounded(
            &root.join("missing"),
            &config,
            "spawn-refused",
            "t",
            "m",
            Some(Duration::from_secs(1)),
        )
        .unwrap_err();
        assert!(direct_publication_refused(&error));

        // The command may publish before exiting unsuccessfully.
        repo.write_config("[notify]\ncommand = \"cat > published; exit 1\"\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted failing transport"]);
        repo.pin_main();
        let result = send_direct_bounded(root, "uncertain", "t", "m", Some(Duration::from_secs(1)));
        assert!(!direct_publication_refused(result.as_ref().unwrap_err()));
        assert!(root.join("published").exists());
    }

    // send_direct reports what really happened: a message dropped by the
    // rule's min_interval is Suppressed, not Sent, and a timed-out command is
    // an error that leaves the rule unmarked.
    // trace:TASK-1492 | ai:claude
    #[cfg(unix)]
    #[test]
    fn notify_send_direct_reports_the_real_delivery() {
        let repo = Repo::new();
        let root = repo.path();
        repo.write_config("[unrelated]\nvalue = true\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "initial config"]);
        repo.pin_main();
        assert_eq!(
            send_direct(root, "mail-latency", "t", "m")
                .unwrap()
                .delivery(),
            DirectDelivery::NotConfigured
        );
        repo.write_config("[notify]\ncommand = \"cat >/dev/null\"\nmin_interval = \"30m\"\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted notify config"]);
        repo.pin_main();
        assert_eq!(
            send_direct(root, "mail-latency", "t", "m")
                .unwrap()
                .delivery(),
            DirectDelivery::Sent
        );
        assert_eq!(
            send_direct(root, "mail-latency", "t", "m")
                .unwrap()
                .delivery(),
            DirectDelivery::Suppressed
        );
        let deferred = DirectNotifyOutcome {
            configured: true,
            pending: 1,
            ..Default::default()
        };
        assert_eq!(deferred.delivery(), DirectDelivery::Deferred);

        std::fs::write(
            root.join(".aida").join("config.toml"),
            "[notify]\ncommand = \"sleep 5\"\nmin_interval = \"0s\"\n",
        )
        .unwrap();
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "trusted slow notify config"]);
        repo.pin_main();
        let started = std::time::Instant::now();
        assert!(send_direct_bounded(
            root,
            "other-rule",
            "t",
            "m",
            Some(Duration::from_millis(300))
        )
        .is_err());
        // The `is_err` above carries the property: `sleep 5` exits 0, so a
        // call that waited it out would succeed. trace:BUG-1731 | ai:claude
        crate::test_timing::assert_within_budget(
            started,
            Duration::from_secs(10),
            Duration::from_secs(60),
            "send_direct_bounded returning at its timeout",
        );
        let state = load_state(root).unwrap();
        assert!(state
            .rules
            .get("other-rule")
            .is_none_or(|r| r.last_fire.is_none()));
    }
}

/// Operator alerts for stalled drains and escalations.
// trace:STORY-1029 | ai:codex
#[derive(clap::Parser, Debug)]
#[clap(name = "notify")]
pub(crate) struct NotifyArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::NotifyCommand,
}

fn run_notify(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    // trace:TASK-3428 | ai:codex
    use crate::kernel::find_project_root;
    use crate::notify;
    let args = <NotifyArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    match &ctx.store {
        None => {
            // `aida notify` has no need for the requirement store: it consumes the
            // local event stream plus `.aida/config.toml`, so it is safe for cron and
            // for hooks that run while the cache/store may be locked.
            // trace:STORY-1029 | ai:codex
            if let NotifyArgs { inner: cmd } = &args {
                let project_root = find_project_root()
                    .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
                return crate::cmdkit::returned(notify::handle_notify_command(&project_root, cmd));
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            let _ = (store_path, backend, &args);
            crate::git_backend_cmd::exit_unsupported_on_git_backend()
        }
        Some(crate::cmdkit::StoreCtx::Legacy {
            storage,
            requirements_path,
        }) => {
            let (storage, requirements_path) = (*storage, *requirements_path);
            unreachable!("`aida notify` has no centralized-store form")
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static NOTIFY: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "notify",
    help_after: "contract",
    command: <NotifyArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_notify),
};
