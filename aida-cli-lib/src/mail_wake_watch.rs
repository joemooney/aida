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

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_EVENTS: std::cell::RefCell<Option<Sender<(u32, bool)>>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(crate) struct StopWatch {
    _disconnect_on_drop: Sender<()>,
}

pub(crate) fn start(
    root: &Path,
    kind: &str,
    pid: u32,
    handle: &str,
    started: Instant,
    background: bool,
    wake: Option<MailWake>,
) -> Option<StopWatch> {
    if background || wake != Some(MailWake::Pending) {
        return None;
    }
    let process = ProcIdentity::capture(pid).ok()?;
    let id = agent_registry::agent_id(kind, pid);
    let (root, handle) = (root.to_owned(), handle.to_owned());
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
            let interval = Duration::from_secs(POLL);
            #[cfg(test)]
            let interval = if let Some(events) = &events {
                let _ = events.send((pid, true));
                Duration::from_millis(10)
            } else {
                interval
            };
            while stopped.recv_timeout(interval) == Err(RecvTimeoutError::Timeout)
                && watch.poll(
                    &root,
                    &handle,
                    || started.elapsed().as_secs(),
                    &stopping,
                    &read,
                    |row| arm_pending(&root, row, confirm_service),
                    |body| write_log(&root, body),
                    |msg| {
                        aida_core::mailbox::write_local_message_quiet(&root, msg)
                            .map_err(Into::into)
                    },
                )
            {}
            #[cfg(test)]
            if let Some(events) = events {
                let _ = events.send((pid, false));
            }
        })
        .ok()?;
    Some(StopWatch {
        _disconnect_on_drop: stop,
    })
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
    pending: Option<Notice>,
    failure: Option<Notice>,
    retry: Retry,
}

#[derive(Default)]
struct Retry {
    at: u64,
    delay: u64,
    reason: String,
}

enum Observation<'a> {
    Row(Option<&'a AgentRegistryEntry>),
    Attempt(Option<Armed>),
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Stop,
    Wait,
    Pending {
        notice: bool,
        arm: bool,
    },
    ReportFailure,
    RememberFailure(String),
    BackOff {
        at: u64,
        delay: u64,
        reason: Option<String>,
    },
}

impl Watch {
    fn decide(&self, observation: Observation<'_>, secs: u64) -> Action {
        let row = match observation {
            Observation::Row(row) => row,
            Observation::Attempt(Some(Armed {
                state: MailWake::Failed,
                recorded: true,
                warning,
            })) => {
                return Action::RememberFailure(warning.unwrap_or_else(|| "arming failed".into()))
            }
            Observation::Attempt(outcome) => {
                let delay = (self.retry.delay * 2).clamp(POLL, 60);
                return Action::BackOff {
                    at: secs + delay,
                    delay,
                    reason: outcome.and_then(|result| result.warning),
                };
            }
        };
        let Some(row) = row else {
            return if self.failure.as_ref().is_some_and(Notice::outstanding) {
                Action::ReportFailure
            } else {
                Action::Wait
            };
        };
        match row.mail_wake {
            _ if row.ended_at.is_some() => Action::Stop,
            Some(MailWake::Pending) => Action::Pending {
                notice: secs >= 120 && self.pending.as_ref().is_none_or(Notice::outstanding),
                arm: secs >= self.retry.at && row_thread(row).is_some(),
            },
            Some(MailWake::Failed) if self.failure.as_ref().is_some_and(Notice::outstanding) => {
                Action::ReportFailure
            }
            None => Action::Wait,
            _ => Action::Stop,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        root: &Path,
        handle: &str,
        secs: impl Fn() -> u64,
        stopping: &impl Fn() -> bool,
        read: &impl Fn() -> Option<AgentRegistryEntry>,
        arm: impl FnOnce(&AgentRegistryEntry) -> Option<Armed>,
        log: impl Fn(&str) -> Result<()>,
        mail: impl Fn(&Message) -> Result<()>,
    ) -> bool {
        if stopping() {
            return false;
        }
        let row = read();
        let mut action = self.decide(Observation::Row(row.as_ref()), secs());
        if let (Action::Pending { notice, arm: ready }, Some(row)) = (&action, row.as_ref()) {
            let handle = row.name.as_deref().unwrap_or(handle);
            if *notice && !stopping() {
                self.pending
                    .get_or_insert_with(|| pending_notice(root, handle, row, &self.retry.reason))
                    .deliver(stopping, &log, &mail);
            }
            if *ready && !stopping() {
                let outcome = arm(row);
                if stopping() {
                    return false;
                }
                match self.decide(Observation::Attempt(outcome), secs()) {
                    Action::RememberFailure(warning) => {
                        let body = if row.name.is_some() {
                            warning
                        } else {
                            format!("Mail wake failed for {handle}: {warning}. To arm it by hand, run: {}", manual_arm_commands(root, handle))
                        };
                        self.failure.get_or_insert_with(|| Notice::new(row, body));
                    }
                    Action::BackOff { at, delay, reason } => {
                        self.retry.at = at;
                        self.retry.delay = delay;
                        if let Some(reason) = reason {
                            self.retry.reason = reason;
                        }
                    }
                    _ => unreachable!("attempt decisions only record outcomes"),
                }
                action = self.decide(Observation::Row(read().as_ref()), secs());
            }
        } else if matches!(action, Action::Wait | Action::ReportFailure) {
            if let Some(notice) = &mut self.pending {
                notice.deliver(stopping, &log, &mail);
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
    let detail = if reason.is_empty() {
        String::new()
    } else {
        format!(" Last attempt: {reason}.")
    };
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
        if let Some(message) = &self.message {
            if !stopping() && mail(message).is_ok() {
                self.message = None;
            }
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
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "unsafe launcher log"
    );
    log.write_all(format!("{} {:?}\n", chrono::Utc::now(), body).as_bytes())?;
    Ok(())
}

#[cfg(test)]
#[path = "mail_wake_watch_tests.rs"]
pub(crate) mod tests;
