//! `aida review rule <PR> --fix-first --reason TEXT`: an advisor's FIX-FIRST
//! ruling places a Rework hold until recorded clearance.
// trace:TASK-3923 | ai:claude

use crate::gate::merge_hold_core as hold;
use crate::gate::seat_authority::{self, GrantCheck};
use anyhow::{bail, ensure, Context, Result};
use std::path::Path;

/// `4702`, `#4702` or `PR-4702`.
pub(crate) fn pr_ref(raw: &str) -> std::result::Result<u64, String> {
    crate::gate::ledger::ChangeKey::parse(raw)
        .filter(|c| c.forge == crate::gate::ledger::ChangeForge::Pr)
        .map(|c| c.number)
        .or_else(|| raw.trim().trim_start_matches('#').parse().ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("`{raw}` is not a pull request (use 4702, #4702 or PR-4702)"))
}

// trace:TASK-3923 | ai:codex
struct RulingAuthority(Option<String>);

impl RulingAuthority {
    fn resolve(root: &Path) -> Result<Self> {
        match seat_authority::grant_check(root) {
            GrantCheck::Absent if seat_authority::current_grant_selector().is_none() => {
                seat_authority::require_direct_human()?;
                Ok(Self(None))
            }
            GrantCheck::Valid(grant) if grant.seat == "advisor" => Ok(Self(Some(grant.id))),
            GrantCheck::Valid(grant) => bail!(
                "refused: only the advisor seat or an operator records a fix-first ruling (this is the {} seat)",
                grant.seat
            ),
            check => bail!(
                "refused: review rule. {}",
                check.rejection_sentence().as_deref().unwrap_or("invalid grant selector")
            ),
        }
    }

    fn label(&self) -> &str {
        if self.0.is_some() {
            "advisor"
        } else {
            "operator"
        }
    }

    fn reverify(&self, root: &Path) -> Result<()> {
        let active = match &self.0 {
            Some(id) => matches!(
                seat_authority::grant_check_id(root, id),
                GrantCheck::Valid(grant) if grant.id == *id && grant.seat == "advisor"
            ),
            None => {
                seat_authority::current_grant_selector().is_none()
                    && seat_authority::require_direct_human().is_ok()
            }
        };
        ensure!(
            active,
            "refused: review rule authority changed before writing"
        );
        Ok(())
    }
}

// trace:TASK-3923 | ai:codex
pub(crate) const FIX_FIRST_PREFIX: &str = "FIX-FIRST ruling at ";

// The caller holds the PR hold lock across lookup and placement.
fn record_ruling(
    train_root: &Path,
    pr: u64,
    head: &str,
    by: &str,
    reason: &str,
    verify: impl Fn() -> Result<()>,
) -> Result<(String, bool)> {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(
        !reason.is_empty(),
        "refused: --reason must say what to fix; nothing was recorded"
    );
    // A FIX-FIRST ruling has no arming verdict that could auto-release it.
    // trace:TASK-3923 | ai:codex
    let prefix = format!("{FIX_FIRST_PREFIX}{} by ", crate::pr_train::short(head));
    let existing = hold::read_hold_record(train_root, pr).and_then(|r| {
        let matches =
            |sha: Option<&str>, detail: &str| sha == Some(head) && detail.starts_with(&prefix);
        if matches(r.target_head_sha.as_deref(), &r.detail) {
            Some(r.detail)
        } else {
            r.absorbed
                .into_iter()
                .find(|r| matches(r.target_head_sha.as_deref(), &r.detail))
                .map(|r| r.detail)
        }
    });
    let recorded = existing.is_none();
    let detail = existing.unwrap_or_else(|| format!("{prefix}{by}: {reason}"));
    if recorded {
        let mut record =
            hold::typed_hold(pr, hold::HoldReasonKind::Rework, &detail, Some(head.into()));
        record.placed_by = Some(by.into());
        verify()?;
        hold::place_hold(train_root, &record)?;
    }
    Ok((detail, recorded))
}

/// Hold the head and deliver the canonical comments, including on retry.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rule_fix_first_at(
    train_root: &Path,
    pr: u64,
    head: &str,
    by: &str,
    reason: &str,
    specs: &[String],
    verify: impl Fn() -> Result<()>,
    mut note: impl FnMut(&str, &str, &str) -> Result<()>,
) -> Result<bool> {
    let (detail, recorded) = hold::with_hold_lock(train_root, pr, || {
        record_ruling(train_root, pr, head, by, reason, &verify)
    })??;
    let body = format!(
        "## FIX-FIRST ruling\n\nPR #{pr}: {detail}\n\nThe merge hold requires recorded clearance."
    );
    let marked = format!("{body}\n\n<!-- aida:fix-first:{pr}:{head} -->");
    for spec in specs {
        verify()
            .and_then(|()| note(spec, &body, &marked))
            .with_context(|| format!("could not note the FIX-FIRST ruling on {spec}"))?;
    }
    Ok(recorded)
}

fn note_once(storage: &crate::Storage, spec: &str, legacy: &str, body: &str) -> Result<()> {
    let _author_store = aida_core::provenance::author_store_scope(storage.path());
    let store = storage.load()?;
    let id = crate::kernel::parse_requirement_id(spec, &store)?;
    let req = store
        .get_requirement_by_id(&id)
        .context("Requirement not found")?;
    storage
        .update_spec_atomically(req, |live| {
            if !live
                .comments
                .iter()
                .any(|c| c.content == legacy || c.content == body)
            {
                let comment =
                    aida_core::Comment::new(crate::get_default_author(), body.to_string())
                        .with_session_id(crate::resolve_current_session_id());
                live.add_comment(comment);
            }
        })?
        .context("Requirement no longer exists")?;
    Ok(())
}

/// `aida review rule`.
pub(crate) fn handle(storage: &crate::Storage, pr: u64, reason: &str) -> Result<()> {
    crate::standalone_implementer::refuse_under_marker("review rule")?;
    let root = crate::drive_root_or_project_root()?;
    let authority = RulingAuthority::resolve(&root)?;
    let forge = crate::forge::resolve_open_change_forge_kind(&root);
    if forge != crate::forge::ForgeKind::GitHub {
        bail!("FIX-FIRST requires a GitHub pull request");
    }
    let change = match crate::merge_hold::fetch_pinned_change(&root, forge, pr) {
        Ok(Some(c)) if c.state == crate::merge_hold::ChangeState::Open => c,
        Ok(_) => bail!("refused: PR #{pr} is not an open pull request; nothing was recorded"),
        Err(e) => bail!("refused: could not read PR #{pr} ({e}); nothing was recorded"),
    };
    let Some(head) = change.head_sha else {
        bail!("refused: the forge returned no head for PR #{pr}; nothing was recorded");
    };
    let env = aida_core::exec_context::Environment::capture();
    let by = crate::review_recorded_by_from(
        env.get("AIDA_AGENT_NAME").and_then(|v| v.to_str()),
        env.get("AIDA_AGENT_TYPE").and_then(|v| v.to_str()),
        Some(authority.label()),
    );
    let resolve = |n| crate::review_pr_subject_from_forge(&root, n);
    let (specs, _) = crate::review_subject(&format!("PR-{pr}"), Some(pr), None, resolve)?;
    let train_root = crate::main_worktree_root_from(&root);
    let short = crate::pr_train::short(&head);
    if rule_fix_first_at(
        &train_root,
        pr,
        &head,
        &by,
        reason,
        &specs,
        || authority.reverify(&root),
        |spec, legacy, body| note_once(storage, spec, legacy, body),
    )? {
        authority.reverify(&root)?;
        if let Err(err) = crate::merge_hold::sync_label(&root, pr, true) {
            eprintln!("PR #{pr}: label sync failed: {err}; use `aida merge-hold list --fix`");
        }
        println!("PR #{pr} is held at {short}: FIX-FIRST, ruled by {by}. Recorded clearance is required.");
    } else {
        println!(
            "PR #{pr} already carries a FIX-FIRST ruling at {short}. Spec comments are up to date."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task3923_ruling_authority_rechecks_the_pinned_grant() {
        use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER};
        use seat_authority::test_support::{mint_grant_for, rewrite_grant};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for seat in ["reviewer", "implementer"] {
            let _env = AmbientGuard::hermetic_with_seat(root, seat, &[]);
            assert!(RulingAuthority::resolve(root).is_err());
        }
        let mut env = AmbientGuard::hermetic_with_seat(root, "advisor", &[]);
        let authority = RulingAuthority::resolve(root).unwrap();
        let id = authority.0.as_deref().unwrap();
        rewrite_grant(id, |grant| grant.revoked_at = Some(chrono::Utc::now()));
        assert!(RulingAuthority::resolve(root).is_err());
        let replacement = mint_grant_for(root, HERMETIC_TEST_USER, "advisor", &[]);
        env.set_key(seat_authority::GRANT_ENV, replacement);
        let replacement = RulingAuthority::resolve(root).unwrap();
        replacement.reverify(root).unwrap();
        assert!(authority.reverify(root).is_err());

        env.unset_key(seat_authority::GRANT_ENV);
        assert!(RulingAuthority::resolve(root).is_err());
    }

    // trace:TASK-3923 | ai:codex
    #[test]
    fn task3923_ruling_retry_recovers_missing_canonical_comment() {
        assert_eq!((pr_ref("#4702"), pr_ref("PR-4702")), (Ok(4702), Ok(4702)));
        assert!(pr_ref("TASK-1").is_err() && pr_ref("0").is_err());
        let dir = tempfile::tempdir().unwrap();
        let (root, head) = (dir.path(), "1e0b7323aa");
        let storage = crate::Storage::new(root.join("specs.yaml"));
        let mut store = aida_core::RequirementsStore::new();
        let first = aida_core::Requirement::new("first".into(), String::new());
        let second = aida_core::Requirement::new("second".into(), String::new());
        let specs = vec![first.id.to_string(), second.id.to_string()];
        store.requirements.extend([first, second]);
        storage.save(&store).unwrap();
        let rule = |by: &str, reason: &str, fail: bool| {
            rule_fix_first_at(
                root,
                4702,
                head,
                by,
                reason,
                &specs,
                || {
                    if by == "racing" {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    Ok(())
                },
                |spec, legacy, body| {
                    ensure!(!fail || spec != specs[1], "temporary comment save failure");
                    note_once(&storage, spec, legacy, body)
                },
            )
        };
        assert!(rule("advisor", "  ", false).is_err());
        assert!(hold::read_hold(root, 4702).is_none());
        let err = rule("advisor", "fix\nthis", true).unwrap_err();
        assert!(format!("{err:#}").contains(&specs[1]));
        let original = hold::read_hold_record(root, 4702).unwrap();
        assert_eq!(storage.load().unwrap().requirements[0].comments.len(), 1);
        assert!(!rule("operator", "a different reason", false).unwrap());
        assert_eq!(hold::read_hold_record(root, 4702), Some(original.clone()));
        for req in storage.load().unwrap().requirements {
            assert_eq!(req.comments.len(), 1);
            assert!(req.comments[0].content.contains("by advisor: fix this"));
        }
        assert!(
            original.verdict_ref.is_none(),
            "no verdict can auto-release the ruling"
        );
        assert!(hold::read_hold(root, 4702).is_some());
        hold::release_hold_by(root, &original, "operator:test", None).unwrap();
        assert!(hold::recorded_clearance(root, 4702).is_some());
        assert!(hold::read_hold(root, 4702).is_none());
        let ledger = hold::hold_ledger_file(root, 4702);
        let events = || std::fs::read_to_string(&ledger).unwrap().lines().count();
        let before = events();
        let start = std::sync::Barrier::new(2);
        let race = |reason| {
            start.wait();
            rule("racing", reason, false).unwrap()
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| race("first reason"));
            assert_ne!(race("second reason"), first.join().unwrap());
        });
        assert_eq!(events(), before + 1);
        let detail = hold::read_hold_record(root, 4702).unwrap().detail;
        for req in storage.load().unwrap().requirements {
            assert_eq!(req.comments.len(), 2);
            assert!(req.comments.last().unwrap().content.contains(&detail));
        }
    }
}
