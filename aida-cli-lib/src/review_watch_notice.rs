//! Review notices, each delivered once: the change author's findings mail
//! for a blocking verdict on the current head, and the advisor's wake when a
//! change reaches the configured round cap and its current head is blocked. Report only:
//! nothing here starts a review, merges, pushes or updates a branch.
// trace:TASK-1945 | ai:claude
use super::*;

const DIGEST_LEN: usize = 16;

pub(super) fn valid_digest(digest: &str) -> bool {
    digest.len() == DIGEST_LEN && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))[..DIGEST_LEN].to_string()
}

/// Record and deliver every notice `history` calls for. A receipt is marked
/// sent only after its delivery; a pending one keeps the message it was
/// recorded with, so a retry re-delivers it under the same ID.
///
/// The round-cap wake is for a blocked head nobody approved: an approval that covers
/// the head (including one carried over a clean merge of the base)
/// suppresses it. It asks the approval gate alone: the corpus gate can still
/// refuse such a head for the capped earlier rounds, which is the ready
/// report's business, not a reason to say the head has no review. That read
/// runs only when the cap would fire.
// trace:TASK-2238 | ai:claude
// trace:TASK-4022 | ai:codex
pub(super) fn send(
    root: &Path,
    store: &Store,
    change: &forge::Change,
    history: &History,
    evidence: &dyn ready::Evidence,
    blocked: bool,
) -> Result<()> {
    let key = change.key();
    let blocking = findings_due(change, history);
    let max_rounds = store.max_rounds;
    let cap = history.blocking() >= max_rounds
        && (!history.contains(&change.head)
            || !blocking.is_empty()
            || change.conflict == Some(true)
            || blocked)
        && evidence.approval_only(change).is_err();
    if blocking.is_empty() && !cap {
        return Ok(());
    }
    let author = (!blocking.is_empty()).then(|| store.notice_recipient(&change.author));
    let pending = store.transaction(&key, |state| {
        let repository = state.repository.clone();
        let entry = state.entries.entry(key.clone()).or_default();
        // Findings for an earlier head are moot once the author pushed.
        let prefix = format!("{}:", change.head);
        entry.findings.retain(|k, _| k.starts_with(&prefix));
        let mut pending = Vec::new();
        for verdict in &blocking {
            let notice = entry
                .findings
                .entry(format!(
                    "{prefix}{}",
                    digest(&serde_json::to_string(verdict)?)
                ))
                .or_insert_with(|| Notice {
                    message: findings_message(
                        &repository,
                        change,
                        history,
                        verdict,
                        max_rounds,
                        author.as_deref().unwrap_or("advisor"),
                    ),
                    sent: false,
                });
            if !notice.sent {
                pending.push(notice.clone());
            }
        }
        if cap {
            // A wake for the old cap must not suppress one at the new cap.
            // trace:TASK-3808 | ai:codex
            if entry.cap_max_rounds.unwrap_or(DEFAULT_MAX_ROUNDS) != max_rounds {
                entry.cap = None;
                entry.cap_max_rounds = (max_rounds != DEFAULT_MAX_ROUNDS).then_some(max_rounds);
            }
            // A legacy pending receipt may already have reached the mailbox.
            if entry.cap.as_ref().is_some_and(|notice| {
                !notice.sent && notice.message.body.contains("Manual review requested.")
            }) {
                entry.cap = None;
            }
            let notice = entry.cap.get_or_insert_with(|| Notice {
                message: cap_message(&repository, change, history, max_rounds),
                sent: false,
            });
            if !notice.sent {
                pending.push(notice.clone());
            }
        }
        Ok(pending)
    })?;
    // trace:BUG-2548 | ai:codex
    // Record even an already-delivered cap notice (upgrade/recovery). A failed
    // append leaves delivery pending; the ledger deduplicates by request ID.
    if cap {
        let notice = store
            .transaction(&key, |state| {
                Ok(state.entries.get(&key).and_then(|entry| entry.cap.clone()))
            })?
            .context("review cap receipt disappeared")?;
        let change_key =
            crate::gate::ledger::ChangeKey::parse(&key).context("invalid review change key")?;
        let mut event = crate::gate::ledger::GateEvent::new(
            change_key,
            crate::gate::ledger::EventBody::ManualReviewRequested {
                request_id: notice.message.id.clone(),
                recipient: "advisor".into(),
            },
        );
        event.head = Some(change.head.clone());
        let ledger_root = crate::gate::ledger::store_root(root)?;
        crate::gate::ledger::store::append(&ledger_root, change_key, vec![event])?;
    }
    for notice in pending {
        deliver(root, &notice)?;
        store.transaction(&key, |state| {
            let entry = state
                .entries
                .get_mut(&key)
                .context("review notice receipt disappeared")?;
            let receipt = entry
                .findings
                .values_mut()
                .chain(entry.cap.as_mut())
                .find(|n| n.message.id == notice.message.id)
                .context("review notice receipt disappeared")?;
            receipt.sent = true;
            entry.sent_ids.insert(notice.message.id.clone()); // trace:BUG-2986 | ai:claude
            Ok(())
        })?;
        eprintln!(
            "{key}: {} delivered to {}",
            notice.message.subject.as_deref().unwrap_or("review notice"),
            match &notice.message.to {
                aida_core::mailbox::Recipient::Agent(to) => to.as_str(),
                aida_core::mailbox::Recipient::Broadcast => "everyone",
            }
        );
    }
    Ok(())
}

/// The blocking verdicts on the current head, unless an approval of that
/// head followed: an approval never mails the author.
fn findings_due<'a>(
    change: &forge::Change,
    history: &'a History,
) -> Vec<&'a crate::gate::review_verdict::RecordingKey> {
    let on_head = |key: &crate::gate::review_verdict::RecordingKey| {
        key.0
            .as_deref()
            .is_some_and(|sha| crate::gate::review_verdict::same_reviewed_sha(sha, &change.head))
    };
    let kind = |key: &crate::gate::review_verdict::RecordingKey| {
        crate::gate::review_verdict::VerdictKind::parse(&key.2)
    };
    if history
        .keys
        .iter()
        .any(|key| on_head(key) && kind(key).approves())
    {
        return Vec::new();
    }
    history
        .keys
        .iter()
        .filter(|key| on_head(key) && kind(key).requires_changes())
        .collect()
}

pub(super) fn message(
    id: String,
    to: &str,
    subject: String,
    body: String,
) -> aida_core::mailbox::Message {
    use aida_core::mailbox::{Intent, Message, Recipient, SenderSource};
    Message {
        id: id.clone(),
        thread_id: id,
        from: "review-watch".into(),
        to: Recipient::Agent(to.to_string()),
        timestamp: chrono::Utc::now().timestamp_millis(), // trace:BUG-B6B1278890774EF993D2EBC327862470-032 | ai:claude
        in_reply_to: None,
        body,
        subject: Some(subject),
        urgent: false,
        intent: Intent::Request,
        retracted: false,
        deleted: false,
        archived: false,
        from_source: SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        from_session: None,
        from_vendor: None,
        relayed_from: None,
    }
}

/// The author's findings mail. Its ID binds the change, head and verdict
/// recording, so a new blocking verdict is a new mail.
fn findings_message(
    repository: &str,
    change: &forge::Change,
    history: &History,
    verdict: &crate::gate::review_verdict::RecordingKey,
    max_rounds: usize,
    to: &str,
) -> aida_core::mailbox::Message {
    let key = change.key();
    let recording = serde_json::to_string(verdict).unwrap_or_default();
    let id = format!(
        "review-watch-{:x}",
        Sha256::digest(format!(
            "{repository}\0{key}\0{}\0findings\0{recording}",
            change.head
        ))
    );
    // The current verdict file always holds the latest round; an archived
    // round file is named when this verdict was also read from one.
    // Synced and ledger-only reviews have no local verdict file to point at.
    // trace:BUG-2534 | ai:codex
    // trace:STORY-2492 | ai:codex
    let external = history
        .files
        .get(verdict)
        .into_iter()
        .flatten()
        .any(|f| f.starts_with(".aida-store/") || f.starts_with(".aida/gate-ledger/"));
    let mut files = if external {
        Vec::new()
    } else {
        vec![format!(
            ".aida/review-verdicts/{}",
            verdict_file(&key, history)
        )]
    };
    for file in history.files.get(verdict).into_iter().flatten() {
        let path = if file.starts_with(".aida-store/") || file.starts_with(".aida/gate-ledger/") {
            file.clone()
        } else {
            format!(".aida/review-verdicts/{file}")
        };
        if !files.contains(&path) {
            files.push(path);
        }
    }
    let files = files
        .iter()
        .map(|f| format!("`{f}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    let round = history.blocking().clamp(1, max_rounds);
    let next = if round >= max_rounds {
        format!(
            "This was the last review round under the {max_rounds}-round cap: a new head is not reviewed \
             automatically, and the advisor decides the next step."
        )
    } else {
        "Address them and push a new head; the watcher starts its review when it sees the head."
            .to_string()
    };
    let body = format!(
        "{key} at {head}: the review by {by} recorded `{word}` with {count} finding(s), \
         round {round} of {max_rounds}. The findings are in {files}. {next}",
        head = change.head,
        by = if verdict.1.is_empty() {
            "the reviewer"
        } else {
            verdict.1.as_str()
        },
        word = verdict.2,
        count = verdict.3.len(),
    );
    message(
        id,
        to,
        format!("{key}: review requested changes (round {round} of {max_rounds})"),
        body,
    )
}

fn cap_message(
    repository: &str,
    change: &forge::Change,
    history: &History,
    max_rounds: usize,
) -> aida_core::mailbox::Message {
    let key = change.key();
    let rounds: Vec<_> = history.blocking_keys().collect();
    let shas = rounds
        .iter()
        .map(|r| format!("`{}`", r.0.as_deref().unwrap_or("unknown")))
        .collect::<Vec<_>>()
        .join(", ");
    let sources: BTreeSet<_> = rounds
        .iter()
        .filter_map(|round| history.files.get(round))
        .flatten()
        .map(|file| {
            if file.starts_with(".aida-store/") || file.starts_with(".aida/gate-ledger/") {
                format!("`{file}`")
            } else {
                format!("`.aida/review-verdicts/{file}`")
            }
        })
        .collect();
    let sources = if sources.is_empty() {
        "retained review history (original verdict sources unavailable)".into()
    } else {
        sources.into_iter().collect::<Vec<_>>().join(", ")
    };
    let body = format!(
        "{key} reached the {max_rounds}-round review cap: the reviews of {shas} each blocked done. \
         The current head {head} is blocked. Decide whether to authorize another rework round, \
         re-scope, or close the change. Verdict sources: {sources}.",
        head = change.head,
    );
    let id = format!(
        "review-watch-{:x}",
        Sha256::digest(format!("{repository}\0{key}\0cap-advisor-v1\0{body}"))
    );
    message(
        id,
        "advisor",
        format!("{key}: {max_rounds}-round review cap reached"),
        body,
    )
}

/// The current verdict file `history` was read from, relative to
/// `.aida/review-verdicts/`: `<key>.json`, or for a GitLab MR whose verdicts
/// sit in the historical `PR-N.json` alias, that alias.
// trace:TASK-2238 | ai:claude
fn verdict_file(key: &str, history: &History) -> String {
    let own = format!("{key}.json");
    let read: BTreeSet<&str> = history
        .files
        .values()
        .flatten()
        .map(String::as_str)
        .filter(|file| !file.contains('/'))
        .collect();
    if read.contains(own.as_str()) {
        return own;
    }
    key.strip_prefix("MR-")
        .map(|number| format!("PR-{number}.json"))
        .filter(|alias| read.contains(alias.as_str()))
        .unwrap_or(own)
}
