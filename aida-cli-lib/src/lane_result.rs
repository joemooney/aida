//! Host-owned admission-through-publication receipts. An absent terminal result
//! means interrupted/unfinished, never a claimed successful launch.
// trace:STORY-2690 | ai:codex
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Kind {
    Pushed,
    NoChangeWithReason,
    RefusedBeforeStart,
    Punted,
    Held,
    FailedAfterStart,
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    version: u8,
    attempt: uuid::Uuid,
    spec: String,
    branch: Option<String>,
    pr: Option<u64>,
    initial_head: Option<String>,
    head: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    started: bool,
    child_pid: Option<u32>,
    finished_at: Option<chrono::DateTime<chrono::Utc>>,
    result: Option<Kind>,
    reason_code: Option<String>,
    detail: Option<String>,
    untested: bool,
    #[serde(default)]
    dispatcher: Option<String>,
    #[serde(default)]
    briefs: Vec<PathBuf>,
    #[serde(default)]
    cleanup_warning: Option<String>,
    #[serde(default)]
    retained_tree: Option<PathBuf>,
    // trace:TASK-3815 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    self_review: Option<String>,
}

pub(crate) struct Attempt {
    path: PathBuf,
    receipt: RefCell<Receipt>,
    start_error: RefCell<Option<String>>,
    seat_tree: RefCell<Option<PathBuf>>,
}

impl Attempt {
    pub(crate) fn begin(main: &Path, spec: &str, branch: Option<&str>) -> Result<Self> {
        let id = uuid::Uuid::new_v4();
        let attempt = Self {
            path: crate::main_worktree_root_from(main)
                .join(".aida/lane-results")
                .join(format!("{id}.json")),
            receipt: RefCell::new(Receipt {
                version: 1,
                dispatcher: Some(
                    crate::queue_misc::resolve_mail_sender_seat()
                        .map(|s| format!("seat:{s}"))
                        .unwrap_or_else(|| crate::resolve_mail_sender_identity(None).0),
                ),
                briefs: Vec::new(),
                attempt: id,
                spec: spec.into(),
                branch: branch.map(str::to_owned),
                pr: None,
                initial_head: None,
                head: None,
                created_at: chrono::Utc::now(),
                started: false,
                child_pid: None,
                finished_at: None,
                result: None,
                reason_code: None,
                detail: None,
                untested: true,
                cleanup_warning: None,
                retained_tree: None,
                self_review: None,
            }),
            start_error: RefCell::new(None),
            seat_tree: RefCell::new(None),
        };
        attempt.persist()?;
        Ok(attempt)
    }

    // trace:TASK-3978 | ai:codex
    pub(crate) fn set_briefs(&self, paths: Vec<PathBuf>) {
        self.receipt.borrow_mut().briefs = paths;
    }

    pub(crate) fn alert_no_work(&self, main: &Path, worktree: &Path, log: &Path) -> Result<()> {
        let rollout = std::fs::File::open(log)
            .ok()
            .and_then(|file| {
                use std::io::Read;
                let mut prefix = Vec::new();
                file.take(65536).read_to_end(&mut prefix).ok()?;
                crate::codex_resume::thread_id_from_stream(&String::from_utf8_lossy(&prefix))
            })
            .and_then(|id| {
                let root = crate::vendor_activity::codex_sessions_root()?;
                crate::codex_resume::find_rollout(&root, &id).filter(|r| {
                    r.cwd.as_deref() == Some(worktree)
                        && r.started
                            .is_some_and(|at| at >= self.receipt.borrow().created_at)
                })
            });
        let quote = rollout
            .and_then(|r| last_message(&r.path))
            .or_else(|| last_message(log))
            .unwrap_or_else(|| "last agent message unavailable".into());
        let mut r = self.receipt.borrow_mut();
        let paths = r
            .briefs
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>();
        let brief = if paths.is_empty() {
            "(none supplied)".into()
        } else {
            paths.join(", ")
        };
        let body = format!(
            "{} produced no work. Brief: {brief}\nLast agent message: {quote}",
            r.spec
        );
        let recipient = r.dispatcher.clone().context("missing dispatching seat")?;
        r.detail = Some(body.clone());
        drop(r);
        self.persist()?;
        let mut cmd = std::process::Command::new(crate::resolve_aida_exe());
        cmd.current_dir(main)
            .args(["mailbox", "send", "--to", &recipient])
            .args(["--subject", "Lane produced no work", "--", &body]);
        let out = crate::command_output_with_timeout(cmd, std::time::Duration::from_secs(20))
            .context("mail delivery timed out")?;
        anyhow::ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        std::fs::create_dir_all(self.path.parent().unwrap())?;
        let pending = self.path.with_extension("pending");
        std::fs::write(
            &pending,
            serde_json::to_vec_pretty(&*self.receipt.borrow())?,
        )?;
        std::fs::rename(&pending, &self.path).context("could not persist lane result receipt")
    }

    // A provisional admission is not an implementer attempt once routing says
    // otherwise. Remove it before any resolved-route admission gates run.
    pub(crate) fn discard(self) -> Result<()> {
        std::fs::remove_file(&self.path).context("could not discard provisional lane receipt")
    }

    pub(crate) fn resolve_scope(
        &self,
        spec: &str,
        branch: Option<&str>,
        pr: Option<u64>,
    ) -> Result<()> {
        {
            let mut r = self.receipt.borrow_mut();
            r.spec = spec.into();
            if let Some(branch) = branch {
                r.branch = Some(branch.into());
            }
            if let Some(pr) = pr {
                r.pr = Some(pr);
            }
        }
        self.persist()
    }

    // Keep the selected clone path even if failed pickup rollback drops its lease.
    // The terminal read checks whether the clone still exists.
    // trace:BUG-2607 | ai:codex
    pub(crate) fn set_seat_tree(&self, tree: &Path) {
        self.seat_tree.replace(Some(tree.to_path_buf()));
    }

    pub(crate) fn bind(
        &self,
        spec: &str,
        branch: &str,
        pr: Option<&(u64, Option<String>)>,
        seat_head: Option<&str>,
    ) -> Result<()> {
        {
            let mut r = self.receipt.borrow_mut();
            r.spec = spec.into();
            r.branch = Some(branch.into());
            r.pr = pr.map(|p| p.0);
            r.initial_head = pr
                .and_then(|p| p.1.clone())
                .or_else(|| seat_head.map(str::to_owned));
        }
        self.persist()
    }

    // The spawn hook cannot return an error. Retain it and refuse publication
    // at the next fallible boundary, while remembering the actual spawn.
    pub(crate) fn started(&self, pid: u32) {
        {
            let mut r = self.receipt.borrow_mut();
            r.started = true;
            r.child_pid = Some(pid);
        }
        if let Err(e) = self.persist() {
            *self.start_error.borrow_mut() = Some(format!("{e:#}"));
        }
    }

    pub(crate) fn check_started(&self) -> Result<()> {
        if let Some(e) = &*self.start_error.borrow() {
            anyhow::bail!("lane start receipt failed: {e}");
        }
        anyhow::ensure!(
            self.receipt.borrow().started,
            "child returned without a successful spawn receipt"
        );
        Ok(())
    }

    pub(crate) fn finish(
        &self,
        kind: Kind,
        reason: &str,
        detail: &str,
        pr: Option<u64>,
        head: Option<&str>,
        untested: bool,
    ) -> Result<()> {
        {
            let mut r = self.receipt.borrow_mut();
            anyhow::ensure!(r.result.is_none(), "lane attempt already finalized");
            anyhow::ensure!(
                kind == Kind::RefusedBeforeStart || r.started,
                "unstarted lane cannot claim a child result"
            );
            anyhow::ensure!(
                kind != Kind::RefusedBeforeStart || !r.started,
                "started lane cannot claim admission refusal"
            );
            if kind == Kind::Pushed {
                anyhow::ensure!(
                    pr.is_some()
                        && head.is_some()
                        && r.initial_head.is_some()
                        && head != r.initial_head.as_deref(),
                    "pushed requires an observed new published head"
                );
            }
            // Informational only: missing/unreadable evidence must not veto a push.
            // trace:TASK-3815 | ai:codex
            if kind == Kind::Pushed {
                let root = self
                    .path
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::parent);
                if let Some(root) = root {
                    r.self_review = match crate::implementer_self_review::enabled(root) {
                        Ok(false) => None,
                        Ok(true) => Some(
                            match crate::implementer_self_review::observed(
                                root,
                                &r.spec,
                                r.created_at,
                            ) {
                                Ok(true) => "recorded",
                                Ok(false) => "missing-comment",
                                Err(_) => "unknown",
                            }
                            .into(),
                        ),
                        Err(_) => Some("unknown".into()),
                    };
                }
            }
            r.result = Some(kind);
            r.reason_code = Some(reason.into());
            r.detail = Some(detail.into());
            r.finished_at = Some(chrono::Utc::now());
            r.untested = untested;
            if pr.is_some() {
                r.pr = pr;
            }
            r.head = head.map(str::to_owned);
        }
        self.persist()
    }

    // Stage enums remain internal; this is the terminal result contract.
    pub(crate) fn finish_outcome(
        &self,
        outcome: &crate::standalone_implementer::Outcome,
        success: bool,
        unshipped: bool,
        untested: bool,
    ) -> Result<Kind> {
        use crate::standalone_implementer::Outcome;
        let initial = self.receipt.borrow().initial_head.clone();
        let (kind, reason, detail, pr, head) = match outcome {
            Outcome::Punted { reason } => {
                (Kind::Punted, "explicit-punt", reason.as_str(), None, None)
            }
            Outcome::Held { .. } => (Kind::Held, "explicit-hold", "manual gate", None, None),
            Outcome::PrOpened {
                pr,
                head: Some(head),
            } if initial.as_deref().is_some_and(|old| old != head) => (
                Kind::Pushed,
                "new-published-head",
                "observed new published head",
                Some(*pr),
                Some(head.as_str()),
            ),
            Outcome::PrOpened {
                pr,
                head: Some(head),
            } if success && !unshipped && initial.as_deref() == Some(head.as_str()) => (
                Kind::NoChangeWithReason,
                "unchanged-published-head",
                "published head unchanged and no pending work",
                Some(*pr),
                Some(head.as_str()),
            ),
            Outcome::NoChange if success => (
                Kind::NoChangeWithReason,
                "no-work-produced",
                "no commits beyond base",
                None,
                None,
            ),
            _ => (
                Kind::FailedAfterStart,
                "no-new-published-head",
                "lane did not publish a new head",
                None,
                None,
            ),
        };
        self.finish(kind, reason, detail, pr, head, untested)?;
        Ok(kind)
    }

    // Cleanup is housekeeping after the publication result, never a punt.
    // trace:BUG-2643 | ai:codex
    pub(crate) fn record_cleanup(&self, tree: &Path, result: Result<()>) -> Result<()> {
        if let Err(error) = result {
            let mut r = self.receipt.borrow_mut();
            r.cleanup_warning = Some(format!("{error:#}"));
            r.retained_tree = Some(tree.to_path_buf());
            drop(r);
            self.persist()?;
        }
        Ok(())
    }

    /// Add why a finished lane stayed unpublished to its recorded detail.
    // trace:BUG-2705 | ai:claude
    pub(crate) fn append_detail(&self, note: &str) -> Result<()> {
        {
            let mut r = self.receipt.borrow_mut();
            r.detail = Some(match r.detail.take() {
                Some(detail) if !detail.is_empty() => format!("{detail}; {note}"),
                _ => note.to_owned(),
            });
        }
        self.persist()
    }

    pub(crate) fn kind(&self) -> Option<Kind> {
        self.receipt.borrow().result
    }

    pub(crate) fn set_branch(&self, branch: &str) -> Result<()> {
        self.receipt.borrow_mut().branch = Some(branch.into());
        self.persist()
    }

    pub(crate) fn is_started(&self) -> bool {
        self.receipt.borrow().started
    }
    pub(crate) fn is_finished(&self) -> bool {
        self.receipt.borrow().result.is_some()
    }

    pub(crate) fn finish_result(&self, result: &Result<()>) -> Result<()> {
        // The child has stopped, including publication-error exits. Preserve
        // its branch before callers can tear down the seat.
        // trace:BUG-2549 | ai:codex
        {
            let r = self.receipt.borrow();
            if r.started {
                if let Some(branch) = &r.branch {
                    let main = self
                        .path
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::parent)
                        .context("lane result has no project root")?;
                    if let Err(error) = crate::lane_recovery::reconcile(main, &r.spec, branch, None)
                    {
                        eprintln!(
                            "warning: lane recovery for {} needs retry: {error:#}",
                            r.spec
                        );
                    }
                }
            }
        }
        if self.receipt.borrow().result.is_some() {
            return self.persist();
        }
        let started = self.receipt.borrow().started;
        let detail = result
            .as_ref()
            .err()
            .map(|e| format!("{e:#}"))
            .unwrap_or_else(|| "no terminal lane outcome recorded".into());
        self.finish(
            if started {
                Kind::FailedAfterStart
            } else {
                Kind::RefusedBeforeStart
            },
            if started {
                "lane-failed"
            } else if result
                .as_ref()
                .is_err_and(|e| crate::lane_disk_deferral::refusal(e).is_some())
            {
                // The spec stays queued for the next admission.
                // trace:BUG-2684 | ai:claude
                "disk-deferred"
            } else {
                "admission-refused"
            },
            &detail,
            None,
            None,
            true,
        )?;
        emit_line(&self.with_retained_seats(self.line()?));
        Ok(())
    }

    // Early exits may have no final SeatState, or may refuse before selecting
    // a lease at all (for example when the branch is already occupied).
    pub(crate) fn with_retained_seats(&self, mut line: String) -> String {
        let Some(main) = self.path.ancestors().nth(3) else {
            return line;
        };
        let trees = if let Some(tree) = self.seat_tree.borrow().as_ref() {
            vec![tree.clone()]
        } else {
            let r = self.receipt.borrow();
            scope_clone_trees(main, &r.spec, r.branch.as_deref())
        };
        let deadline = std::time::Instant::now() + crate::status_prs::CLONE_PROBE_BUDGET;
        for tree in trees {
            if std::time::Instant::now() >= deadline {
                break;
            }
            if !std::fs::symlink_metadata(&tree).is_ok_and(|metadata| metadata.is_dir()) {
                continue;
            }
            if let crate::seat_clone::Probe::Known(facts) =
                crate::seat_clone::probe_until(main, &tree, &[], Some(deadline))
            {
                if !facts.dirty.is_empty() {
                    line = retained_work_line(line, &tree);
                }
            }
        }
        line
    }

    pub(crate) fn line(&self) -> Result<String> {
        let r = self.receipt.borrow();
        let kind = serde_json::to_value(r.result.context("unfinished lane receipt")?)?;
        let review = r
            .self_review
            .as_ref()
            .map(|status| format!(" self_review={status}"))
            .unwrap_or_default();
        // This receipt belongs exclusively to the standalone implementer runner.
        // trace:BUG-2656 | ai:codex
        let line = format!(
            "implementer: {} role=implementer attempt={} started={} reason={} pr={} head={} untested={}{}",
            kind.as_str().unwrap(),
            r.attempt,
            r.started,
            r.reason_code.as_deref().unwrap_or("unknown"),
            r.pr.map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".into()),
            r.head.as_deref().unwrap_or("unknown"),
            r.untested,
            review
        );
        // trace:BUG-2643 | ai:codex
        Ok(match (&r.cleanup_warning, &r.retained_tree) {
            (Some(reason), Some(tree)) => format!(
                "{line} cleanup=warning retained_tree={} cleanup_reason={}",
                tree.display(),
                reason.split_whitespace().collect::<Vec<_>>().join(" ")
            ),
            _ => line,
        })
    }
}

// Clone seats an early refusal may have left for this scope: those on the
// receipt branch, on the scope's canonical branch, or leased for the scope.
// Pickup gates (an occupied canonical branch, a waiting review) can refuse
// before any branch is chosen, so the receipt branch alone cannot name them.
// trace:BUG-2607 | ai:claude
fn scope_clone_trees(main: &Path, spec: &str, branch: Option<&str>) -> Vec<PathBuf> {
    let canonical = crate::merge_hold_cmd::slugify(spec);
    let names_spec = |scope: &str| {
        scope
            .split(|c: char| c == ',' || c.is_whitespace())
            .any(|token| !token.is_empty() && token.eq_ignore_ascii_case(spec))
    };
    let mut trees: Vec<PathBuf> = Vec::new();
    for lease in crate::list_leases(main) {
        if lease.tree_kind != crate::seat_clone::TreeKind::Clone
            || trees.contains(&lease.worktree_path)
        {
            continue;
        }
        let on_branch = !lease.branch.is_empty()
            && (Some(lease.branch.as_str()) == branch
                || (!canonical.is_empty() && lease.branch == canonical));
        if on_branch || names_spec(&lease.scope) {
            trees.push(lease.worktree_path);
        }
    }
    trees
}

/// Print a lane terminal result line. Tests read what the production
/// terminal boundaries emitted through [`take_emitted_lines`].
// trace:BUG-2607 | ai:claude
pub(crate) fn emit_line(line: &str) {
    println!("{line}");
    #[cfg(test)]
    EMITTED.with(|lines| lines.borrow_mut().push(line.to_owned()));
}

#[cfg(test)]
thread_local! {
    static EMITTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn take_emitted_lines() -> Vec<String> {
    EMITTED.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

pub(crate) fn retained_work_line(line: String, tree: &Path) -> String {
    format!(
        "{line} retained: dirty or unpublished work at {}",
        tree.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-3978 | ai:codex
    #[test]
    fn task_3978_no_work_mail_and_doctor_quote_the_terminal_message() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        use crate::standalone_implementer::Outcome;
        let attempt = Attempt::begin(root, "TASK-3978", None).unwrap();
        let brief = root.join("brief with spaces");
        attempt.set_briefs(vec![brief.clone()]);
        attempt.started(123);
        attempt
            .finish_outcome(&Outcome::NoChange, true, false, false)
            .unwrap();
        let log = root.join("events");
        std::fs::write(&log, r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"stopped at branch check"}}"#).unwrap();
        assert_eq!(
            last_message(&log).as_deref(),
            Some("stopped at branch check")
        );
        std::fs::write(&log, r#"{"type":"assistant","message":{"content":[{"type":"text","text":"brief said stop"}]}}"#).unwrap();
        let exe = root.join("aida");
        crate::test_exec::write_executable(&exe, "#!/bin/sh\nprintf '%s\\n' \"$@\" > mail");
        let _exe = crate::kernel::test_aida_exe::set(exe);
        attempt.alert_no_work(root, root, &log).unwrap();
        let mail = std::fs::read_to_string(root.join("mail")).unwrap();
        let now = chrono::Utc::now();
        let findings = recent_no_work(root, now).unwrap();
        assert_eq!(findings.len(), 1);
        let body = &findings[0].summary;
        for expected in ["TASK-3978", brief.to_str().unwrap(), "brief said stop"] {
            assert!(body.contains(expected), "{body}");
        }
        let recipient = attempt.receipt.borrow().dispatcher.clone().unwrap();
        assert!(mail.contains(&format!("--to\n{recipient}\n")));
        assert!(mail.contains(body));
        assert!(recent_no_work(root, now + chrono::Duration::hours(3))
            .unwrap()
            .is_empty());
    }

    // trace:TASK-3815 | ai:codex
    #[test]
    fn task_3815_pushed_receipt_reports_missing_current_comment_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = crate::test_git::git_command()
                .arg("-C")
                .arg(tmp.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        std::fs::create_dir(tmp.path().join(".aida")).unwrap();
        std::fs::write(
            tmp.path().join(".aida/config.toml"),
            "[review]\nimplementer_self_review = true\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["-c", "core.hooksPath=/dev/null", "commit", "-qm", "policy"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        for expected in ["missing-comment", "recorded", "unknown"] {
            let attempt = Attempt::begin(tmp.path(), "TASK-3815", Some("lane")).unwrap();
            attempt
                .bind("TASK-3815", "lane", None, Some("old"))
                .unwrap();
            attempt.started(123);
            let mut store = aida_core::RequirementsStore::new();
            let mut req = aida_core::Requirement::new("self review".into(), String::new());
            req.spec_id = Some("TASK-3815".into());
            if expected == "recorded" {
                req.add_comment(aida_core::Comment::new(
                    "implementer".into(),
                    "## Implementer self-review\nPASS: inspected final diff".into(),
                ));
            }
            store.requirements.push(req);
            std::fs::write(
                tmp.path().join("requirements.yaml"),
                if expected == "unknown" {
                    "invalid: [".into()
                } else {
                    serde_yaml::to_string(&store).unwrap()
                },
            )
            .unwrap();
            attempt
                .finish(Kind::Pushed, "push", "", Some(42), Some("new"), false)
                .unwrap();
            let receipt: Receipt =
                serde_json::from_slice(&std::fs::read(&attempt.path).unwrap()).unwrap();
            assert_eq!(receipt.result, Some(Kind::Pushed));
            assert_eq!(receipt.self_review.as_deref(), Some(expected));
            assert!(attempt
                .line()
                .unwrap()
                .contains(&format!("self_review={expected}")));
        }
    }

    #[test]
    fn story_2690_resolved_head_and_inferred_rework_survive_admission_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        for rework in [false, true] {
            let a = Attempt::begin(tmp.path(), "queue-head", None).unwrap();
            a.resolve_scope("STORY-2690", None, None).unwrap();
            if rework {
                a.resolve_scope("STORY-2690", Some("existing-rework"), Some(42))
                    .unwrap();
            }
            a.finish_result(&Err(anyhow::anyhow!("operator hold or occupancy refusal")))
                .unwrap();
            let r: Receipt = serde_json::from_slice(&std::fs::read(&a.path).unwrap()).unwrap();
            assert_eq!(r.spec, "STORY-2690");
            assert_eq!(r.branch.as_deref(), rework.then_some("existing-rework"));
            assert_eq!(r.pr, rework.then_some(42));
            assert_eq!(r.result, Some(Kind::RefusedBeforeStart));
        }
    }

    #[test]
    fn story_2690_reviewer_route_discards_provisional_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Attempt::begin(tmp.path(), "PR-42", None).unwrap();
        let path = a.path.clone();
        a.discard().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn story_2690_admission_and_spawn_failures_are_distinct_and_durable() {
        let tmp = tempfile::tempdir().unwrap();
        for started in [false, true] {
            let a = Attempt::begin(tmp.path(), "STORY-test", Some("work")).unwrap();
            if started {
                a.started(123);
            }
            a.finish_result(&Err(anyhow::anyhow!("injected failure")))
                .unwrap();
            let r: Receipt = serde_json::from_slice(&std::fs::read(&a.path).unwrap()).unwrap();
            assert_eq!(r.started, started);
            assert_eq!(
                r.result,
                Some(if started {
                    Kind::FailedAfterStart
                } else {
                    Kind::RefusedBeforeStart
                })
            );
            assert!(r.finished_at.is_some());
        }
    }

    #[test]
    fn story_2690_existing_pr_is_not_a_push_and_explicit_signals_survive_error_finalization() {
        let tmp = tempfile::tempdir().unwrap();
        for kind in [
            Kind::Pushed,
            Kind::Punted,
            Kind::Held,
            Kind::NoChangeWithReason,
        ] {
            let a = Attempt::begin(tmp.path(), "STORY-test", Some("work")).unwrap();
            a.bind("STORY-test", "work", Some(&(42, Some("old".into()))), None)
                .unwrap();
            a.started(123);
            if kind == Kind::Pushed {
                assert!(a
                    .finish(kind, "push", "", Some(42), Some("old"), false)
                    .is_err());
            }
            a.finish(kind, "test", "reason", Some(42), Some("new"), false)
                .unwrap();
            a.finish_result(&Err(anyhow::anyhow!("later error")))
                .unwrap();
            assert_eq!(a.receipt.borrow().result, Some(kind));
        }
    }
    #[test]
    fn story_2690_stage_results_require_new_head_and_preserve_vetoes() {
        use crate::standalone_implementer::Outcome;
        let tmp = tempfile::tempdir().unwrap();
        for (outcome, success, unshipped, expected) in [
            (
                Outcome::PrOpened {
                    pr: 42,
                    head: Some("old".into()),
                },
                true,
                false,
                Kind::NoChangeWithReason,
            ),
            (
                Outcome::PrOpened {
                    pr: 42,
                    head: Some("old".into()),
                },
                true,
                true,
                Kind::FailedAfterStart,
            ),
            (
                Outcome::PrOpened {
                    pr: 42,
                    head: Some("new".into()),
                },
                true,
                false,
                Kind::Pushed,
            ),
            (
                Outcome::PrOpened { pr: 42, head: None },
                true,
                false,
                Kind::FailedAfterStart,
            ),
            (Outcome::NoChange, false, false, Kind::FailedAfterStart),
            (Outcome::NoPr, false, false, Kind::FailedAfterStart),
            (
                Outcome::Punted {
                    reason: "manual decision".into(),
                },
                false,
                true,
                Kind::Punted,
            ),
            (
                Outcome::Held {
                    branch: "work".into(),
                },
                false,
                true,
                Kind::Held,
            ),
        ] {
            let a = Attempt::begin(tmp.path(), "STORY-test", Some("work")).unwrap();
            a.bind("STORY-test", "work", None, Some("old")).unwrap();
            a.started(123);
            assert_eq!(
                a.finish_outcome(&outcome, success, unshipped, false)
                    .unwrap(),
                expected
            );
            // trace:BUG-2656 | ai:codex
            let line = a.line().unwrap();
            assert_eq!(
                line.split_whitespace().nth(2),
                Some("role=implementer"),
                "{line}"
            );
            let persisted: Receipt =
                serde_json::from_slice(&std::fs::read(&a.path).unwrap()).unwrap();
            assert_eq!(persisted.result, Some(expected));
        }
    }
}

// trace:TASK-3978 | ai:codex
fn last_message(log: &Path) -> Option<String> {
    let events = crate::vendor_outage::tail_events(log)?;
    events.iter().rev().find_map(|v| {
        let text = match v["type"].as_str()? {
            "event_msg" if v["payload"]["type"] == "task_complete" => {
                v["payload"]["last_agent_message"].as_str()?.to_owned()
            }
            "item.completed" if v["item"]["type"] == "agent_message" => {
                v["item"]["text"].as_str()?.to_owned()
            }
            "assistant" => v["message"]["content"]
                .as_array()?
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => return None,
        };
        (!text.trim().is_empty()).then(|| text.chars().take(4000).collect())
    })
}

pub(crate) fn recent_no_work(
    root: &Path,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<crate::doctor_root::DoctorFinding>> {
    use crate::gate::dispatch_io::read_bounded_regular_file;
    let dir = crate::main_worktree_root_from(root).join(".aida/lane-results");
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let cutoff = now - chrono::Duration::hours(2);
    let mut findings = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            meta => meta?,
        };
        if chrono::DateTime::<chrono::Utc>::from(meta.modified()?) < cutoff {
            continue;
        }
        let data = match read_bounded_regular_file(&path, 1024 * 1024, false) {
            Err(_) if !path.try_exists()? => continue, // discarded provisional receipt
            data => data?,
        };
        let r: Receipt =
            serde_json::from_slice(&data).with_context(|| format!("reading {}", path.display()))?;
        if r.reason_code.as_deref() == Some("no-work-produced")
            && r.finished_at.is_some_and(|at| at >= cutoff && at <= now)
        {
            findings.push(crate::doctor_root::DoctorFinding {
                category: "no-work-produced".into(),
                id: r.spec,
                summary: r.detail.unwrap_or_default(),
                action: "Review the dispatch brief".into(),
                safe_heal: false,
            });
        }
    }
    Ok(findings)
}
