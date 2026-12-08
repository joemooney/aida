// trace:TASK-HOME-2146 | ai:codex
use crate::agent_registry::{self, AgentRegistryEntry, MailWake};
use crate::mail_wake::{arm_pending, manual_arm_commands, Armed};
use crate::mailbox_wake_run::{confirm_service, row_thread};
use aida_core::mailbox::{Intent, Message, Recipient, SenderSource};
use aida_core::proc_identity::{observe, ProcIdentity, Verdict};
use anyhow::Result;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

const POLL: u64 = 3;
const NOTICE_SECS: u64 = 120;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_EVENTS: std::cell::RefCell<Option<Sender<(u32, bool)>>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(crate) fn start(root: &Path, kind: &str, pid: u32, started: Instant) -> Option<Sender<()>> {
    let process = ProcIdentity::capture(pid).ok()?;
    let id = agent_registry::agent_id(kind, pid);
    let root = root.to_owned();
    let (stop, stopped) = mpsc::channel();
    #[cfg(test)]
    let events = TEST_EVENTS.with(|slot| slot.borrow().clone());
    std::thread::Builder::new()
        .spawn(move || {
            let read = || read_row(&root, &id, &process);
            let stopping = || {
                stopped.try_recv() != Err(TryRecvError::Empty)
                    || matches!(observe(&process, true), Verdict::Dead(_))
            };
            let mut watch = Watch::default();
            let mut retry_activation = false;
            let interval = Duration::from_secs(POLL);
            #[cfg(test)]
            let interval = if let Some(events) = &events {
                let _ = events.send((pid, true));
                Duration::from_millis(10)
            } else {
                interval
            };
            let deadline = started + Duration::from_secs(NOTICE_SECS);
            let pause = || {
                deadline
                    .checked_duration_since(Instant::now())
                    .map_or(interval, |left| left.min(interval))
            };
            while watch.poll(
                &root,
                || started.elapsed().as_secs(),
                &stopping,
                &read,
                |row, heartbeat| match confirm_service(&root, heartbeat, &mut retry_activation) {
                    Ok(result) if heartbeat() => arm_pending(&root, row, |_| result),
                    Ok(_) => None,
                    Err(why) => Some(Armed {
                        state: MailWake::Pending,
                        warning: Some(format!("{why:#}")),
                        recorded: false,
                    }),
                },
                |body| write_log(&root, body),
                |msg| aida_core::mailbox::write_local_message_quiet(&root, msg).map_err(Into::into),
            ) && stopped.recv_timeout(pause()) == Err(RecvTimeoutError::Timeout)
            {}
            #[cfg(test)]
            if let Some(events) = events {
                let _ = events.send((pid, false));
            }
        })
        .ok()?;
    Some(stop)
}

fn read_row(root: &Path, id: &str, process: &ProcIdentity) -> Option<AgentRegistryEntry> {
    let path = agent_registry::registry_path(root, id);
    let text = aida_core::mailbox_identity::read_bounded_regular(&path)?;
    let row: AgentRegistryEntry = toml::from_str(&text).ok()?;
    (row.id == id
        && agent_registry::agent_id(&row.agent_type, row.pid) == id
        && row.process_identity().as_ref() == Some(process))
    .then_some(row)
}

#[derive(Default)]
struct Watch {
    saw_row: bool,
    pending: Option<Notice>,
    failure: Option<Notice>,
    retry_at: u64,
    delay: u64,
    reason: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Stop,
    Wait,
    Pending { notice: bool, arm: bool },
    DeliverPending,
    ReportFailure,
}

impl Watch {
    fn decide(&self, row: Option<&AgentRegistryEntry>, secs: u64) -> Action {
        match row.map(|row| (row, row.mail_wake)) {
            Some((row, _)) if row.ended_at.is_some() => Action::Stop,
            Some((row, Some(MailWake::Pending))) => Action::Pending {
                notice: secs >= NOTICE_SECS
                    && self.pending.as_ref().is_none_or(Notice::outstanding),
                arm: secs >= self.retry_at && row_thread(row).is_some(),
            },
            Some((_, Some(MailWake::Armed)))
                if self.pending.as_ref().is_some_and(Notice::outstanding) =>
            {
                Action::DeliverPending
            }
            Some((_, Some(MailWake::Failed))) | None
                if self.failure.as_ref().is_some_and(Notice::outstanding) =>
            {
                Action::ReportFailure
            }
            Some((_, None)) | None => Action::Wait,
            _ => Action::Stop,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        root: &Path,
        secs: impl Fn() -> u64,
        stopping: &impl Fn() -> bool,
        read: &impl Fn() -> Option<AgentRegistryEntry>,
        arm: impl FnOnce(&AgentRegistryEntry, &mut dyn FnMut() -> bool) -> Option<Armed>,
        log: impl Fn(&str) -> Result<()>,
        mail: impl Fn(&Message) -> Result<()>,
    ) -> bool {
        if stopping() {
            return false;
        }
        // trace:TASK-HOME-2146 | ai:codex
        let live_failure = |row: &AgentRegistryEntry| {
            row.mail_wake == Some(MailWake::Failed) && row.ended_at.is_none()
        };
        let mut row = read();
        let first_failed = row
            .as_ref()
            .is_some_and(|row| !self.saw_row && live_failure(row) && row_thread(row).is_some());
        self.saw_row |= row.is_some();
        if let Some(row) = row.as_mut().filter(|_| first_failed) {
            row.mail_wake = Some(MailWake::Pending);
        }
        let mut action = self.decide(row.as_ref(), secs());
        if let (Action::Pending { arm: ready, .. }, Some(row)) = (&action, row.as_ref()) {
            let handle = row.name.as_deref().unwrap_or(&row.id);
            let mut was_pending = !first_failed;
            // Service waits pump the notice clock before an outcome can change the row.
            let mut heartbeat = || {
                if stopping() {
                    return false;
                }
                let current = read();
                let action = self.decide(current.as_ref(), secs());
                was_pending =
                    matches!(action, Action::Pending { .. }) || (current.is_none() && was_pending);
                if *ready && current.as_ref().is_some_and(live_failure) {
                    return true;
                }
                if !matches!(action, Action::Wait | Action::Pending { .. }) {
                    return false;
                }
                if let (Action::Pending { notice: true, .. }, Some(current)) = (action, current) {
                    self.pending
                        .get_or_insert_with(|| pending_notice(root, handle, &current, &self.reason))
                        .deliver(stopping, &log, &mail);
                }
                true
            };
            if !heartbeat() {
                return self.decide(read().as_ref(), secs()) == Action::DeliverPending
                    && !stopping();
            }
            if *ready {
                let outcome = arm(row, &mut heartbeat);
                let now = secs();
                if first_failed || stopping() {
                    return false;
                }
                let current = read();
                // The registry transition can wait on its lock after the final heartbeat.
                let failed_here = outcome
                    .as_ref()
                    .filter(|r| r.recorded && r.state == MailWake::Failed);
                let live = current.as_ref().is_some_and(|row| {
                    row.ended_at.is_none()
                        && (matches!(row.mail_wake, Some(MailWake::Pending | MailWake::Armed))
                            || failed_here.is_some() && live_failure(row))
                });
                if was_pending && live && now >= NOTICE_SECS && self.pending.is_none() {
                    self.pending
                        .insert(pending_notice(root, handle, row, &self.reason))
                        .deliver(stopping, &log, &mail);
                }
                if let Some(result) = failed_here {
                    let body = if row.name.is_some() {
                        result
                            .warning
                            .clone()
                            .unwrap_or_else(|| "arming failed".into())
                    } else {
                        let commands = manual_arm_commands(root, handle);
                        format!("Mail wake failed for {handle}. To arm it by hand, run: {commands}")
                    };
                    self.failure.get_or_insert_with(|| Notice::new(row, body));
                } else {
                    self.delay = (self.delay * 2).clamp(POLL, 60);
                    self.retry_at = now + self.delay;
                    if let Some(reason) = outcome.and_then(|result| result.warning) {
                        self.reason = reason;
                    }
                }
                action = self.decide(current.as_ref(), now);
            }
        } else if action != Action::Stop {
            if let Some(notice) = &mut self.pending {
                notice.deliver(stopping, &log, &mail);
                if action == Action::DeliverPending {
                    return notice.outstanding() && !stopping();
                }
            }
        }
        if action == Action::ReportFailure {
            let failure = self.failure.as_mut().expect("outstanding failure notice");
            failure.deliver(stopping, &log, &mail);
            return failure.outstanding() && !stopping();
        }
        action != Action::Stop && !stopping()
    }
}

fn pending_notice(root: &Path, handle: &str, row: &AgentRegistryEntry, reason: &str) -> Notice {
    let detail = (!reason.is_empty())
        .then(|| format!(" Last attempt: {reason}."))
        .unwrap_or_default();
    Notice::new(row, format!(
        "Mail wake for {handle} is still pending after two minutes.{detail} To arm it by hand, run: {}",
        manual_arm_commands(root, handle)
    ))
}

struct Notice {
    body: String,
    logged: bool,
    message: Option<Message>,
}

impl Notice {
    fn new(row: &AgentRegistryEntry, body: String) -> Self {
        let message = row.role.as_deref().map(|role| {
            let id = uuid::Uuid::now_v7().to_string();
            Message {
                id: id.clone(),
                thread_id: id,
                from: "agent-launcher".into(),
                to: Recipient::Agent(aida_core::team::canonical_role(role)),
                timestamp: chrono::Utc::now().timestamp_millis(),
                body: body.clone(),
                subject: Some("Mail wake".into()),
                in_reply_to: None,
                urgent: false,
                intent: Intent::Fyi,
                retracted: false,
                deleted: false,
                archived: false,
                from_source: SenderSource::Explicit,
                from_role: None,
                from_seat: None,
                relayed_from: None,
            }
        });
        Self {
            body,
            logged: false,
            message,
        }
    }

    fn outstanding(&self) -> bool {
        !self.logged || self.message.is_some()
    }

    fn deliver(
        &mut self,
        stopping: &impl Fn() -> bool,
        log: &impl Fn(&str) -> Result<()>,
        mail: &impl Fn(&Message) -> Result<()>,
    ) {
        if !self.logged && !stopping() {
            self.logged = log(&self.body).is_ok();
        }
        if self
            .message
            .as_ref()
            .is_some_and(|message| !stopping() && mail(message).is_ok())
        {
            self.message = None;
        }
    }
}

fn write_log(root: &Path, body: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".aida/mail-wake-launch.log"))?;
    let metadata = log.metadata()?;
    let regular = metadata.is_file() && metadata.nlink() == 1;
    anyhow::ensure!(regular, "unsafe launcher log");
    log.write_all(format!("{} {:?}\n", chrono::Utc::now(), body).as_bytes())?;
    Ok(())
}

#[cfg(test)]
#[path = "mail_wake_watch_tests.rs"]
pub(crate) mod tests;
