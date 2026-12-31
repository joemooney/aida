// trace:STORY-4656 | ai:codex
use crate::mailbox_root::{mailbox_mutation_allowed, mailbox_policy, MailboxResolveFailure};
use crate::mailbox_view::addressable_for;
use crate::resolve_mailbox_thread;
use aida_core::mailbox::{self, Message};
use aida_core::mailbox_lifecycle::action::ActionReceipt;
use aida_core::mailbox_logical::ResolvedAudience;
use anyhow::{anyhow, Error};
use std::{fmt, path::Path};

/// Who the caller is, is asked at each look and never kept: while somebody
/// types a body, a session can become ambiguous and lose its private mail.
pub struct MailPlace<'a> {
    pub project_root: &'a Path,
    pub store_root: &'a Path,
    pub audience: fn(&Path) -> ResolvedAudience,
    pub archive_hint: fn(&Path, &str) -> Option<Note>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RefusalKind {
    NotFound,
    Ambiguous,
    NotAllowed,
    Invalid,
    Failed,
}
use RefusalKind::*;

pub type Note = String;

#[derive(Debug)]
pub struct Refusal {
    pub kind: RefusalKind,
    pub reason: String,
    pub notes: Vec<Note>,
    pub cause: Error,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.cause, f)
    }
}

impl std::error::Error for Refusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if self.cause.is::<MailboxResolveFailure>() {
            return Some(self.cause.root_cause());
        }
        self.cause.source()
    }
}

impl RefusalKind {
    fn refuse(self, cause: Error) -> Refusal {
        Refusal {
            kind: self,
            reason: cause.to_string(),
            notes: vec![],
            cause,
        }
    }
}

impl MailPlace<'_> {
    fn book(&self) -> crate::mailbox_view::Addressable {
        let audience = (self.audience)(self.project_root);
        addressable_for(self.project_root, self.store_root, &audience)
    }

    fn missing(&self, id: &str, error: Error, hint: bool) -> Refusal {
        use MailboxResolveFailure::AmbiguousPrefix;
        if let Some(AmbiguousPrefix { .. }) = error.downcast_ref() {
            return Ambiguous.refuse(error);
        }
        let mut refusal = NotFound.refuse(error);
        if hint {
            let note = (self.archive_hint)(self.project_root, id);
            refusal.notes.extend(note);
        }
        refusal
    }
}

pub struct ReadMessage<'a>(pub &'a str);
pub struct ReadThread<'a>(pub &'a str);
pub struct ReadMail {
    pub message: Message,
    pub action: anyhow::Result<Option<ActionReceipt>>,
}
pub struct MailThread {
    pub id: String,
    pub messages: Vec<Message>,
}

pub fn read(at: &MailPlace, req: &ReadMessage) -> Result<ReadMail, Refusal> {
    let book = at.book();
    let msg = book
        .resolve(req.0)
        .map_err(|e| at.missing(req.0, e, true))?;
    let action = crate::mailbox_action::inspect(at.project_root, at.store_root, msg);
    let message = msg.clone();
    Ok(ReadMail { message, action })
}

pub fn thread(at: &MailPlace, req: &ReadThread) -> Result<MailThread, Refusal> {
    let book = at.book();
    let all = book.messages();
    let id = resolve_mailbox_thread(all, req.0, false).map_err(|e| at.missing(req.0, e, true))?;
    let messages = mailbox::thread(&id, all);
    if messages.is_empty() {
        return Err(Invalid.refuse(anyhow!("thread {id} exists but has no visible messages")));
    }
    let messages = messages.into_iter().cloned().collect();
    Ok(MailThread { id, messages })
}

pub struct Mutation<'a> {
    pub message: &'a str,
    pub actor: fn() -> String,
    pub operator: fn() -> String,
}
pub struct RetractMail<'a>(pub Mutation<'a>);
pub struct DeleteMail<'a>(pub Mutation<'a>);
pub struct Retracted(pub String);
pub struct Deleted(pub String);

pub fn retract(at: &MailPlace, req: &RetractMail) -> Result<Retracted, Refusal> {
    mark(at, &req.0, true).map(Retracted)
}

pub fn delete(at: &MailPlace, req: &DeleteMail) -> Result<Deleted, Refusal> {
    mark(at, &req.0, false).map(Deleted)
}

fn mark(at: &MailPlace, req: &Mutation, retracted: bool) -> Result<String, Refusal> {
    let policy = mailbox_policy(at.project_root);
    let (verb, allowed) = if retracted {
        ("retract", policy.allow_retract)
    } else {
        ("delete", policy.allow_delete)
    };
    if !allowed {
        return Err(NotAllowed.refuse(anyhow!(
            "mailbox {verb} is disabled by [mailbox] allow_{verb} = false"
        )));
    }
    let book = at.book();
    let id = req.message;
    let msg = book.resolve(id).map_err(|e| at.missing(id, e, false))?;
    if retracted && msg.deleted {
        return Err(Invalid.refuse(anyhow!("message {} is deleted", req.message)));
    }
    if !mailbox_mutation_allowed(msg, &(req.actor)(), &(req.operator)()) {
        return Err(NotAllowed.refuse(anyhow!(
            "only the sender or operator may modify this mailbox message"
        )));
    }
    book.ensure_writable_here(msg, verb)
        .map_err(|e| NotAllowed.refuse(e))?;
    let mut marker = msg.clone();
    marker.retracted = retracted;
    marker.deleted = !retracted;
    marker.body.clear();
    crate::mailbox_store::write_message_marker(at.project_root, &marker)
        .map_err(|e| Failed.refuse(e))?;
    Ok(marker.id)
}

// trace:STORY-4656 | ai:codex
use crate::mailbox_resolver::{delivery_sidecar, RecipientDirectory, ResolvedRecipient};
use crate::mailbox_store;
use mailbox::{Intent, Recipient, SenderSource};

pub enum Target<'a> {
    Named(&'a str),
    Broadcast,
}

pub struct Sender {
    pub name: String,
    pub source: SenderSource,
    pub role: Option<String>,
    pub seat: Option<String>,
}

/// The sender's verified session and vendor.
pub type Provenance = (Option<String>, Option<String>);

pub struct Words {
    pub missing_target: &'static str,
    pub bad_reply: fn(&str) -> String,
    pub bad_intent: fn(&str) -> String,
    pub second_person: &'static str,
    pub queue_hint: bool,
}

// The caller can drain pending notices before prompting. A ready body leaves them intact.
pub type Body<'a> = Box<dyn FnOnce(&mut Vec<Note>) -> anyhow::Result<String> + 'a>;

pub struct SendMail<'a> {
    pub target: Option<Target<'a>>,
    pub subject: Option<String>,
    pub thread: Option<&'a str>,
    pub allow_new_thread: bool,
    pub in_reply_to: Option<&'a str>,
    pub urgent: bool,
    pub intent: &'a str,
    pub relayed_from: Option<&'a str>,
    pub allow_second_person: bool,
    pub queue_for_role: bool,
    pub lane: bool,
    pub explicit_report_to: bool,
    pub sender: Box<dyn FnOnce() -> Sender + 'a>,
    // Asked after the body: while somebody types, a session can become ambiguous.
    pub provenance: fn(&Path) -> Provenance,
    pub words: Words,
    pub body: Body<'a>,
    pub reply_recipient: fn(
        &RecipientDirectory,
        &Message,
        bool,
        &mut Vec<Note>,
    ) -> anyhow::Result<(String, ResolvedRecipient)>,
    pub received: fn(&Path, &Recipient),
}

#[derive(Debug)]
pub struct Sent {
    pub id: String,
    pub thread: String,
    pub intent: Intent,
    pub urgent: bool,
    pub notes: Vec<Note>,
    pub to: Recipient,
}

pub fn send(at: &MailPlace, req: SendMail) -> Result<Sent, Refusal> {
    let mut notes = Vec::new();
    send_with_notes(at, req, &mut notes).map_err(|mut refusal| {
        refusal.notes = notes;
        refusal
    })
}

fn send_with_notes(at: &MailPlace, req: SendMail, notes: &mut Vec<Note>) -> Result<Sent, Refusal> {
    let root = at.project_root;
    let failed = |e| Failed.refuse(e);
    let denied = |e| NotAllowed.refuse(e);
    let reply = |book: &crate::mailbox_view::Addressable, query: &str| {
        book.resolve_id(query)
            .cloned()
            .map_err(|e| at.missing(query, e.context((req.words.bad_reply)(query)), false))
    };
    let mut fallback = None;
    let mut personal = None;
    let mut directory = || {
        let mut result = RecipientDirectory::load_for_send(root, at.store_root);
        if let Ok(d) = &mut result {
            d.command_hints = req.words.queue_hint;
            notes.extend_from_slice(d.warnings());
        }
        result
    };
    let resolution = match req.target {
        Some(Target::Broadcast) => None,
        // trace:TASK-3978 | ai:codex
        Some(Target::Named(seat))
            if req.lane
                && req.explicit_report_to
                && req.in_reply_to.is_none()
                && seat.starts_with("seat:") =>
        {
            Some(
                directory()
                    .and_then(|d| d.resolve_report_seat(seat))
                    .unwrap_or_else(|error| {
                        fallback = Some((seat, error));
                        RecipientDirectory::queued_for_seat(seat)
                    }),
            )
        }
        Some(Target::Named(name)) => {
            let d = directory().map_err(failed)?;
            let resolved = d.resolve_send(name, req.queue_for_role).map_err(denied)?;
            if req.lane {
                personal = crate::mailbox_resolver::lane_person(name);
            }
            Some(resolved)
        }
        None => {
            // Check before loading the directory can reconcile relay runs.
            // trace:STORY-4656 | ai:codex
            let query = req
                .in_reply_to
                .ok_or_else(|| Invalid.refuse(anyhow!(req.words.missing_target)))?;
            let d = directory().map_err(failed)?;
            let parent = reply(&at.book(), query)?;
            let (name, resolved) =
                (req.reply_recipient)(&d, &parent, req.queue_for_role, notes).map_err(denied)?;
            notes.push(format!("replying to {name}"));
            Some(resolved)
        }
    };
    if let Some(note) = resolution.as_ref().and_then(|r| r.reader_notice.as_ref()) {
        notes.push(note.clone());
    }
    let intent = Intent::parse(req.intent)
        .ok_or_else(|| Invalid.refuse(anyhow!((req.words.bad_intent)(req.intent))))?;
    let sender = (req.sender)();
    let id = uuid::Uuid::new_v4().to_string();
    let now = || chrono::Utc::now().timestamp_millis();
    // Personal lane alerts ignore relays matching the catalog name. trace:TASK-4015 | ai:claude
    let (to, deliveries, warnings) = match (personal, resolution) {
        (Some(person), _) => (Recipient::Agent(person), None, vec![]),
        (_, Some(r)) => {
            let (sidecar, warnings) =
                delivery_sidecar(&r, &id, now(), req.words.queue_hint).map_err(denied)?;
            (Recipient::Agent(r.address), sidecar, warnings)
        }
        _ => (Recipient::Broadcast, None, vec![]),
    };
    let body = (req.body)(notes).map_err(failed)?;
    // Recheck even with an explicit thread. trace:BUG-557 trace:BUG-1297 | ai:codex
    let book = (req.thread.is_some() || req.in_reply_to.is_some()).then(|| at.book());
    let parent = req
        .in_reply_to
        .zip(book.as_ref())
        .map(|(q, book)| reply(book, q))
        .transpose()?;
    let merged = book.as_ref().map_or(&[][..], |b| b.messages());
    // trace:BUG-1534 | ai:claude
    if !req.allow_second_person && !mailbox::second_person_terms(&body).is_empty() {
        // Use the full history for detection and the caller's view for disclosure.
        // trace:STORY-4656 | ai:codex
        let local = mailbox_store::read_local_messages(root).map_err(failed)?;
        let canonical = mailbox_store::read_canonical_messages(at.store_root).unwrap_or_default();
        let recent = mailbox::merge_dedup(&local, &canonical);
        let visible = |m: &Message| at.book().messages().contains(m);
        if let Some(reason) = mailbox::second_person_refusal_with_visibility(
            &recent,
            &sender.name,
            &to,
            &body,
            now(),
            visible,
        ) {
            return Err(denied(anyhow!("send refused: {reason}.\n  Name the seat whose claim it is (\"claude-reviewer-1's tally\", not \"your tally\"), \
                or write one body per recipient.\n  {}", req.words.second_person)));
        }
    }
    let thread = match req.thread {
        Some(t) => resolve_mailbox_thread(merged, t, req.allow_new_thread).map_err(|e| {
            if e.is::<MailboxResolveFailure>() {
                at.missing(t, e, false)
            } else {
                NotFound.refuse(e.context("thread not found"))
            }
        })?,
        None => parent
            .as_ref()
            .map_or_else(|| id.clone(), |m| m.thread_id.clone()),
    };
    let (from_session, from_vendor) = (req.provenance)(root);
    let msg = Message {
        id: id.clone(),
        thread_id: thread.clone(),
        from: sender.name,
        to,
        timestamp: now(),
        in_reply_to: parent.map(|m| m.id),
        body,
        subject: req.subject,
        urgent: req.urgent,
        intent,
        retracted: false,
        deleted: false,
        archived: false,
        from_source: sender.source,
        from_role: sender.role,
        from_seat: sender.seat,
        from_session,
        from_vendor,
        relayed_from: req
            .relayed_from
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string),
    };
    mailbox_store::write_message_with_deliveries(root, &msg, deliveries.as_ref())
        .map_err(failed)?;
    if let Some((seat, error)) = fallback {
        notes.push(format!(
            "Lane no-work alert queued for {seat}; nobody may read it: {error:#}"
        ));
    }
    notes.extend(warnings);
    (req.received)(root, &msg.to);
    Ok(Sent {
        id,
        thread,
        intent,
        urgent: req.urgent,
        notes: std::mem::take(notes),
        to: msg.to,
    })
}

#[cfg(test)]
#[path = "tests/story_4656_s4.rs"]
mod send_tests;

#[cfg(test)]
#[path = "tests/story_4656_s3.rs"]
mod tests;
