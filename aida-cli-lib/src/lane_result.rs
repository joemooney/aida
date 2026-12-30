//! Host-owned admission-through-publication receipts. An absent terminal result
//! means interrupted/unfinished, never a claimed successful launch.
// trace:STORY-2690 | ai:codex
use crate::mailbox_cmd::{MailboxCaller, MailboxTarget};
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
    // trace:BUG-3105 | ai:codex
    Kept,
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
    // Normalised refusal reason this receipt mailed. trace:STORY-2690 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal_notice: Option<String>,
}

pub(crate) struct Attempt {
    // trace:BUG-3105 | ai:codex
    pub(crate) no_publish: std::cell::Cell<bool>,
    path: PathBuf,
    receipt: RefCell<Receipt>,
    start_error: RefCell<Option<String>>,
    seat_tree: RefCell<Option<PathBuf>>,
    report_destination: Option<String>,
}

impl Attempt {
    pub(crate) fn begin(main: &Path, spec: &str, branch: Option<&str>) -> Result<Self> {
        Self::begin_with_report_to(main, spec, branch, None)
    }

    // trace:TASK-3978 | ai:codex
    pub(crate) fn begin_with_report_to(
        main: &Path,
        spec: &str,
        branch: Option<&str>,
        report_to: Option<String>,
    ) -> Result<Self> {
        let id = uuid::Uuid::new_v4();
        let main = crate::main_worktree_root_from(main);
        let report_destination = report_to
            .as_deref()
            .map(|address| -> Result<String> {
                if !address.starts_with("seat:") {
                    return Ok(format!("{address:?}"));
                }
                let resolved = crate::mailbox_resolver::RecipientDirectory::load(
                    &main,
                    &main.join(".aida-store"),
                )
                .context("--report-to could not read the recipient directory")?
                .resolve_report_seat(address)?;
                Ok(if resolved.address == address {
                    format!("{address:?} on this host")
                } else {
                    format!("role {:?}", resolved.address)
                })
            })
            .transpose()?;
        let attempt = Self {
            no_publish: Default::default(),
            report_destination,
            path: main.join(".aida/lane-results").join(format!("{id}.json")),
            receipt: RefCell::new(Receipt {
                version: 1,
                dispatcher: report_to.or_else(|| {
                    dispatch_inbox(&main, &crate::collect_mail_identity_facts_in(Some(&main)))
                }),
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
                refusal_notice: None,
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

    pub(crate) fn alert_no_work(&self, main: &Path, quote: Option<&str>) -> Result<()> {
        let mut receipt = self.receipt.borrow_mut();
        let brief = if receipt.briefs.is_empty() {
            "(none supplied)".into()
        } else {
            receipt
                .briefs
                .iter()
                .map(|path| format!("{:?}", path.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let quote = quote.unwrap_or("unavailable");
        let body = format!(
            "{} produced no work. Brief: {brief}. Last agent message: {quote}",
            receipt.spec
        );
        receipt.detail = Some(body.clone());
        drop(receipt);
        let recovery = format!("no-work alert receipt: {}", self.path.display());
        if let Err(error) = self.persist() {
            eprintln!("could not update {recovery}: {error:#}");
        }
        self.notify_dispatcher(main, "Lane produced no work", body, recovery)
    }

    // One notice per (spec, normalised refusal reason): the earlier receipt
    // that sent it is the dedupe record. trace:STORY-2690 | ai:claude
    fn alert_refused(&self) -> Result<()> {
        let main = self
            .path
            .ancestors()
            .nth(3)
            .context("lane result has no root")?;
        let (spec, key, detail) = {
            let r = self.receipt.borrow();
            let detail = r.detail.clone().unwrap_or_default();
            let code = r.reason_code.clone().unwrap_or_default();
            (
                r.spec.clone(),
                format!("{code}: {}", refusal_key(&detail)),
                detail,
            )
        };
        let dir = self.path.parent().context("lane result has no directory")?;
        for entry in std::fs::read_dir(dir)?.flatten() {
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            if serde_json::from_slice::<Receipt>(&data)
                .is_ok_and(|r| r.spec == spec && r.refusal_notice.as_deref() == Some(key.as_str()))
            {
                return Ok(());
            }
        }
        let body = format!(
            "{spec} was refused before its lane started: {detail}. \
             Later refusals of {spec} for the same reason will not be mailed."
        );
        let recovery = format!("refusal receipt: {}", self.path.display());
        self.notify_dispatcher(main, "Lane refused before start", body, recovery)?;
        self.receipt.borrow_mut().refusal_notice = Some(key);
        self.persist()
    }

    fn notify_dispatcher(
        &self,
        main: &Path,
        subject: &str,
        body: String,
        recovery: String,
    ) -> Result<()> {
        let recipient = self.receipt.borrow().dispatcher.clone();
        // The attempt receipt is the host recovery record if no personal inbox
        // could be verified or the mailbox storage itself cannot be written.
        let to = recipient
            .context("no verified dispatch inbox")
            .with_context(|| recovery.clone())?;
        let queue_for_role = to.starts_with("seat:");
        // Keep the explicit person address through recipient resolution and
        // give personal alerts a sender distinct from the launching operator.
        let from = to
            .starts_with("person:")
            .then(|| "[aida lane launcher]".to_owned());
        crate::mailbox_cmd::handle_mailbox_command(
            &crate::cli::MailboxCommand::Send {
                to: Some(to),
                broadcast: false,
                body: Some(body),
                subject: Some(subject.into()),
                body_file: None,
                stdin: false,
                thread: None,
                in_reply_to: None,
                from,
                urgent: false,
                intent: "fyi".into(),
                relayed_from: None,
                allow_second_person: true,
                queue_for_role,
            },
            MailboxTarget(
                &main.join(".aida-store"),
                MailboxCaller::Lane {
                    explicit_report_to: self.has_report_destination(),
                },
            ),
        )
        .context(recovery)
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

    pub(crate) fn has_report_destination(&self) -> bool {
        self.report_destination.is_some()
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
            if let Some(destination) = &self.report_destination {
                eprintln!("Lane no-work alerts will go to {destination}");
            }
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
            // trace:BUG-3105 | ai:codex
            Outcome::Kept => {
                let kind = success
                    .then_some(Kind::Kept)
                    .unwrap_or(Kind::FailedAfterStart);
                (kind, "no-publish", "kept, not published", None, None)
            }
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
    pub(crate) fn record_cleanup(&self, tree: Option<&Path>, result: Result<()>) -> Result<()> {
        if let Err(error) = result {
            let mut r = self.receipt.borrow_mut();
            r.cleanup_warning = Some(format!("{error:#}"));
            r.retained_tree = tree.map(Path::to_path_buf);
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
            // trace:BUG-3105 | ai:codex
            if r.started && !self.no_publish.get() {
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
        if !started {
            if let Err(error) = self.alert_refused() {
                eprintln!("could not deliver refusal notice: {error:#}");
            }
        }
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
            (Some(reason), None) => format!(
                "{line} cleanup=warning cleanup_reason={}",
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
    fn task_3978_explicit_remote_seat_receives_one_no_work_alert() {
        use crate::mailbox_view::{ack_displayed, explicit_limits, read_own_mail, unbound_facts};
        use crate::standalone_implementer::{finish_attempt, Outcome};
        use aida_core::mailbox_logical::ResolvedAudience;
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_TEST_HOME", tmp.path().to_str().unwrap()),
            ("AIDA_MAILBOX_AUTOSYNC", "1"),
        ]);
        let root = &tmp.path().join("sender");
        let remote = &tmp.path().join("reader");
        let sender_store = root.join(".aida-store");
        let reader_store = remote.join(".aida-store");
        let git = |path: &Path, args: &[&str]| {
            let out = crate::test_git::git_command()
                .arg("-C")
                .arg(path)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        git(tmp.path(), &["init", "--bare", "-b", "main", "hub.git"]);
        for (tree, name) in [(root, "sender"), (remote, "reader")] {
            git(tmp.path(), &["clone", "hub.git", name]);
            aida_core::git_ops::configure_user(tree, "Test", "test@example.com").unwrap();
            if tree == root {
                git(tree, &["commit", "--allow-empty", "-m", "seed"]);
                git(tree, &["push", "origin", "main", "main:aida-store"]);
            }
            git(
                tree,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "aida-store",
                    ".aida-store",
                    "origin/aida-store",
                ],
            );
        }

        let address = report_address(root, "seat:product").unwrap();
        let begin =
            || Attempt::begin_with_report_to(root, "TASK-3978", None, Some(address.clone()));
        let error = begin().err().expect("no product role").to_string();
        assert!(
            error.contains("person:product") && error.contains("aida role scaffold"),
            "{error}"
        );
        assert!(!root.join(".aida").exists());
        crate::role::scaffold_starter_roles(root).unwrap();
        let attempt = begin().unwrap();
        assert_eq!(
            attempt.report_destination.as_deref(),
            Some("role \"product\"")
        );
        let brief = root.join("pickup brief.md");
        attempt.set_briefs(vec![brief.clone()]);
        attempt.started(123);
        let quote = RefCell::new(Some("\"stopped at the brief\"".into()));
        let finish = || {
            finish_attempt(
                &attempt,
                root,
                &Outcome::NoChange,
                true,
                false,
                false,
                &quote,
            )
        };
        assert_eq!(finish().unwrap(), Kind::NoChangeWithReason);
        assert!(finish().is_err());

        crate::store_push_pull::handle_push_command(&sender_store, false, true, None, false, true)
            .unwrap();
        crate::store_push_pull::handle_pull_command(&reader_store, false, true, true, false, false)
            .unwrap();
        drop(_env);
        let view = |role| {
            let audience = ResolvedAudience::from_facts(&unbound_facts("reader", Some(role), None));
            read_own_mail(remote, &reader_store, &audience, &explicit_limits())
        };
        let product = view("product");
        assert!(!product.is_partial(), "{:?}", product.coverage());
        assert_eq!(
            product.unread().len(),
            1,
            "product reader in the second clone"
        );
        assert_eq!(product.records().len(), 1);
        assert!(view("implementer").records().is_empty());
        ack_displayed(remote, &product, &[&product.records()[0]]).unwrap();
        assert!(view("product").unread().is_empty());

        let messages = crate::mailbox_store::read_local_messages(root).unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        let message = &messages[0];
        assert_eq!(
            message.to,
            aida_core::mailbox::Recipient::Agent("product".into())
        );
        for text in ["TASK-3978", brief.to_str().unwrap(), "stopped at the brief"] {
            assert!(message.body.contains(text), "{}", message.body);
        }
        let persisted = crate::mailbox_store::mailbox_dir(root)
            .join(".deliveries")
            .join(format!("{}.json", message.id));
        let sidecar = aida_core::mailbox_delivery::DeliverySidecar::parse(
            &std::fs::read(persisted).unwrap(),
            &message.id,
        )
        .unwrap();
        assert_eq!(sidecar.queued_ids().count(), 1);
        // F2 (BUG-2984): local seatless `product` (default seat only) keeps
        // bare-role fallback so the second clone still sees the alert.
        // trace:BUG-2984 | ai:antigravity
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_TEST_HOME", tmp.path().to_str().unwrap()),
            ("AIDA_MAILBOX_AUTOSYNC", "1"),
        ]);
        let agents = crate::agent_registry::agents_dir(root);
        std::fs::create_dir_all(&agents).unwrap();
        let pid = aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
        std::fs::write(
            agents.join("holder.toml"),
            format!(
                "id='holder'\nagent_type='codex'\npid={}\npid_start='{}'\npid_namespace={}\n\
                 role='product'\nstarted_at='2026-10-20T00:00:00Z'\n\
                 last_active_at='2026-10-20T00:00:00Z'\nworktree_path='{}'\nsource='agent-launcher'\n",
                pid.pid, pid.legacy().start, pid.pidns_inode, root.display(),
            ),
        )
        .unwrap();
        let a2 = Attempt::begin_with_report_to(root, "BUG-2984", None, Some(address)).unwrap();
        assert_eq!(a2.report_destination.as_deref(), Some("role \"product\""));
        a2.started(124);
        finish_attempt(
            &a2,
            root,
            &Outcome::NoChange,
            true,
            false,
            false,
            &RefCell::new(None),
        )
        .unwrap();
        crate::store_push_pull::handle_push_command(&sender_store, false, true, None, false, true)
            .unwrap();
        crate::store_push_pull::handle_pull_command(&reader_store, false, true, true, false, false)
            .unwrap();
        drop(_env);
        let p2 = view("product");
        assert_eq!(p2.unread().len(), 1);
        assert_eq!(
            p2.unread()[0].to,
            aida_core::mailbox::Recipient::Agent("product".into())
        );
    }

    #[test]
    fn task_3978_report_seat_changes_between_pickup_and_exit() {
        use crate::standalone_implementer::{finish_attempt, Outcome};
        if let Some(output) = crate::test_env::run_path_isolated_test_output() {
            let warnings = String::from_utf8_lossy(&output.stderr);
            assert!(warnings.contains("queued for seat:implementer; nobody may read it"));
            assert!(warnings.contains("queued for seat:product; nobody may read it"));
            assert!(warnings.contains("recipient registry could not be read completely"));
            assert!(warnings.contains("could not deliver no-work alert"));
            assert!(!warnings.contains("queued for seat:advisor"));
            assert!(!warnings.contains("queued for 'seat:advisor'"));
            return;
        }
        for (name, after_pickup, destination) in [
            ("product", "held", "seat:product"),
            ("product", "left", "product"),
            ("implementer", "left", "seat:implementer"),
            ("product", "unreadable", "seat:product"),
            ("product", "damaged", "seat:product"),
            ("advisor", "write-failure", "seat:advisor"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let _env =
                crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_HOME", root.to_str().unwrap())]);
            crate::role::scaffold_starter_roles(root).unwrap();
            let begin = |seat| {
                Attempt::begin_with_report_to(root, "TASK-3978", None, Some(format!("seat:{seat}")))
            };
            for invalid in ["missing", "implementer"] {
                assert!(begin(invalid).is_err());
                assert!(!root.join(".aida/lane-results").exists());
            }
            let agents = crate::agent_registry::agents_dir(root);
            std::fs::write(&agents, "").unwrap();
            assert!(begin(name)
                .err()
                .unwrap()
                .to_string()
                .contains("recipient directory"));
            assert!(!root.join(".aida/lane-results").exists());
            std::fs::remove_file(&agents).unwrap();
            std::fs::create_dir(&agents).unwrap();
            let holder = agents.join("holder.toml");
            std::fs::write(&holder, "[").unwrap();
            let error = begin(name).err().unwrap().to_string();
            assert!(error.contains("could not be read completely"), "{error}");
            assert!(error.contains("holder.toml"), "{error}");
            assert!(!root.join(".aida/lane-results").exists());
            if after_pickup == "held" {
                std::fs::write(agents.join("unrelated.toml"), "[").unwrap();
            }
            let identity =
                aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
            std::fs::write(&holder, format!(
                "id = 'holder'\nagent_type = 'codex'\npid = {}\npid_start = '{}'\npid_namespace = {}\nseat = '{name}'\nstarted_at = '2026-10-20T00:00:00Z'\nlast_active_at = '2026-10-20T00:00:00Z'\nworktree_path = '{}'\nsource = 'agent-launcher'\n",
                identity.pid, identity.legacy().start, identity.pidns_inode, root.display(),
            )).unwrap();
            let attempt = begin(name).unwrap();
            assert_eq!(
                attempt.report_destination.as_deref(),
                Some(format!("\"seat:{name}\" on this host").as_str())
            );
            attempt.started(123);
            if after_pickup != "held" {
                std::fs::remove_file(&holder).unwrap();
            }
            if after_pickup == "unreadable" {
                std::fs::remove_dir(&agents).unwrap();
                std::fs::write(agents, "").unwrap();
            }
            if matches!(after_pickup, "damaged" | "write-failure") {
                std::fs::write(&holder, "[").unwrap();
            }
            if after_pickup == "write-failure" {
                std::fs::write(crate::mailbox_store::mailbox_dir(root), "").unwrap();
            }
            finish_attempt(
                &attempt,
                root,
                &Outcome::NoChange,
                true,
                false,
                false,
                &RefCell::new(None),
            )
            .unwrap();
            if after_pickup == "write-failure" {
                continue;
            }
            let messages = crate::mailbox_store::read_local_messages(root).unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(
                messages[0].to,
                aida_core::mailbox::Recipient::Agent(destination.into())
            );
        }
    }

    // trace:TASK-3978 | ai:codex
    #[test]
    fn task_3978_explicit_report_to_overrides_derived_dispatcher() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let registry = root.join(".aida-store/registry");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("team.toml"),
            "[members]\noperator = []\nproduct = []\n",
        )
        .unwrap();
        let _env =
            crate::test_env::AgentSessionIsolation::apply(&[("AIDA_USER", Some("operator"))]);
        let stored = |attempt: Attempt| {
            serde_json::from_slice::<Receipt>(&std::fs::read(attempt.path).unwrap())
                .unwrap()
                .dispatcher
        };
        assert_eq!(
            stored(Attempt::begin(root, "TASK-3978", None).unwrap()).as_deref(),
            Some("person:operator")
        );
        let address = report_address(root, "person:Product").unwrap();
        let explicit =
            Attempt::begin_with_report_to(root, "TASK-3978", None, Some(address)).unwrap();
        assert_eq!(stored(explicit).as_deref(), Some("person:product"));
    }

    // trace:TASK-3978 | ai:codex
    #[test]
    fn task_3978_invalid_report_to_refuses_before_setup_and_requires_no_human() {
        let command = "aida queue work TASK-3978 --report-to";
        let error = crate::TEST_CLI
            .try_parse_from(command.split_whitespace().chain(["seat:product"]))
            .unwrap_err();
        assert!(error.to_string().contains("--no-human"));

        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join(".aida-store");
        let storage = crate::Storage::new(&store);
        let cli = crate::TEST_CLI
            .try_parse_from(
                "aida queue work PR-5479 --role reviewer --no-human --report-to seat:product"
                    .split_whitespace(),
            )
            .unwrap();
        let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
        let error =
            crate::queue_cmd::handle_queue_command(&args.inner, &storage, &store).unwrap_err();
        assert!(error
            .to_string()
            .contains("standalone headless implementer"));
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
        for address in "product role:product * seat: seat:K person:missing".split_whitespace() {
            let cli = crate::TEST_CLI
                .try_parse_from(command.split_whitespace().chain([address, "--no-human"]))
                .unwrap();
            let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
            let error =
                crate::queue_cmd::handle_queue_command(&args.inner, &storage, &store).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("seat:<name> or a known person:<name>"),
                "{error:#}"
            );
            assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
        }
    }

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
        use aida_core::mailbox_identity::{
            IdentityEnv, MailIdentityFacts, SessionBinding, SessionBindingFacts,
        };
        let row = crate::agent_registry::registry_path(root, "dispatcher");
        std::fs::create_dir_all(row.parent().unwrap()).unwrap();
        let identity = aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
        let live_row = format!(
            "id = 'dispatcher'\nagent_type = 'codex'\npid = {}\npid_start = '{}'\npid_namespace = {}\nname = 'dispatcher'\nseat = 'dispatch'\nrole = 'advisor'\nstarted_at = '2026-10-20T00:00:00Z'\nlast_active_at = '2026-10-20T00:00:00Z'\nworktree_path = '{}'\nsource = 'agent-launcher'\n",
            identity.pid, identity.legacy().start, identity.pidns_inode, root.display(),
        );
        std::fs::write(&row, &live_row).unwrap();
        let env = IdentityEnv::observed();
        let binding = SessionBinding::Bound(SessionBindingFacts::verify(&row, &env).unwrap());
        let facts = MailIdentityFacts::observed(binding, &Default::default(), env);
        let recipient = dispatch_inbox(root, &facts);
        assert_eq!(recipient.as_deref(), Some("seat:dispatch"));
        attempt.receipt.borrow_mut().dispatcher = recipient;
        std::fs::write(
            &row,
            format!("{live_row}ended_at = '2026-10-20T00:00:00Z'\n"),
        )
        .unwrap();

        let directory =
            crate::mailbox_resolver::RecipientDirectory::load(root, &root.join(".aida-store"))
                .unwrap();
        assert!(directory.resolve_send("seat:dispatch", false).is_err());
        let log = root.join("events");
        std::fs::write(
            &log,
            concat!(
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"brief said stop\u0000\u001b[2J"}]}}"#,
                "\n",
                r#"{"type":"result","subtype":"success"}"#,
            ),
        ).unwrap();
        let quote = crate::vendors::terminal_quote::capture(
            aida_core::vendors::LaunchVendor::Claude,
            &log,
            root,
            None,
            chrono::Utc::now(),
        )
        .unwrap();
        let terminal_quote = RefCell::new(Some(quote));
        let settle = || {
            crate::standalone_implementer::finish_attempt(
                &attempt,
                root,
                &Outcome::NoChange,
                true,
                false,
                false,
                &terminal_quote,
            )
        };
        assert_eq!(settle().unwrap(), Kind::NoChangeWithReason);
        assert!(
            settle().is_err(),
            "a finalized exit cannot send another alert"
        );
        let messages = crate::mailbox_store::read_local_messages(root).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].to,
            aida_core::mailbox::Recipient::Agent("seat:dispatch".into())
        );
        let id = &messages[0].id;
        let persisted = crate::mailbox_store::mailbox_dir(root)
            .join(".deliveries")
            .join(format!("{id}.json"));
        let sidecar = aida_core::mailbox_delivery::DeliverySidecar::parse(
            &std::fs::read(persisted).unwrap(),
            id,
        )
        .unwrap();
        assert_eq!(sidecar.queued_ids().count(), 1);
        assert_eq!(
            sidecar.deliveries[0].cohort.as_ref().unwrap().role,
            "seat:dispatch"
        );

        let now = chrono::Utc::now();
        let findings = recent_no_work(root, now).unwrap();
        assert_eq!(findings.len(), 1);
        let body = &findings[0].summary;
        for expected in ["TASK-3978", brief.to_str().unwrap(), "brief said stop"] {
            assert!(body.contains(expected), "{body}");
        }
        assert_eq!(&messages[0].body, body);
        assert!(!body.chars().any(char::is_control));
        assert!(body.contains(r#"Last agent message: "brief said stop\0"#));
        assert!(recent_no_work(root, now + chrono::Duration::hours(3))
            .unwrap()
            .is_empty());
    }

    // trace:TASK-3978 | ai:codex
    #[test]
    fn task_3978_mailbox_write_failure_preserves_no_work_exit() {
        use crate::standalone_implementer::{finish_attempt, Outcome};

        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let store = root.join(".aida-store");
        std::fs::create_dir_all(store.join("registry")).unwrap();
        std::fs::write(
            store.join("registry/team.toml"),
            "[members]\nAdvisor = []\n",
        )
        .unwrap();
        let attempt = Attempt::begin(root, "TASK-3978", None).unwrap();
        attempt.receipt.borrow_mut().dispatcher = Some("person:advisor".into());
        attempt.started(123);
        let mailbox = crate::mailbox_store::mailbox_dir(root);
        std::fs::write(&mailbox, "not a directory").unwrap();

        let quote = RefCell::new(None);
        assert_eq!(
            finish_attempt(
                &attempt,
                root,
                &Outcome::NoChange,
                true,
                false,
                false,
                &quote
            )
            .unwrap(),
            Kind::NoChangeWithReason,
        );
        assert!(attempt.line().unwrap().contains("reason=no-work-produced"));
        let receipt: Receipt =
            serde_json::from_slice(&std::fs::read(attempt.path).unwrap()).unwrap();
        assert_eq!(receipt.result, Some(Kind::NoChangeWithReason));
        assert!(receipt
            .detail
            .unwrap()
            .ends_with("Last agent message: unavailable"));
        assert_eq!(std::fs::read_to_string(mailbox).unwrap(), "not a directory");
    }

    #[test]
    fn task_3978_unseated_enrolled_operator_sees_unread_alert() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = root.join(".aida-store");
        std::fs::create_dir_all(store.join("registry")).unwrap();
        std::fs::write(
            store.join("registry/team.toml"),
            "[members]\nAdvisor = []\n",
        )
        .unwrap();
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_USER", Some("aDviSor")),
            ("AIDA_SESSION_ROLE", None),
            ("AIDA_ROTATION_SEAT", None),
        ]);
        let attempt = Attempt::begin(root, "TASK-3978", None).unwrap();
        assert_eq!(
            attempt.receipt.borrow().dispatcher.as_deref(),
            Some("person:advisor"),
        );
        attempt.started(123);
        std::fs::create_dir(attempt.path.with_extension("pending")).unwrap();
        let quote = RefCell::new(Some(r#""stopped here""#.into()));
        let settle = || {
            crate::standalone_implementer::finish_attempt(
                &attempt,
                root,
                &crate::standalone_implementer::Outcome::NoChange,
                true,
                false,
                false,
                &quote,
            )
        };
        let error = settle().unwrap_err();
        let error = error.downcast::<std::io::Error>().unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::EISDIR));
        let messages = crate::mailbox_store::read_local_messages(root).unwrap();
        let [message] = messages.as_slice() else {
            panic!("expected one alert, got {}", messages.len());
        };
        assert_eq!(
            message.to,
            aida_core::mailbox::Recipient::Agent("person:advisor".into())
        );
        assert!(message
            .body
            .ends_with(r#"Last agent message: "stopped here""#));
        assert_eq!(
            settle().unwrap_err().to_string(),
            "lane attempt already finalized"
        );
        assert_eq!(
            crate::mailbox_store::read_local_messages(root)
                .unwrap()
                .len(),
            1
        );
        let receipts = || crate::mailbox_store::read_receipts(root, "person:advisor");
        assert!(!receipts().contains_key(&message.id));
        crate::mailbox_cmd::handle_mailbox_command(
            &crate::cli::MailboxCommand::Inbox {
                agent: None,
                all: false,
                archived: false,
                peek: false,
                unread: true,
                recent_read_tail: 0,
                no_limit: false,
            },
            &store,
        )
        .unwrap();
        assert!(receipts().contains_key(&message.id));
        drop(_env);
        let _env = crate::test_env::AgentSessionIsolation::apply(&[
            ("AIDA_USER", Some("other-reader")),
            ("AIDA_SESSION_ROLE", Some("advisor")),
        ]);
        let audience = crate::mailbox_view::own_audience();
        assert!(audience.shared_keys().iter().any(|key| key == "advisor"));
        assert!(audience.matching_keys(message).is_empty());
    }

    #[test]
    fn task_3978_unseated_role_never_receives_the_alert_as_a_cohort() {
        use aida_core::mailbox_identity::{IdentityEnv, MailIdentityFacts, SessionBinding};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_USER", Some("unenrolled-dispatcher")),
            ("AIDA_SESSION_ROLE", Some("advisor")),
            ("AIDA_ROTATION_SEAT", Some("foreign-seat")),
        ]);
        // Both addresses could name other sessions' inboxes.
        std::fs::create_dir_all(root.join(".aida/handoff/foreign-seat")).unwrap();
        let facts = MailIdentityFacts::observed(
            SessionBinding::Unbound,
            &Default::default(),
            IdentityEnv::observed(),
        );
        let attempt = Attempt::begin(root, "TASK-3978", None).unwrap();
        let recipient = dispatch_inbox(root, &facts);
        assert!(recipient.is_none());
        attempt.receipt.borrow_mut().dispatcher = recipient;
        let error = attempt.alert_no_work(root, None).unwrap_err();
        assert!(format!("{error:#}").contains("no verified dispatch inbox"));
        assert!(crate::mailbox_store::read_local_messages(root)
            .unwrap()
            .is_empty());
        let receipt: Receipt =
            serde_json::from_slice(&std::fs::read(attempt.path).unwrap()).unwrap();
        assert!(receipt
            .detail
            .unwrap()
            .ends_with("Last agent message: unavailable"));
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

    // trace:STORY-2690 | ai:claude
    #[test]
    fn story_2690_identical_refusals_send_the_dispatcher_one_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = root.join(".aida-store");
        std::fs::create_dir_all(store.join("registry")).unwrap();
        std::fs::write(
            store.join("registry/team.toml"),
            "[members]\nAdvisor = []\n",
        )
        .unwrap();
        let refuse = |reason: &str| {
            let attempt = Attempt::begin(root, "STORY-2690", None).unwrap();
            attempt.receipt.borrow_mut().dispatcher = Some("person:advisor".into());
            attempt
                .finish_result(&Err(anyhow::anyhow!("{reason}")))
                .unwrap();
            assert_eq!(attempt.kind(), Some(Kind::RefusedBeforeStart));
            crate::mailbox_store::read_local_messages(root).unwrap()
        };
        let held = "spec is claimed by lease 0193a7c2-5d1e-7f00-9b3a-2c4d5e6f7a8b \
                    (pid 41872, claim c0ffee12) since 2026-12-12T03:01:09Z";
        assert_eq!(refuse(held).len(), 1, "the first refusal is announced");
        let again = "spec is claimed by lease 0193a7d9-0a2b-7c11-8e4f-9a8b7c6d5e4f \
                     (pid 52013, claim beefcafe) since 2026-12-12T03:17:44Z";
        assert_eq!(refuse(again).len(), 1, "an identical refusal stays quiet");
        let messages = refuse("operator hold: inspect the branch first");
        assert_eq!(messages.len(), 2, "a different reason is announced");
        for message in &messages {
            assert_eq!(
                message.subject.as_deref(),
                Some("Lane refused before start")
            );
            assert!(message.body.contains("STORY-2690"), "{}", message.body);
        }
        assert!(messages.iter().any(|m| m.body.contains("operator hold")));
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
pub(crate) fn report_address(root: &Path, address: &str) -> Result<String> {
    let invalid = "--report-to requires seat:<name> or a known person:<name>";
    let address = address.trim();
    let (kind, name) = address.split_once(':').context(invalid)?;
    if kind.eq_ignore_ascii_case("seat") {
        return aida_core::mailbox_identity::seat_address(name).context(invalid);
    }
    anyhow::ensure!(
        kind.eq_ignore_ascii_case("person") && !name.is_empty(),
        "{invalid}"
    );
    let address = address.to_lowercase();
    let root = crate::main_worktree_root_from(root);
    crate::mailbox_resolver::RecipientDirectory::load(&root, &root.join(".aida-store"))?
        .resolve_send(&address, false)
        .context(invalid)?;
    Ok(address)
}

// trace:TASK-3978 | ai:codex
pub(crate) fn dispatch_inbox(
    main: &Path,
    facts: &aida_core::mailbox_identity::MailIdentityFacts,
) -> Option<String> {
    use aida_core::mailbox_identity::{classified_identities, seat_address, IdentityClass};

    let store = main.join(".aida-store");
    let directory = crate::mailbox_resolver::RecipientDirectory::load(main, &store).ok()?;
    if facts.own_handle().is_some() {
        if let Some(seat) = facts.seat().and_then(seat_address) {
            if directory.resolve_send(&seat, true).is_ok() {
                return Some(seat);
            }
        }
    }
    // Check the catalog through the explicit person namespace. A session's
    // role, vendor and launch aliases do not identify its dispatch inbox.
    let user = facts.user();
    let person = aida_core::mailbox::person_address(user)?; // trace:TASK-4015 | ai:claude
    (classified_identities(facts)
        .iter()
        .any(|(id, class)| *class != IdentityClass::Shared && id.eq_ignore_ascii_case(user))
        && directory.resolve_send(&person, false).is_ok())
    .then_some(person)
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
                summary: escape_legacy_summary(&r.detail.unwrap_or_default()),
                action: "Review the dispatch brief".into(),
                safe_heal: false,
            });
        }
    }
    Ok(findings)
}

// Volatile tokens (lease/claim/hex IDs, PIDs, timestamps) all carry a digit
// or are long hex runs; drop them so a refusal matches itself.
// trace:STORY-2690 | ai:claude
fn refusal_key(detail: &str) -> String {
    detail
        .split(|c: char| !(c.is_alphanumeric() || "-_.:".contains(c)))
        .filter(|token| !token.is_empty())
        .map(|token| {
            let hex = token.len() >= 7 && token.chars().all(|c| c.is_ascii_hexdigit());
            if hex || token.chars().any(|c| c.is_ascii_digit()) {
                "#"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// Legacy receipts may have been written before the launcher escaped the quote.
fn escape_legacy_summary(summary: &str) -> String {
    use std::fmt::Write;
    let mut safe = String::with_capacity(summary.len());
    for ch in summary.chars() {
        if ch.is_control()
            || matches!(ch, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            let _ = write!(safe, "{}", ch.escape_debug());
        } else {
            safe.push(ch);
        }
    }
    safe
}
