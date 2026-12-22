// trace:TASK-3429 | ai:codex
//! The into-Completed seam (STORY-1418). Cross-node pulls import status already
//! judged by the writing node and do not pass through this seam.
//!
//! Every CLI path that moves a spec into `Completed` goes through this module:
//!
//! - [`transition_to_completed`] — the single-spec path: stamp Completed, let
//!   the caller persist it by whatever write path it already uses, then emit
//!   the `SpecCompleted` ship record. The queue's close action uses it.
//! - [`transition_to_completed_atomically`] — the same, as one per-spec atomic
//!   write that re-reads the spec under the store lock. `aida done` and `aida
//!   findings promote --auto-complete` use it (BUG-1638).
//! - [`mark_completed`] — the in-memory stamp alone, for paths whose
//!   persistence and emission are separated by work this module cannot own:
//!   the batch auto-bump / reconcile flips (stamped inside an
//!   `update_atomically` closure, emitted only for flips the reloaded store
//!   confirms) and `aida edit`, which persists a targeted YAML write several
//!   steps later. Those callers emit through [`emit_spec_completed`].
//!
//! The write paths genuinely differ (BUG-1286's finding), so the seam owns the
//! status stamp and the emission, not the storage call. The guard test
//! `completion_seam_guard_tests` fails when a new direct `Completed`
//! assignment appears outside this module, or when a file stamps Completed
//! through [`mark_completed`] without also emitting.
// trace:STORY-1418 | ai:claude

use aida_core::{Requirement, RequirementStatus};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::events::{self, EventKind};
use crate::gate::seat_authority::{
    require_direct_tty, terminal_operator, GRANT_ENV, GRANT_FILE_ENV,
};

// trace:TASK-HOME-2092 trace:TASK-3743 | ai:codex
// trace:BUG-2914 | ai:claude
pub(crate) enum Authority {
    Evidence,
    /// A person typed the spec ID for exactly the criteria with this hash.
    Operator {
        principal: String,
        criteria_hash: String,
    },
}

pub(crate) const CRITERIA_CHANGED: &str =
    "the acceptance criteria changed while you were answering; run the command again";

pub(crate) fn not_completed(req: &Requirement, reason: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("{} was not completed: {reason}", req.friendly_id())
}

pub(crate) fn unchecked_hash(req: &Requirement) -> Option<String> {
    completion_veto(req).map(|veto| veto.criteria_hash)
}

/// The authority for a completion a command was asked for. Unchecked criteria
/// need a person at a plain terminal who types the spec ID; a refusal is
/// recorded as a withheld completion. Waits up to a minute: never call it
/// under the store lock.
// trace:BUG-2914 | ai:claude
pub(crate) fn authority_or_withhold(req: &Requirement, root: Option<&Path>) -> Result<Authority> {
    ask_operator(req).map_err(|reason| match completion_veto(req) {
        // trace:TASK-4404 | ai:codex
        Some(veto) => {
            if let Some(root) = root {
                let _ = veto.record(root, req);
            }
            not_completed(req, veto.explain(req, &reason))
        }
        None => not_completed(req, reason),
    })
}

fn ask_operator(req: &Requirement) -> Result<Authority> {
    let open = completion_veto(req).filter(|_| req.status != RequirementStatus::Completed);
    let Some(veto) = open else {
        return Ok(Authority::Evidence);
    };
    terminal_operator(None).map_err(|_| anyhow::anyhow!(terminal_refusal_reason()))?;
    // An agent can write all of this text; it must not hide a line.
    let clean = |text: &str| aida_term::terminal_text::sanitize_terminal_text(text, false);
    let id = clean(&req.friendly_id());
    eprintln!("{id}: {}", clean(&req.title));
    eprintln!("Unchecked acceptance criteria:");
    for item in &veto.unchecked {
        eprintln!("  - {}", clean(item));
    }
    let principal = terminal_operator(Some(&id)).map_err(|_| {
        anyhow::anyhow!("the spec ID was not typed at the terminal within 60 seconds")
    })?;
    Ok(Authority::Operator {
        principal,
        criteria_hash: veto.criteria_hash,
    })
}

/// Words for a refusal `terminal_operator` already made. Text only: nothing
/// here decides or allows anything.
// trace:BUG-2914 | ai:claude
fn terminal_refusal_reason() -> String {
    let env = aida_core::exec_context::Environment::capture();
    let set = |key: &&str| env.get(key).is_some();
    let filled = |key: &str| env.get(key).is_some_and(|value| !value.is_empty());
    if let Some(key) = [GRANT_ENV, GRANT_FILE_ENV].iter().find(|key| set(key)) {
        return format!(
            "an AIDA grant is set in this shell ({key}); open a new terminal without one"
        );
    }
    let reason = if [crate::deputy::JOB_ENV, crate::deputy_shell::JOB_ENV]
        .iter()
        .any(|key| set(&key))
    {
        "this is a deputy job"
    } else if filled("AIDA_HEADLESS") {
        "this session is headless"
    } else if filled("AIDA_AGENT_NAME") || filled("AIDA_AGENT_TYPE") {
        "this shell belongs to an agent session"
    } else if require_direct_tty().is_err() {
        "input or error output is not a terminal"
    } else {
        "this is not a plain terminal (started by an agent, a script or another program, or in a container)"
    };
    reason.into()
}

#[derive(Debug)]
pub(crate) struct Veto {
    unchecked: Vec<String>,
    criteria_hash: String,
}

pub(crate) fn completion_veto(req: &Requirement) -> Option<Veto> {
    let items: Vec<_> = crate::criteria::acceptance_items(&req.description).collect();
    let unchecked: Vec<_> = items
        .iter()
        .filter(|(text, open)| *open && !crate::criteria::is_advisory_acceptance_item(text))
        .map(|(text, _)| text.clone())
        .collect();
    let bytes = serde_json::to_vec(&items).expect("criteria serialize");
    (!unchecked.is_empty()).then(|| Veto {
        unchecked,
        criteria_hash: format!("{:x}", Sha256::digest(bytes)),
    })
}

impl Veto {
    fn marker(&self, dir: &Path, req: &Requirement) -> std::path::PathBuf {
        dir.join(format!("{}-{}", req.id, self.criteria_hash))
    }

    fn count(&self) -> String {
        match self.unchecked.len() {
            1 => "1 acceptance criterion is unchecked".to_string(),
            n => format!("{n} acceptance criteria are unchecked"),
        }
    }

    /// The cause first, then the reader's next step, then why this shell
    /// cannot override. Text only: nothing here decides or allows anything.
    // trace:TASK-4404 | ai:codex
    fn explain(&self, req: &Requirement, reason: &anyhow::Error) -> String {
        let id = req.friendly_id();
        // Each on its own: an open escape in one must not hide the next. Debug
        // quoting keeps the items apart and shows one that is nothing but escapes.
        // A command quoted in an item must not become the error's help line.
        let show = |item: &String| {
            let text = aida_term::terminal_text::sanitize_terminal_text(item, false);
            let text = if text.trim().is_empty() { item } else { &text };
            format!("{:?}", text.replace('`', "'"))
        };
        let items = self.unchecked.iter().map(show).collect::<Vec<_>>();
        let items = items.join("; ");
        format!(
            "{} ({items}). Look for evidence with \"aida criteria {id}\", mark a criterion [x] only with evidence, then complete the spec again. If one was not done or no longer applies, the operator decides and can complete the spec in a plain terminal. Refused here: {reason}",
            self.count()
        )
    }

    // trace:BUG-2914 | ai:claude
    fn withhold(&self, root: Option<&Path>, req: &Requirement) {
        let id = req.friendly_id();
        let open = self.count();
        eprintln!(
            "  {id}: completion withheld, {open}. Check them off, or run \"aida edit {id} --status completed\" yourself in a plain terminal outside any agent session, with no AIDA grant set, and type the spec ID when asked."
        );
        if let Some(root) = root {
            let _ = self.record(root, req);
        }
    }

    fn record(&self, root: &Path, req: &Requirement) -> std::io::Result<()> {
        let root = crate::worktree_gc::main_worktree_root_from(root);
        let dir = root.join(".aida/completion-withheld");
        std::fs::create_dir_all(&dir)?;
        let marker = self.marker(&dir, req);
        std::fs::File::create_new(&marker)?;
        let id = req.display_id(); // canonical-id: event identity field
        let event = EventKind::CompletionWithheld {
            unchecked: self.unchecked.clone(),
        };
        if events::emit_recorded(&root, &events::Event::new(Some(id), "", event)).is_err() {
            std::fs::remove_file(marker)?;
        }
        Ok(())
    }
}

pub(crate) fn awaiting(root: &Path, store: &aida_core::RequirementsStore) -> Vec<String> {
    let dir = crate::worktree_gc::main_worktree_root_from(root).join(".aida/completion-withheld");
    store
        .requirements
        .iter()
        .filter(|req| {
            !req.archived
                && !aida_core::conflict::is_terminal_status(&req.status)
                && completion_veto(req).is_some_and(|veto| veto.marker(&dir, req).is_file())
        })
        .map(Requirement::display_id)
        .collect()
}

/// Stamp `req` as Completed in memory and return its prior status. Does not
/// persist and does not emit — the caller must do both (see module docs).
///
/// Also stamps `implementation_info.completed_at` when it's not already
/// set. Before this, only the merge-driven auto-bump paths (`apply_auto_bump_
/// flip` and friends in `lib.rs`) stamped it — via their own `info.completed_
/// at.get_or_insert(now)` call, made *after* this function returns — so a
/// manual completion (`aida edit --status completed`, `aida done`, queue
/// close, `aida promote`) fell back to `modified_at`, which a later edit
/// (tag/comment) reorders under `aida list --sort completed`. Stamping here,
/// first, means every into-Completed path gets a `completed_at` once; the
/// auto-bump call sites' own `get_or_insert` becomes a no-op on that path and
/// never overwrites this stamp.
// trace:TASK-1477 | ai:claude
// trace:STORY-1418 | ai:claude
pub(crate) fn mark_completed(
    req: &mut Requirement,
    root: Option<&Path>,
    authority: Authority,
) -> Result<RequirementStatus, Veto> {
    let prior = req.status.clone();
    if let Some(veto) = completion_veto(req).filter(|_| prior != RequirementStatus::Completed) {
        match authority {
            Authority::Operator {
                principal,
                criteria_hash,
            } if criteria_hash == veto.criteria_hash => req.record_change(
                principal,
                vec![Requirement::field_change(
                    "completion_override",
                    String::new(),
                    veto.unchecked.join("\n"),
                )],
            ),
            _ => {
                veto.withhold(root, req);
                return Err(veto);
            }
        }
    }
    req.set_status_from_str("Completed");
    // A completed spec has left every track and every landing lane.
    // trace:STORY-2749 trace:STORY-2737 | ai:claude
    req.tags.retain(|tag| {
        !tag.starts_with(crate::queue_cmd::TRACK_TAG_PREFIX)
            && tag != crate::integration_cmd::LANDED_TAG
    });
    let info = req
        .implementation_info
        .get_or_insert_with(aida_core::ImplementationInfo::default);
    info.completed_at.get_or_insert_with(chrono::Utc::now);
    Ok(prior)
}

/// Move `req` into Completed, persist it with `persist`, and emit the durable
/// ship record when this was a real transition (prior status not Completed).
///
/// `persist` receives the already-stamped requirement so the caller can add
/// its history entry / timestamps and write it by its own storage path. The
/// event is emitted only after `persist` succeeds. `project_root` of `None`
/// (a store path with no parent) skips emission, as the call sites did before.
/// Returns whether an into-Completed transition happened.
// trace:STORY-1418 | ai:claude
pub(crate) fn transition_to_completed(
    req: &mut Requirement,
    project_root: Option<&std::path::Path>,
    spec_id: &str,
    sha: &str,
    closed_by: &str,
    authority: Authority,
    persist: impl FnOnce(&mut Requirement, &RequirementStatus) -> Result<()>,
) -> Result<bool> {
    let Ok(prior) = mark_completed(req, project_root, authority) else {
        return Ok(false);
    };
    persist(req, &prior)?;
    let into = crate::is_into_completed_transition(&prior, "Completed");
    if into {
        if let Some(project_root) = project_root {
            emit_spec_completed(project_root, spec_id, sha, None, closed_by);
        }
    }
    Ok(into)
}

/// BUG-1647: what [`transition_to_completed_atomically`] did, judged on the
/// copy read under the store lock.
// trace:BUG-1647 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AtomicCompletion {
    /// The spec no longer exists; nothing was written.
    Gone,
    /// The spec moved into Completed and the ship record was emitted.
    Completed,
    /// It was already Completed; nothing was added, written or emitted.
    AlreadyCompleted,
    Withheld,
    /// It is in another final status (Rejected or Superseded); nothing was
    /// written. Carries that status.
    Refused(RequirementStatus),
}

/// [`transition_to_completed`] as one per-spec atomic write: re-read `target`
/// under the store lock, move that copy into Completed, let `prepare` add the
/// caller's history, comments and timestamps, and write only that spec, so a
/// concurrent edit made after the caller's read is kept. The ship record is
/// emitted after the write lands.
///
/// BUG-1647: the copy read under the lock decides. Already Completed: nothing
/// is added (so `prepare` never runs and no duplicate comment or history
/// lands) and nothing is emitted. Rejected or Superseded: refused, nothing is
/// written. So a real completion emits exactly one ship record.
// trace:BUG-1638 trace:BUG-1647 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn transition_to_completed_atomically<B: aida_core::db::DatabaseBackend>(
    backend: &B,
    target: &Requirement,
    project_root: Option<&std::path::Path>,
    spec_id: &str,
    sha: &str,
    closed_by: &str,
    authority: Authority,
    prepare: impl FnOnce(&mut Requirement, &RequirementStatus),
) -> Result<AtomicCompletion> {
    let mut outcome = AtomicCompletion::Gone;
    let written = backend.update_spec_atomically(target, |r| {
        if matches!(r.status, RequirementStatus::Completed) {
            outcome = AtomicCompletion::AlreadyCompleted;
            return;
        }
        if aida_core::conflict::is_terminal_status(&r.status) {
            outcome = AtomicCompletion::Refused(r.status.clone());
            return;
        }
        let Ok(prior) = mark_completed(r, project_root, authority) else {
            outcome = AtomicCompletion::Withheld;
            return;
        };
        prepare(r, &prior);
        outcome = AtomicCompletion::Completed;
    })?;
    if written.is_none() {
        return Ok(AtomicCompletion::Gone);
    }
    if outcome == AtomicCompletion::Completed {
        if let Some(project_root) = project_root {
            emit_spec_completed(project_root, spec_id, sha, None, closed_by);
        }
    }
    Ok(outcome)
}

/// Clear a stale `implementation_info.completed_at` when a status edit takes
/// `req` OUT of Completed (a reopen: `aida edit --status <non-Completed>`,
/// `aida queue rework`/`queue_rework` on a Completed spec). Call this AFTER
/// the status has actually left Completed, using the status captured BEFORE
/// the mutation.
///
/// `mark_completed`'s stamp is absent-only (`get_or_insert_with`), so
/// without this a reopen followed by a re-complete would keep the FIRST
/// completion's date forever, misordering `aida list --sort completed`.
/// `completion_sha` is left untouched — BUG-410's reopen guard depends on it
/// surviving a reopen to detect "this exact commit already completed it
/// once".
// trace:TASK-1477 | ai:claude
pub(crate) fn clear_completed_at_on_reopen(req: &mut Requirement, prior: &RequirementStatus) {
    if matches!(prior, RequirementStatus::Completed) {
        if let Some(info) = req.implementation_info.as_mut() {
            info.completed_at = None;
        }
    }
}

/// Record a deliberate reopen after the status mutation. Keep completion_sha
/// for BUG-410, clear the stale completion date, and fence off all code evidence
/// already present at reopen time. Done -> Completed is forward progress.
// trace:TASK-1600 | ai:codex
pub fn record_reopen(
    req: &mut Requirement,
    prior: &RequirementStatus,
    project_root: Option<&std::path::Path>,
) {
    if req.status == *prior || matches!(req.status, RequirementStatus::Completed) {
        return;
    }
    clear_completed_at_on_reopen(req, prior);
    if !matches!(
        prior,
        RequirementStatus::Done | RequirementStatus::Completed
    ) {
        return;
    }
    if let Some(sha) = project_root.and_then(|root| aida_core::git_ops::head_sha(root).ok()) {
        req.implementation_info
            .get_or_insert_with(aida_core::ImplementationInfo::default)
            .reopened_at_sha = Some(sha);
    }
}

/// Emit the durable ship record after the store confirms a transition to
/// `Completed`. Best-effort like every event-stream write.
// trace:BUG-1286 | ai:codex
// trace:STORY-1418 | ai:claude
pub(crate) fn emit_spec_completed(
    project_root: &std::path::Path,
    spec_id: &str,
    sha: &str,
    pr: Option<u64>,
    closed_by: &str,
) {
    let pr = pr.or_else(|| {
        if sha.is_empty() {
            return None;
        }
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(project_root)
            .args([
                "show",
                "-s",
                "--format=%s",
                crate::git_arg_guard::END_OF_OPTIONS,
                sha,
                "--",
            ]) // trace:BUG-1622 | ai:claude
            .output()
            .ok()?;
        output.status.success().then_some(())?;
        crate::extract_pr_number_from_commit_subject(String::from_utf8_lossy(&output.stdout).trim())
    });
    let (_, run_uuid) = crate::drain_state::current_context(project_root);
    crate::events::emit(
        project_root,
        &crate::events::Event::new(
            Some(spec_id.to_string()),
            run_uuid,
            crate::events::EventKind::SpecCompleted {
                commit: sha.to_string(),
                pr,
                closed_by: closed_by.to_string(),
            },
        ),
    );
    // STORY-1480 / ADR-64: every into-Completed path funnels through here,
    // so this one call publishes the spec's lifecycle events to the store
    // for cross-machine timelines. Best-effort, after the emit above so the
    // SpecCompleted line itself is part of what gets published.
    // trace:STORY-1480 | ai:claude
    let _ = crate::timing_record::publish(project_root, spec_id, closed_by);
}

#[cfg(test)]
#[path = "tests/bug_2914_typed_completion_tests.rs"]
pub(crate) mod bug_2914_typed_completion_tests;
