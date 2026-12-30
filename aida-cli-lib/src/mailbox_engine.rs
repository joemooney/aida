// trace:STORY-4656 | ai:codex
use crate::mailbox_root::{mailbox_mutation_allowed, mailbox_policy, MailboxResolveFailure};
use crate::mailbox_view::addressable_for;
use crate::resolve_mailbox_thread;
use aida_core::mailbox::{self, Message};
use aida_core::mailbox_lifecycle::action::ActionReceipt;
use aida_core::mailbox_logical::ResolvedAudience;
use anyhow::{anyhow, Error};
use std::{fmt, path::Path};

pub struct MailPlace<'a> {
    pub project_root: &'a Path,
    pub store_root: &'a Path,
    pub audience: ResolvedAudience,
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
        addressable_for(self.project_root, self.store_root, &self.audience)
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
    pub actor: String,
    pub operator: String,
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
    if !mailbox_mutation_allowed(msg, &req.actor, &req.operator) {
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

#[cfg(test)]
#[path = "tests/story_4656_s3.rs"]
mod tests;
