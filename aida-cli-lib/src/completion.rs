// trace:TASK-3429 | ai:codex
//! The into-Completed seam (STORY-1418). Cross-node pulls import status already
//! judged by the writing node and do not pass through this seam.
//!
//! Every CLI path that moves a spec into `Completed` goes through this module:
//!
//! - [`transition_to_completed`] — the single-spec path: stamp Completed, let
//!   the caller persist it by whatever write path it already uses, then emit
//!   the `SpecCompleted` ship record. `aida done` and the queue's close action
//!   use it.
//! - [`transition_to_completed_atomically`] — the same, as one per-spec atomic
//!   write that re-reads the spec under the store lock. `aida findings promote
//!   --auto-complete` uses it (BUG-1638).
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
use crate::gate::seat_authority::{current_grant, require_direct_tty};

// trace:TASK-HOME-2092 trace:TASK-3743 | ai:codex
pub(crate) enum Authority {
    Evidence,
    Operator { reason: String },
}

pub(crate) fn caller_authority(root: Option<&Path>) -> Authority {
    let env = aida_core::exec_context::Environment::capture();
    if [
        "AIDA_HEADLESS",
        "AIDA_HEADLESS_LANE",
        "AIDA_AGENT_NAME",
        "AIDA_AGENT_TYPE",
        "AIDA_SESSION_ID",
        crate::deputy::JOB_ENV,
        crate::deputy_shell::JOB_ENV,
    ]
    .into_iter()
    .any(|key| env.get(key).is_some())
        || require_direct_tty().is_err()
    {
        return Authority::Evidence;
    }
    root.and_then(current_grant)
        .filter(|grant| grant.seat == "operator" && grant.parent_grant_id.is_none())
        .map_or(Authority::Evidence, |grant| Authority::Operator {
            reason: grant.principal,
        })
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
            Authority::Evidence => {
                let id = req.friendly_id();
                eprintln!(
                    "  {id}: completion withheld (unchecked acceptance criteria). To override, run `aida edit {id} --status completed` with an operator grant at a direct TTY."
                );
                if let Some(root) = root {
                    let _ = veto.record(root, req);
                }
                return Err(veto);
            }
            Authority::Operator { reason } => req.record_change(
                reason,
                vec![Requirement::field_change(
                    "completion_override",
                    String::new(),
                    veto.unchecked.join("\n"),
                )],
            ),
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
pub(crate) fn transition_to_completed_atomically<B: aida_core::db::DatabaseBackend>(
    backend: &B,
    target: &Requirement,
    project_root: Option<&std::path::Path>,
    spec_id: &str,
    sha: &str,
    closed_by: &str,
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
        let Ok(prior) = mark_completed(r, project_root, Authority::Evidence) else {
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
mod tests {
    use super::*;

    // trace:TASK-HOME-2092 | ai:codex
    #[test]
    fn completion_caller_authority_refuses_operator_bypasses() {
        use crate::gate::seat_authority::{
            test_support::{mint_grant_for, rewrite_grant},
            GRANT_ENV,
        };
        use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER};

        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut env = AmbientGuard::hermetic_with_seat(root, "operator", &[]);
        let operator = current_grant(root).unwrap();
        let authority = || caller_authority(Some(root));

        // The require_direct_tty guard refuses even a valid root operator grant.
        assert!(matches!(authority(), Authority::Evidence), "no TTY");
        env.set_terminal(true);
        assert!(matches!(authority(), Authority::Operator { .. }));

        // Each environment-presence guard must independently refuse at a TTY.
        for key in [
            "AIDA_HEADLESS",
            "AIDA_HEADLESS_LANE",
            crate::deputy::JOB_ENV,
            crate::deputy_shell::JOB_ENV,
        ] {
            env.set_key(key, "1");
            assert!(matches!(authority(), Authority::Evidence), "{key}");
            env.unset_key(key);
        }

        // The operator-seat guard refuses a valid root grant on another seat.
        let advisor = mint_grant_for(root, HERMETIC_TEST_USER, "advisor", &["operator"]);
        env.set_key(GRANT_ENV, &advisor);
        assert_eq!(current_grant(root).unwrap().seat, "advisor");
        assert!(
            matches!(authority(), Authority::Evidence),
            "non-operator seat"
        );

        // The parent_grant_id guard refuses a valid delegated operator grant.
        rewrite_grant(&operator.id, |grant| grant.parent_grant_id = Some(advisor));
        env.set_key(GRANT_ENV, &operator.id);
        assert!(current_grant(root).unwrap().parent_grant_id.is_some());
        assert!(matches!(authority(), Authority::Evidence), "child grant");
    }
}
