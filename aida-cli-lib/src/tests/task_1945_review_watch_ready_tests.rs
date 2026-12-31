//! TASK-1945 S3a: the report-only ship-readiness verdict and its once-only
//! advisor wake. Forge, CI and base evidence are injected through
//! `ready::Evidence`; the approval and carry-over tests run the production
//! gate on real git fixtures. No LLM, no cargo, no network.
// trace:TASK-1945 | ai:claude
use super::ready::{Approval, Evidence, Readiness};
use super::*;
use crate::forge::{CheckOutcome, CommitCheck, CommitChecks, CI_AGGREGATOR_CHECK};
use std::os::unix::fs::PermissionsExt;

const HEAD: u64 = 0xb;
const CI_WORKFLOW: u64 = 210963026;

fn fixture() -> (tempfile::TempDir, Store) {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), "github:github.com/owner/repo").unwrap();
    (temp, store)
}

fn change(behind: u64, overlap: bool) -> forge::Change {
    forge::Change {
        id: 7,
        head: format!("{HEAD:040x}"),
        base: "main".into(),
        author: "writer".into(),
        gitlab: false,
        overlap: Some(overlap),
        conflict: None,
        behind: Some(behind),
        head_branch: None,
        title: None,
    }
}

fn check(name: &str, outcome: CheckOutcome) -> CommitCheck {
    CommitCheck {
        name: name.into(),
        outcome,
        run_id: None,
        workflow_id: Some(CI_WORKFLOW.to_string()),
        cancelled: false,
        job_id: None,
        run_attempt: None,
        run_in_progress: false,
    }
}

fn green(sha: &str) -> CommitChecks {
    CommitChecks {
        sha: sha.into(),
        checks: vec![
            check("CI (lib-0)", CheckOutcome::Passed),
            check(CI_AGGREGATOR_CHECK, CheckOutcome::Passed),
        ],
    }
}

fn approval() -> Approval {
    Approval {
        reviewed: format!("{HEAD:040x}"),
        identity: "reviewer seat at 2026-10-22".into(),
        ci_info: None,
        carried: None,
    }
}

/// Evidence snapshots; every reader is a value or an error.
struct Fake {
    episode: Option<(String, Vec<String>)>,
    landing: crate::landing_policy::LandingPolicy,
    stale_policy: crate::pr_rebase::StaleBasePolicy,
    approval: std::result::Result<Approval, String>,
    review: Option<String>,
    hold: std::result::Result<Option<String>, String>,
    ci: std::result::Result<CommitChecks, String>,
    head: std::result::Result<String, String>,
    runs: Vec<serde_json::Value>,
}

/// A project CI run at the head, as the Actions runs listing reports it.
// trace:TASK-3879 | ai:claude
fn ci_run(id: u64, number: u64, conclusion: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "run_number": number, "run_attempt": 1,
        "workflow_id": CI_WORKFLOW, "head_sha": format!("{HEAD:040x}"),
        "path": ".github/workflows/ci.yml", "event": "pull_request",
        "status": "completed", "conclusion": conclusion})
}

impl Fake {
    fn ready() -> Self {
        let head = format!("{HEAD:040x}");
        Self {
            episode: None,
            landing: Default::default(),
            stale_policy: Default::default(),
            approval: Ok(approval()),
            review: None,
            hold: Ok(None),
            ci: Ok(green(&head)),
            head: Ok(head),
            runs: vec![ci_run(23, 1, "success")],
        }
    }
}

impl Evidence for Fake {
    fn landing_mode(&self) -> crate::landing_policy::LandingPolicy {
        self.landing.clone()
    }
    fn red_main_episode(&self) -> Option<(String, Vec<String>)> {
        self.episode.clone()
    }
    fn latest_ci_run(&self, head: &str) -> Result<(String, String, u64)> {
        let workflow = serde_json::json!({"id": CI_WORKFLOW, "path": ".github/workflows/ci.yml"});
        let listing =
            serde_json::json!({"total_count": self.runs.len(), "workflow_runs": self.runs});
        ready::select_ci_run(&workflow, &listing, head)
    }
    fn clean_merge_train(&self) -> bool {
        self.landing.clean_merge_train()
    }
    fn approval(&self, _: &forge::Change) -> std::result::Result<Approval, String> {
        self.approval.clone()
    }
    fn under_review(&self, _: &forge::Change) -> Option<String> {
        self.review.clone()
    }
    fn hold(&self, _: &forge::Change) -> Result<Option<String>> {
        self.hold.clone().map_err(|e| anyhow::anyhow!(e))
    }
    fn ci(&self, _: &str) -> Result<CommitChecks> {
        self.ci.clone().map_err(|e| anyhow::anyhow!(e))
    }
    fn required_checks(&self) -> Result<Vec<String>> {
        Ok(vec![CI_AGGREGATOR_CHECK.to_string()])
    }
    fn base(&self, change: &forge::Change) -> Result<(u64, bool, Option<bool>)> {
        Ok((
            change.behind.unwrap(),
            change.overlap.unwrap(),
            change.conflict,
        ))
    }
    fn clean_stale_overlap(&self, change: &forge::Change) -> Result<bool> {
        if self.stale_policy == crate::pr_rebase::StaleBasePolicy::RefuseOnOverlap {
            return Ok(false);
        }
        Ok(!change
            .conflict
            .context("merge-tree conflict evidence unknown")?)
    }
    fn head(&self, _: &forge::Change) -> Result<String> {
        self.head.clone().map_err(|e| anyhow::anyhow!(e))
    }
}

/// A recorded verdict for the change, so it is reported on.
fn record_verdict(root: &Path, verdict: &str) {
    let dir = root.join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("PR-7.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "reviewed_sha": format!("{HEAD:040x}"),
            "recorded_by": "reviewer seat",
            "verdict": verdict,
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn mailbox(root: &Path) -> Vec<aida_core::mailbox::Message> {
    let Ok(entries) = std::fs::read_dir(root.join(".aida/mailbox")) else {
        return Vec::new();
    };
    entries
        .map(|e| serde_json::from_slice(&std::fs::read(e.unwrap().path()).unwrap()).unwrap())
        .collect()
}

fn ready_events(root: &Path) -> Vec<crate::events::EventKind> {
    crate::events::read_all(root)
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| matches!(k, crate::events::EventKind::ReviewWatchReady { .. }))
        .collect()
}

fn reported(store: &Store) -> String {
    store.load().unwrap().entries["PR-7"]
        .readiness
        .as_ref()
        .unwrap()
        .line
        .clone()
}

fn not_ready(evidence: &Fake, c: &forge::Change) -> String {
    match ready::evaluate(c, evidence) {
        (Readiness::NotReady(reason), None) => reason,
        other => panic!("expected not ready: {other:?}"),
    }
}

// (1)
#[test]
fn ready_needs_authorized_approval_green_ci_on_head_zero_behind_no_hold() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let c = change(0, false);
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    assert_eq!(reported(&store), "ready");
    let mail = mailbox(temp.path());
    assert_eq!(mail.len(), 1, "one advisor wake");
    assert_eq!(
        mail[0].to,
        aida_core::mailbox::Recipient::Agent("advisor".into())
    );
    assert!(
        mail[0].body.contains("`aida pr ship 7`"),
        "{}",
        mail[0].body
    );
    // C4: the wake never suggests an override.
    assert!(!mail[0].body.contains("--override"), "{}", mail[0].body);
    let events = ready_events(temp.path());
    assert_eq!(
        events,
        vec![crate::events::EventKind::ReviewWatchReady {
            pr: 7,
            head: c.head.clone(),
            after_update_branch: false,
        }]
    );
    assert!(events[0].is_actionable(), "the wake line fires");
    let entry = &store.load().unwrap().entries["PR-7"];
    assert!(entry.wakes.values().all(|w| w.sent));
    // trace:BUG-2986 | ai:claude
    let ids: BTreeSet<_> = entry.wakes.values().map(|w| w.message.id.clone()).collect();
    assert!(
        !ids.is_empty() && entry.sent_ids == ids,
        "{:?}",
        entry.sent_ids
    );
}

// (2)
#[test]
fn pending_failed_and_absent_ci_is_not_ready() {
    let c = change(0, false);
    let head = c.head.clone();
    let with = |checks: Vec<CommitCheck>| Fake {
        ci: Ok(CommitChecks {
            sha: head.clone(),
            checks,
        }),
        ..Fake::ready()
    };
    let pending = not_ready(
        &with(vec![
            check("CI (lib-0)", CheckOutcome::Pending),
            check(CI_AGGREGATOR_CHECK, CheckOutcome::Passed),
        ]),
        &c,
    );
    assert!(pending.contains("CI pending: CI (lib-0)"), "{pending}");
    let failed = not_ready(
        &with(vec![
            check("CI (lib-0)", CheckOutcome::Failed),
            check(CI_AGGREGATOR_CHECK, CheckOutcome::Pending),
        ]),
        &c,
    );
    assert!(failed.contains("CI failed: CI (lib-0)"), "{failed}");
    assert!(not_ready(&with(vec![]), &c).contains("no CI checks"));
    // Every lane green but the aggregator absent: unknown, not ready.
    let missing = not_ready(&with(vec![check("CI (lib-0)", CheckOutcome::Passed)]), &c);
    assert!(missing.contains(CI_AGGREGATOR_CHECK), "{missing}");
}

// (3)
#[test]
fn ci_on_another_sha_is_not_ready() {
    let c = change(0, false);
    let evidence = Fake {
        ci: Ok(green(&format!("{:040x}", 0xc))),
        ..Fake::ready()
    };
    assert!(not_ready(&evidence, &c).contains("not the head"));
}

// (4)
#[test]
fn ci_reader_error_refuses_with_the_error_and_sends_no_wake() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let evidence = Fake {
        ci: Err("gh CI read failed (exit status: 1): HTTP 502".into()),
        ..Fake::ready()
    };
    report(temp.path(), &store, &change(0, false), &evidence).unwrap();
    let line = reported(&store);
    assert!(
        line.contains("CI evidence unknown") && line.contains("HTTP 502"),
        "{line}"
    );
    assert!(mailbox(temp.path()).is_empty());
    assert!(ready_events(temp.path()).is_empty());
}

// (5)
#[test]
fn hold_marker_label_or_unreadable_hold_is_not_ready() {
    use crate::gate::merge_hold_core::HoldReasonKind;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let no_label = || Ok(false);
    assert_eq!(ready::hold_at(root, 7, no_label).unwrap(), None);
    let path = crate::gate::merge_hold_core::hold_path(root, 7);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for kind in [
        HoldReasonKind::Supervision,
        HoldReasonKind::Recusal,
        HoldReasonKind::Rework,
        HoldReasonKind::Decision,
    ] {
        let record = crate::gate::merge_hold_core::typed_hold(7, kind, "held for a test", None);
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let hold = ready::hold_at(root, 7, no_label).unwrap().expect("held");
        let name = format!("{kind:?}").to_lowercase();
        assert!(hold.starts_with(&format!("{name} hold")), "{hold}");
    }
    // A malformed marker is an unknown-kind hold, never clean.
    std::fs::write(&path, "{ not json").unwrap();
    assert!(ready::hold_at(root, 7, no_label)
        .unwrap()
        .unwrap()
        .starts_with("unknown hold"));
    std::fs::remove_file(&path).unwrap();
    // The label alone holds; an unreadable label refuses.
    assert!(ready::hold_at(root, 7, || Ok(true)).unwrap().is_some());
    assert!(ready::hold_at(root, 7, || Err("gh failed".into())).is_err());

    let c = change(0, false);
    let held = Fake {
        hold: Ok(Some("decision hold: needs a human".into())),
        ..Fake::ready()
    };
    assert!(not_ready(&held, &c).contains("held: decision hold"));
    let unreadable = Fake {
        hold: Err("merge-hold label unreadable: gh failed".into()),
        ..Fake::ready()
    };
    assert!(not_ready(&unreadable, &c).contains("unreadable"));
}

// (6)
#[test]
fn under_review_marker_is_not_ready() {
    let evidence = Fake {
        review: Some("claude reviewing since 07:00".into()),
        ..Fake::ready()
    };
    assert!(not_ready(&evidence, &change(0, false)).contains("under review"));
}

// (7)
#[test]
fn stale_non_overlap_reports_ready_after_update_branch() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let c = change(3, false);
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    let line = reported(&store);
    assert!(
        line.starts_with("ready after its branch is updated")
            && line.contains("`gh pr update-branch 7`"),
        "{line}"
    );
    let mail = mailbox(temp.path());
    assert_eq!(mail.len(), 1);
    assert!(
        mail[0].body.contains("`gh pr update-branch 7`"),
        "{}",
        mail[0].body
    );
    assert!(!mail[0].body.contains("--override"));
    assert_eq!(
        ready_events(temp.path()),
        vec![crate::events::EventKind::ReviewWatchReady {
            pr: 7,
            head: c.head.clone(),
            after_update_branch: true,
        }]
    );
    // Behind with overlapping paths is not ready at all.
    let reason = not_ready(&Fake::ready(), &change(3, true));
    assert!(reason.contains("overlapping paths"), "{reason}");
}

mod gate {
    //! The production approval gate, decided read-only, on real git
    //! fixtures (TASK-1960's carry-over repository).
    use super::*;
    use crate::gate::review_carryover::tests::{commit, fixture, head, write};
    use crate::gate::review_carryover::CarryOverSite;
    use crate::gate::review_verdict::{RecordedVerdict, RecorderAttestation, VerdictKind};
    use crate::gate::ship::ShipApprovalPolicy;

    fn verdict(sha: &str) -> RecordedVerdict {
        RecordedVerdict {
            kind: VerdictKind::Approved,
            raw: "approved".into(),
            reviewed_sha: Some(sha.into()),
            recorded_at: Some("2026-09-23T00:00:00Z".into()),
            recorded_by: Some("independent reviewer".into()),
            attestation: Some(RecorderAttestation {
                sha: sha.into(),
                human_at_tty: true,
                receipt_id: Some("rcpt".into()),
                identity: vec!["session:independent-reviewer".into()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A policy under which `verdicts`' attestations re-validated, shipped
    /// by an independent session.
    fn policy(verdicts: &[RecordedVerdict]) -> ShipApprovalPolicy {
        let mut p = ShipApprovalPolicy {
            reviewed_committed_at: Some("2026-09-22T00:00:00Z".parse().unwrap()),
            shipper: vec!["session:independent-shipper".into()],
            ..Default::default()
        };
        for v in verdicts {
            if let Some(a) = v.attestation.as_ref() {
                if let Some(k) = a.authority_key(v.recorded_at.as_deref()) {
                    p.verified_authority.insert(k, a.identity.clone());
                }
            }
        }
        p
    }

    /// Merge `main` into the PR branch, through the maintenance-safe helper.
    fn merge_main(repo: &Path) {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(repo)
            .args(["merge", "--quiet", "--no-edit", "main"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn untouched(root: &Path) {
        for side_effect in [
            ".aida/advisor-activity.jsonl",
            ".aida/events.jsonl",
            ".aida/review-carryover",
            ".aida/gate-ledger",
        ] {
            assert!(!root.join(side_effect).exists(), "{side_effect} written");
        }
    }

    // (8)
    #[test]
    fn clean_base_merge_carries_the_approval() {
        let (repo, approved) = fixture();
        merge_main(repo.path());
        let merged = head(repo.path());
        let site = CarryOverSite::read_only(repo.path(), Some("main"));
        let candidates = [verdict(&approved)];
        let approval = ready::approval_at(42, &candidates, &merged, &policy(&candidates), &site)
            .expect("a clean main merge carries the approval");
        assert_eq!(approval.reviewed, approved);
        assert!(
            approval
                .carried
                .as_deref()
                .is_some_and(|c| c.contains("`main`")),
            "{approval:?}"
        );
        // Green CI on the merge commit makes the change ready there.
        let c = forge::Change {
            head: merged.clone(),
            ..change(0, false)
        };
        let evidence = Fake {
            approval: Ok(approval),
            ci: Ok(green(&merged)),
            head: Ok(merged),
            ..Fake::ready()
        };
        assert!(matches!(
            ready::evaluate(&c, &evidence),
            (Readiness::Ready, Some(_))
        ));
        // trace:STORY-2697 | ai:codex — carry-over never carries source CI.
        for (checks, expected) in [
            (
                CommitChecks {
                    sha: c.head.clone(),
                    checks: vec![],
                },
                "no CI checks on the head".to_string(),
            ),
            (
                CommitChecks {
                    sha: c.head.clone(),
                    checks: vec![check(CI_AGGREGATOR_CHECK, CheckOutcome::Pending)],
                },
                format!("CI pending: {CI_AGGREGATOR_CHECK}"),
            ),
            (
                CommitChecks {
                    sha: c.head.clone(),
                    checks: vec![check(CI_AGGREGATOR_CHECK, CheckOutcome::Failed)],
                },
                format!("CI failed: {CI_AGGREGATOR_CHECK}"),
            ),
            (
                green(&approved),
                format!("CI evidence is for {}, not the head", &approved[..12]),
            ),
        ] {
            let blocked = Fake {
                ci: Ok(checks),
                approval: evidence.approval.clone(),
                head: Ok(c.head.clone()),
                ..Fake::ready()
            };
            assert_eq!(not_ready(&blocked, &c), expected);
            // The same carried approval and stable destination head become ready
            // when only the destination CI evidence changes to green.
            let green_destination = Fake {
                ci: Ok(green(&c.head)),
                ..blocked
            };
            assert!(matches!(
                ready::evaluate(&c, &green_destination),
                (Readiness::Ready, Some(_))
            ));
        }
        untouched(repo.path());
    }

    // (9)
    #[test]
    fn own_diff_change_refuses_carry_over() {
        let (repo, approved) = fixture();
        merge_main(repo.path());
        write(repo.path(), "c.txt", "an unreviewed change\n");
        let moved = commit(repo.path(), "pr: unreviewed");
        let site = CarryOverSite::read_only(repo.path(), Some("main"));
        let candidates = [verdict(&approved)];
        let refusal = ready::approval_at(42, &candidates, &moved, &policy(&candidates), &site)
            .expect_err("an own-diff change needs a new review");
        assert!(refusal.contains("did not carry over"), "{refusal}");
        untouched(repo.path());
    }

    // (10)
    #[test]
    fn self_or_unauthorized_approval_is_not_ready() {
        let temp = tempfile::tempdir().unwrap();
        let site = CarryOverSite::read_only(temp.path(), Some("main"));
        let sha = format!("{HEAD:040x}");
        let candidates = [verdict(&sha)];
        // No re-validated authority: unattested.
        let refusal =
            ready::approval_at(7, &candidates, &sha, &ShipApprovalPolicy::default(), &site)
                .expect_err("an unattested approval is not ready");
        assert!(!refusal.is_empty());
        // Recorded by the work's own author session: a self-approval.
        let mut own = policy(&candidates);
        own.author_sessions = vec![crate::gate::ship::AuthorSession {
            label: "implementer lease".into(),
            tokens: vec!["session:independent-reviewer".into()],
        }];
        let refusal = ready::approval_at(7, &candidates, &sha, &own, &site)
            .expect_err("a self-approval is not ready");
        assert!(!refusal.is_empty());
        // No approval at all.
        assert!(ready::approval_at(7, &[], &sha, &policy(&[]), &site).is_err());
        // The authorized approval at the head passes.
        let approval = ready::approval_at(7, &candidates, &sha, &policy(&candidates), &site)
            .expect("an independent approval at the head");
        assert_eq!(approval.carried, None);
        untouched(temp.path());
    }

    // (17)
    #[test]
    fn approval_decision_has_no_side_effects() {
        let (repo, approved) = fixture();
        merge_main(repo.path());
        let merged = head(repo.path());
        let site = CarryOverSite::read_only(repo.path(), Some("main"));
        let candidates = [verdict(&approved)];
        for (candidates, policy) in [
            (&candidates[..], policy(&candidates)),
            (&candidates[..], ShipApprovalPolicy::default()),
            (&[][..], policy(&[])),
        ] {
            let _ = crate::gate::approval::approval_decision(
                42,
                candidates,
                Some(&merged),
                &policy,
                Some(&site),
            );
        }
        let _ = crate::gate::approval::approval_decision(
            42,
            &candidates,
            Some(&merged),
            &policy(&candidates),
            None,
        );
        untouched(repo.path());
        assert!(site.proven_base().is_some(), "the quiet proof was applied");
    }
}

// (11)
#[test]
fn head_moving_before_emit_sends_nothing() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let evidence = Fake {
        head: Ok(format!("{:040x}", 0xd)),
        ..Fake::ready()
    };
    report(temp.path(), &store, &change(0, false), &evidence).unwrap();
    assert!(
        reported(&store).contains("head moved"),
        "{}",
        reported(&store)
    );
    assert!(mailbox(temp.path()).is_empty());
    assert!(ready_events(temp.path()).is_empty());
}

// (12)
#[test]
fn wake_is_once_only_across_passes_and_restart() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let c = change(0, false);
    // The mail lands, then the process dies before its receipt: the event
    // append fails here, which leaves the same state.
    std::fs::create_dir_all(crate::events::events_path(temp.path())).unwrap();
    assert!(report(temp.path(), &store, &c, &Fake::ready()).is_err());
    assert_eq!(mailbox(temp.path()).len(), 1);
    assert!(store.load().unwrap().entries["PR-7"]
        .wakes
        .values()
        .all(|w| !w.sent));
    std::fs::remove_dir(crate::events::events_path(temp.path())).unwrap();
    // A restarted watcher re-delivers under the same ID: still one mail.
    let restarted = Store::open(temp.path(), "github:github.com/owner/repo").unwrap();
    for _ in 0..3 {
        report(temp.path(), &restarted, &c, &Fake::ready()).unwrap();
    }
    assert_eq!(mailbox(temp.path()).len(), 1);
    assert_eq!(ready_events(temp.path()).len(), 1);
    assert!(store.load().unwrap().entries["PR-7"]
        .wakes
        .values()
        .all(|w| w.sent));
    // A new head is a new wake; the old head's receipt is dropped.
    let moved = forge::Change {
        head: format!("{:040x}", 0xe),
        ..c
    };
    let evidence = Fake {
        ci: Ok(green(&moved.head)),
        head: Ok(moved.head.clone()),
        ..Fake::ready()
    };
    report(temp.path(), &store, &moved, &evidence).unwrap();
    assert_eq!(mailbox(temp.path()).len(), 2);
    let entry = &store.load().unwrap().entries["PR-7"];
    assert_eq!(entry.wakes.len(), 1);
    assert!(entry.wakes.keys().all(|k| k.starts_with(&moved.head)));
}

// (13)
#[test]
fn failed_delivery_is_retried_and_sent_once() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let c = change(0, false);
    let mailbox_dir = temp.path().join(".aida/mailbox");
    std::fs::write(&mailbox_dir, "not a directory").unwrap();
    assert!(report(temp.path(), &store, &c, &Fake::ready()).is_err());
    assert!(
        ready_events(temp.path()).is_empty(),
        "no event before the mail"
    );
    std::fs::remove_file(&mailbox_dir).unwrap();
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    assert_eq!(mailbox(temp.path()).len(), 1);
    assert_eq!(ready_events(temp.path()).len(), 1);
}

// (16)
#[test]
fn corrupt_verdict_is_not_ready() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let path = temp.path().join(".aida/review-verdicts/PR-7.json");
    std::fs::write(&path, "{ truncated").unwrap();
    report(temp.path(), &store, &change(0, false), &Fake::ready()).unwrap();
    assert!(
        reported(&store).contains("verdict history unreadable"),
        "{}",
        reported(&store)
    );
    assert!(mailbox(temp.path()).is_empty());
}

/// A change with an active review, or no recorded verdict, is not judged.
#[test]
fn unreviewed_or_active_change_is_not_reported() {
    let (temp, store) = fixture();
    let c = change(0, false);
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    assert!(!store.load().unwrap().entries.contains_key("PR-7"));
    record_verdict(temp.path(), "approved");
    let next = forge::Change {
        head: format!("{:040x}", 0xf),
        ..c.clone()
    };
    let attempt = match select(&store, &next, None, 2).unwrap() {
        Action::Dispatch(attempt) => attempt,
        other => panic!("{other:?}"),
    };
    report(temp.path(), &store, &next, &Fake::ready()).unwrap();
    let entry = &store.load().unwrap().entries["PR-7"];
    assert!(entry.readiness.is_none() && entry.wakes.is_empty());
    assert_eq!(entry.attempts[0].token, attempt.token);
    assert!(mailbox(temp.path()).is_empty());
}

// (19)
#[test]
fn legacy_state_without_wakes_loads() {
    let (temp, store) = fixture();
    let legacy = serde_json::json!({
        "version": 1,
        "repository": "github:github.com/owner/repo",
        "max_concurrent": 2,
        "entries": {"PR-3": {
            "attempts": [],
            "notices": {format!("{:040x}", 1): {
                "message": stale_message(
                    "github:github.com/owner/repo",
                    "PR-3",
                    &forge::Change { id: 3, head: format!("{:040x}", 1), ..change(1, true) },
                    "writer",
                ),
                "sent": true,
            }},
        }},
    });
    let dir = temp.path().join(".aida/review-watch");
    std::fs::write(dir.join(STATE), serde_json::to_vec(&legacy).unwrap()).unwrap();
    std::fs::set_permissions(dir.join(STATE), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(dir.join("initialized"), "").unwrap();
    std::fs::set_permissions(
        dir.join("initialized"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let state = store.load().unwrap();
    let entry = &state.entries["PR-3"];
    assert!(entry.wakes.is_empty() && entry.readiness.is_none());
    // Written back, an entry with no wakes or readiness adds no new fields.
    store.transaction("PR-3", |_| Ok(())).unwrap();
    let text = std::fs::read_to_string(dir.join(STATE)).unwrap();
    assert!(
        !text.contains("wakes") && !text.contains("readiness"),
        "{text}"
    );
}

/// `aida ps` reads the last readiness without creating watcher state.
// trace:TASK-1945 | ai:claude
#[test]
fn readiness_reports_read_only() {
    let empty = tempfile::tempdir().unwrap();
    assert!(readiness_reports(empty.path()).is_empty());
    assert!(!empty.path().join(".aida").exists());
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    report(temp.path(), &store, &change(0, false), &Fake::ready()).unwrap();
    let reports = readiness_reports(temp.path());
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, "PR-7");
    assert!(reports[0].1.starts_with(&format!(
        "at {}: ready (checked ",
        &format!("{HEAD:040x}")[..12]
    )));
}

// TASK-2150: a reservation superseded before its dispatcher was recorded
// frees its slot once the dispatcher is reaped or never spawned.
// trace:TASK-1945 | ai:claude (TASK-2150)
#[test]
fn superseded_unclaimed_dispatch_frees_its_slot() {
    let (_temp, store) = fixture();
    let first = forge::Change {
        head: format!("{:040x}", 1),
        ..change(0, false)
    };
    for (n, spawned) in [(1u64, true), (2, false)] {
        let c = forge::Change {
            id: n,
            ..first.clone()
        };
        let attempt = match select(&store, &c, None, 2).unwrap() {
            Action::Dispatch(attempt) => attempt,
            other => panic!("{other:?}"),
        };
        let key = c.key();
        // A concurrent watcher supersedes the reservation first.
        store
            .transaction(&key, |state| {
                let a = attempt_mut(state, &key, &attempt.token).unwrap();
                a.phase = Phase::Superseding;
                a.supersede = Some(Supersede {
                    by: format!("{:040x}", 2),
                    requested_at: chrono::Utc::now(),
                    term_at: None,
                    kill_at: None,
                    diagnostic: None,
                });
                Ok(())
            })
            .unwrap();
        if spawned {
            mark_unclaimed_exit(&store, &key, &attempt.token, "exit status: 1").unwrap();
        } else {
            mark_spawn_failed(&store, &key, &attempt.token).unwrap();
        }
        let state = store.load().unwrap();
        let a = &state.entries[&key].attempts[0];
        assert_eq!(a.phase, Phase::Superseded, "{key}");
        assert!(!active(a));
    }
    assert_eq!(capacity_holders(&store.load().unwrap()), "");
}

// TASK-2200: the wake key names the approval, as its message does: a new
// approval of the same head wakes the advisor again; the same one never does.
// trace:TASK-1945 | ai:claude (TASK-2200)
#[test]
fn new_approval_of_the_same_head_wakes_again() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let c = change(0, false);
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    assert_eq!(mailbox(temp.path()).len(), 1);
    let again = Fake {
        approval: Ok(Approval {
            identity: "second reviewer seat at 2026-10-23".into(),
            ..approval()
        }),
        ..Fake::ready()
    };
    report(temp.path(), &store, &c, &again).unwrap();
    report(temp.path(), &store, &c, &again).unwrap();
    assert_eq!(mailbox(temp.path()).len(), 2);
    let entry = &store.load().unwrap().entries["PR-7"];
    assert_eq!(entry.wakes.len(), 2, "{:?}", entry.wakes.keys());
    assert!(entry.wakes.values().all(|w| w.sent));
}

// TASK-2200: a wake receipt recorded before the key named the approval
// (`<head>:<kind>`) still loads.
#[test]
fn legacy_wake_key_without_approval_loads() {
    let (temp, store) = fixture();
    record_verdict(temp.path(), "approved");
    let c = change(0, false);
    report(temp.path(), &store, &c, &Fake::ready()).unwrap();
    let path = temp.path().join(".aida/review-watch").join(STATE);
    let text = std::fs::read_to_string(&path).unwrap();
    let key = store.load().unwrap().entries["PR-7"]
        .wakes
        .keys()
        .next()
        .unwrap()
        .clone();
    let legacy = key.rsplit_once(':').unwrap().0.to_string();
    std::fs::write(&path, text.replace(&key, &legacy)).unwrap();
    assert!(store.load().unwrap().entries["PR-7"]
        .wakes
        .contains_key(&legacy));
}

/// Evidence whose required checks are injected.
struct Required(Fake, std::result::Result<Vec<String>, String>);
impl Evidence for Required {
    fn approval(&self, c: &forge::Change) -> std::result::Result<Approval, String> {
        self.0.approval(c)
    }
    fn under_review(&self, c: &forge::Change) -> Option<String> {
        self.0.under_review(c)
    }
    fn hold(&self, c: &forge::Change) -> Result<Option<String>> {
        self.0.hold(c)
    }
    fn ci(&self, sha: &str) -> Result<CommitChecks> {
        self.0.ci(sha)
    }
    fn required_checks(&self) -> Result<Vec<String>> {
        self.1.clone().map_err(|e| anyhow::anyhow!(e))
    }
    fn base(&self, c: &forge::Change) -> Result<(u64, bool, Option<bool>)> {
        self.0.base(c)
    }
    fn head(&self, c: &forge::Change) -> Result<String> {
        self.0.head(c)
    }
}

// TASK-2201: the required checks are the project's own, from its config.
// trace:TASK-1945 | ai:claude (TASK-2201)
#[test]
fn required_checks_come_from_the_project_config() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(
        ready::required_checks(root).unwrap().is_empty(),
        "no config"
    );
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    let config = root.join(".aida/config.toml");
    std::fs::write(&config, "[drain]\nretry_transient = 2\n").unwrap();
    assert!(ready::required_checks(root).unwrap().is_empty(), "unset");
    std::fs::write(
        &config,
        "[review_watch]\nrequired_checks = [\"test (stable)\", \"lint\"]\n",
    )
    .unwrap();
    assert_eq!(
        ready::required_checks(root).unwrap(),
        vec!["test (stable)".to_string(), "lint".to_string()]
    );
    for broken in [
        "[review_watch]\nrequired_checks = \"lint\"\n",
        "[review_watch]\nrequired_checks = [1]\n",
        "[review_watch\n",
    ] {
        std::fs::write(&config, broken).unwrap();
        assert!(ready::required_checks(root).is_err(), "{broken}");
    }

    // Another project's checks: green with none named, or with its own.
    let c = change(0, false);
    let theirs = CommitChecks {
        sha: c.head.clone(),
        checks: vec![check("test (stable)", CheckOutcome::Passed)],
    };
    let fake = || Fake {
        ci: Ok(theirs.clone()),
        ..Fake::ready()
    };
    for required in [vec![], vec!["test (stable)".to_string()]] {
        let (readiness, _) = ready::evaluate(&c, &Required(fake(), Ok(required)));
        assert_eq!(readiness, Readiness::Ready);
    }
    let missing = not_ready_with(&Required(fake(), Ok(vec!["lint".into()])), &c);
    assert!(missing.contains("`lint`"), "{missing}");
    let unknown = not_ready_with(&Required(fake(), Err("parse .aida/config.toml".into())), &c);
    assert!(unknown.contains("required CI checks unknown"), "{unknown}");
}

fn not_ready_with(evidence: &dyn Evidence, c: &forge::Change) -> String {
    match ready::evaluate(c, evidence) {
        (Readiness::NotReady(reason), None) => reason,
        other => panic!("expected not ready: {other:?}"),
    }
}

// TASK-2202: the GitLab advice is a merge of the target branch, which the
// carry-over accepts, never a rebase.
// trace:TASK-1945 | ai:claude (TASK-2202)
#[test]
fn update_advice_is_a_merge_on_both_forges() {
    let github = change(2, false);
    let gitlab = forge::Change {
        gitlab: true,
        ..change(2, false)
    };
    assert_eq!(ready::update_command(&github), "`gh pr update-branch 7`");
    let advice = ready::update_command(&gitlab);
    assert!(advice.contains("`git merge origin/main`"), "{advice}");
    let line = Readiness::ReadyAfterUpdateBranch { behind: 2 }.line(&gitlab);
    assert!(!line.contains("rebase"), "{line}");
    let message = ready::wake_message(
        "gitlab:gitlab.com/owner/repo",
        &gitlab,
        &Readiness::ReadyAfterUpdateBranch { behind: 2 },
        &approval(),
    );
    assert!(!message.body.contains("rebase"), "{}", message.body);
    assert!(
        message.body.contains("git merge origin/main"),
        "{}",
        message.body
    );
}

// TASK-2203: the Live adapters read the real marker, corpus and hold files.
// trace:TASK-1945 | ai:claude (TASK-2203)
#[test]
fn live_review_marker_is_read_for_the_head() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let c = change(0, false);
    assert_eq!(ready::live_under_review(root, &c), None);
    let other = format!("{:040x}", 0xe);
    let marker = crate::gate::review_marker::Marker::for_this_process(
        7,
        Some(&other),
        None,
        "reviewer seat",
    );
    crate::gate::review_marker::write(root, &marker).unwrap();
    assert_eq!(
        ready::live_under_review(root, &c),
        None,
        "a marker for another head does not cover this one"
    );
    let marker = crate::gate::review_marker::Marker::for_this_process(
        7,
        Some(&c.head),
        None,
        "reviewer seat",
    );
    crate::gate::review_marker::write(root, &marker).unwrap();
    let described = ready::live_under_review(root, &c).expect("live marker at the head");
    assert!(described.contains("reviewer seat"), "{described}");
}

#[test]
fn live_corpus_gate_refuses_a_blocking_verdict_at_the_head() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let c = change(0, false);
    assert_eq!(ready::corpus_at(root, &c, &[]), Ok(()));
    record_verdict(root, "request-changes");
    let refusal = ready::corpus_at(root, &c, &[]).unwrap_err();
    assert!(refusal.contains("request-changes"), "{refusal}");
    assert!(
        crate::gate::merge_hold_core::read_hold_record(root, 7).is_none(),
        "the read-only gate arms no hold"
    );
    record_verdict(root, "approved");
    assert_eq!(ready::corpus_at(root, &c, &[]), Ok(()));
}

#[test]
fn live_hold_reads_the_marker_then_the_label() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let c = change(0, false);
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    // No forge: no label to read, so no hold.
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"pure-git\"\n",
    )
    .unwrap();
    assert_eq!(ready::live_hold(root, &c).unwrap(), None);
    // A GitHub project whose label cannot be read pinned (no origin): not
    // clean, an error.
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    let error = ready::live_hold(root, &c).unwrap_err();
    assert!(
        format!("{error:#}").contains("merge-hold label unreadable"),
        "{error:#}"
    );
    // A marker is reported before the label is read.
    let hold = crate::gate::merge_hold_core::typed_hold(
        7,
        crate::gate::merge_hold_core::HoldReasonKind::Rework,
        "findings outstanding",
        Some(c.head.clone()),
    );
    crate::gate::merge_hold_core::place_hold(root, &hold).unwrap();
    let held = ready::live_hold(root, &c).unwrap().expect("marker hold");
    assert!(held.contains("rework hold"), "{held}");
}

// TASK-2204: a pending wake is retried on the next pass, not an interval
// later; a sent one, or a judged head with none, waits out the interval.
// trace:TASK-1945 | ai:claude (TASK-2204)
#[test]
fn pending_wake_is_never_throttled() {
    let head = format!("{HEAD:040x}");
    let now = chrono::Utc::now();
    let interval = chrono::Duration::seconds(120);
    let mut entry = Entry {
        readiness: Some(Reported {
            head: head.clone(),
            line: "ready".into(),
            checked_at: now,
        }),
        ..Entry::default()
    };
    assert!(throttled(&entry, &head, now, interval));
    assert!(!throttled(&entry, &format!("{:040x}", 0xe), now, interval));
    assert!(!throttled(&entry, &head, now + interval, interval));
    let wake = ready::wake_message(
        "github:github.com/owner/repo",
        &change(0, false),
        &Readiness::Ready,
        &approval(),
    );
    entry.wakes.insert(
        format!("{head}:{}:{}", ready::WAKE_READY, notice::digest("a")),
        Notice {
            message: wake,
            sent: false,
        },
    );
    assert!(!throttled(&entry, &head, now, interval), "pending wake");
    entry.wakes.values_mut().for_each(|w| w.sent = true);
    assert!(throttled(&entry, &head, now, interval));
}

// TASK-2241 (swept in TASK-2238): a pending wake superseded on the same head
// (its readiness kind or approval changed) is pruned, so it no longer disables
// throttling; the current pending wake and sent ones survive, and an earlier
// head's wakes go.
// trace:TASK-2238 | ai:claude
#[test]
fn a_superseded_pending_wake_is_pruned_and_throttling_resumes() {
    let head = format!("{HEAD:040x}");
    let now = chrono::Utc::now();
    let interval = chrono::Duration::seconds(120);
    let pending = |sent| Notice {
        message: ready::wake_message(
            "github:github.com/owner/repo",
            &change(0, false),
            &Readiness::Ready,
            &approval(),
        ),
        sent,
    };
    let stale = format!("{head}:{}:{}", ready::WAKE_READY, notice::digest("old"));
    let current = format!("{head}:{}:{}", ready::WAKE_READY, notice::digest("new"));
    let delivered = format!("{head}:{}:{}", ready::WAKE_READY, notice::digest("sent"));
    let earlier = format!("{:040x}:{}:{}", 0xe, ready::WAKE_READY, notice::digest("a"));
    let mut entry = Entry {
        readiness: Some(Reported {
            head: head.clone(),
            line: "ready".into(),
            checked_at: now,
        }),
        ..Entry::default()
    };
    for (key, sent) in [(&stale, false), (&delivered, true), (&earlier, false)] {
        entry.wakes.insert(key.clone(), pending(sent));
    }
    assert!(
        !throttled(&entry, &head, now, interval),
        "stale pending wake"
    );

    // The head is no longer wakeable: every unsent wake for it goes.
    let mut none = entry.clone();
    prune_wakes(&mut none.wakes, &format!("{head}:"), None);
    assert_eq!(none.wakes.keys().collect::<Vec<_>>(), vec![&delivered]);
    assert!(throttled(&none, &head, now, interval));

    // A new wake supersedes the stale one; it alone stays pending.
    entry.wakes.insert(current.clone(), pending(false));
    prune_wakes(&mut entry.wakes, &format!("{head}:"), Some(&current));
    let mut kept: Vec<_> = entry.wakes.keys().cloned().collect();
    kept.sort();
    let mut want = vec![current.clone(), delivered.clone()];
    want.sort();
    assert_eq!(kept, want);
    entry.wakes.get_mut(&current).unwrap().sent = true;
    assert!(throttled(&entry, &head, now, interval));
}

// TASK-2244 (swept in TASK-2238): the live approval composition. A real
// corpus refusal at the head (read by `corpus_at` from a fixture) refuses
// through it even when the approval gate passed; with no approval the corpus
// is never read; a clear corpus returns the approval.
// trace:TASK-2238 | ai:claude
#[test]
fn live_approval_composition_refuses_on_the_corpus_after_an_approval() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let c = change(0, false);
    record_verdict(root, "request-changes");
    let refusal =
        ready::approval_then_corpus(|| Ok(approval()), || ready::corpus_at(root, &c, &[]))
            .unwrap_err();
    assert!(refusal.contains("request-changes"), "{refusal}");

    let mut read = false;
    let refusal = ready::approval_then_corpus(
        || Err("no approval covers the head".into()),
        || {
            read = true;
            ready::corpus_at(root, &c, &[])
        },
    )
    .unwrap_err();
    assert_eq!(refusal, "no approval covers the head");
    assert!(!read, "the corpus is not read without an approval");

    record_verdict(root, "approved");
    assert_eq!(
        ready::approval_then_corpus(|| Ok(approval()), || ready::corpus_at(root, &c, &[])),
        Ok(approval())
    );
}

// trace:STORY-2694 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.ac7f9646 | ai:codex
#[test]
fn carried_approval_suppresses_both_dispatch_checks_but_not_ci_readiness() {
    use crate::gate::review_carryover::tests::{consumer_coverage, fixture as repo_fixture, git};
    let (repo, approved) = repo_fixture();
    let merge = crate::test_git::git_command()
        .arg("-C")
        .arg(repo.path())
        .args(["merge", "--quiet", "--no-edit", "main"])
        .output()
        .unwrap();
    assert!(
        merge.status.success(),
        "{}",
        String::from_utf8_lossy(&merge.stderr)
    );
    let h = git(repo.path(), &["rev-parse", "HEAD"]);
    let proof = consumer_coverage(repo.path(), &approved, &h).unwrap();
    let store = Store::open(repo.path(), "github:github.com/owner/repo").unwrap();
    let mut c = change(0, false);
    c.id = 42;
    c.head = h;
    let report = crate::gate::merge_hold_core::carried_approval_report(&proof);
    let description = report["description"].as_str().unwrap().to_string();
    assert_eq!(report["reviewed_sha"], approved);
    assert_eq!(report["head_sha"], c.head);
    assert_eq!(report["proof"]["base_tip"], proof.base_tip);
    assert_eq!(
        probe_unneeded_with_coverage(&store, &c, || Some(description.clone())).unwrap(),
        Some(description.clone())
    );
    assert!(
        matches!(select_with_coverage(&store, &c, None, 2, || Some(description.clone())).unwrap().0, Action::Skip(why) if why == description)
    );
    assert!(store
        .load()
        .unwrap()
        .entries
        .get("PR-42")
        .is_none_or(|entry| entry.attempts.is_empty()));
    let mut evidence = Fake::ready();
    evidence.head = Ok(c.head.clone());
    evidence.approval = Ok(Approval {
        reviewed: approved,
        identity: "reviewer".into(),
        ci_info: None,
        carried: Some(description),
    });
    evidence.ci = Ok(CommitChecks {
        sha: c.head.clone(),
        checks: vec![],
    });
    assert!(not_ready(&evidence, &c).contains("no CI checks"));
    evidence.ci = Ok(green(&c.head));
    assert!(matches!(
        ready::evaluate(&c, &evidence),
        (Readiness::Ready, Some(_))
    ));
    // Failure to prove coverage must leave the ordinary dispatch path available.
    let (_other, other) = fixture();
    assert_eq!(
        probe_unneeded_with_coverage(&other, &c, || None).unwrap(),
        None
    );
    assert!(matches!(
        select_with_coverage(&other, &c, None, 2, || None)
            .unwrap()
            .0,
        Action::Dispatch(_)
    ));
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_auto_train_requires_covered_head_green_ci_and_no_hold() {
    let mut c = change(0, false);
    c.head_branch = Some("feature/example".into());
    assert!(train::eligible(&c, &Fake::ready()).is_ok());
    let mut f = Fake::ready();
    f.ci.as_mut()
        .unwrap()
        .checks
        .push(check("informational", CheckOutcome::Failed));
    // Admission follows readiness now (narrowed). trace:TASK-3879 | ai:claude
    assert!(train::eligible(&c, &f).is_err());
    f = Fake::ready();
    f.ci.as_mut().unwrap().checks.clear();
    assert!(train::eligible(&c, &f).is_err());
    f = Fake::ready();
    f.approval.as_mut().unwrap().reviewed = "old-head".into();
    assert!(train::eligible(&c, &f).is_err());
    f = Fake::ready();
    f.approval.as_mut().unwrap().reviewed = "approved-before-base-merge".into();
    f.approval.as_mut().unwrap().carried = Some("carried proof".into());
    assert!(train::eligible(&c, &f).is_ok());
    f = Fake::ready();
    f.hold = Ok(Some("active hold".into()));
    assert!(train::eligible(&c, &f).is_err());
    f = Fake::ready();
    f.hold = Err("unreadable hold".into());
    assert!(train::eligible(&c, &f).is_err());
    for outcome in [
        CheckOutcome::Pending,
        CheckOutcome::Failed,
        CheckOutcome::Skipped,
    ] {
        f = Fake::ready();
        f.ci.as_mut().unwrap().checks[1].outcome = outcome;
        assert!(train::eligible(&c, &f).is_err());
    }
    f = Fake::ready();
    f.ci.as_mut().unwrap().sha = "other-head".into();
    assert!(train::eligible(&c, &f).is_err());
    f = Fake::ready();
    f.head = Ok("moved-head".into());
    assert!(train::eligible(&c, &f).is_err());
    f = Fake::ready();
    f.approval = Err("CHANGES REQUESTED".into());
    assert!(train::eligible(&c, &f).is_err());
    c.head_branch = Some("train/existing".into());
    assert!(train::eligible(&c, &Fake::ready()).is_err());
    c.head_branch = None;
    assert!(train::eligible(&c, &Fake::ready()).is_err());
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_train_settled_refusals_differ_from_evidence_failures() {
    use crate::pr_train::MemberGateError::{Refused, Unavailable};
    let mut c = change(0, false);
    c.head_branch = Some("feature/example".into());
    let mut f = Fake::ready();
    f.hold = Ok(Some("hold added before landing".into()));
    assert!(matches!(train::eligible(&c, &f), Err(Refused(_))));
    f = Fake::ready();
    f.approval = Err("approval withdrawn during recovery".into());
    assert!(matches!(train::eligible(&c, &f), Err(Refused(_))));
    f = Fake::ready();
    f.ci.as_mut().unwrap().checks[1].outcome = CheckOutcome::Failed;
    assert!(matches!(train::eligible(&c, &f), Err(Refused(_))));
    f = Fake::ready();
    f.hold = Err("hold read failed".into());
    assert!(matches!(train::eligible(&c, &f), Err(Unavailable(_))));
    f = Fake::ready();
    f.ci = Err("CI read failed".into());
    assert!(matches!(train::eligible(&c, &f), Err(Unavailable(_))));
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_unreadable_approval_artifacts_are_unavailable() {
    let (temp, _) = fixture();
    assert!(ready::train_verdict_reads(temp.path(), 7, &[]).is_ok());
    let dir = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("PR-7.json"), "invalid verdict").unwrap();
    assert!(matches!(
        ready::train_verdict_reads(temp.path(), 7, &[]),
        Err(crate::pr_train::MemberGateError::Unavailable(_))
    ));
    record_verdict(temp.path(), "approved");
    assert!(ready::train_verdict_reads(temp.path(), 7, &[]).is_ok());
    let path = dir.join("PR-7.json");
    let target = temp.path().join("approval.json");
    std::fs::rename(&path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(matches!(
        ready::train_verdict_reads(temp.path(), 7, &[]),
        Err(crate::pr_train::MemberGateError::Unavailable(_))
    ));
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_repeated_train_evidence_failures_alert() {
    for source in ["CI", "hold", "approval"] {
        let (temp, _) = fixture();
        let mut c = change(0, false);
        c.head_branch = Some("feature/example".into());
        for _ in 0..3 {
            let mut f = Fake::ready();
            let failure = match source {
                "CI" => {
                    f.ci = Err("CI unavailable".into());
                    train::eligible(&c, &f).unwrap_err()
                }
                "hold" => {
                    f.hold = Err("hold unavailable".into());
                    train::eligible(&c, &f).unwrap_err()
                }
                _ => {
                    let dir = temp.path().join(".aida/review-verdicts");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("PR-7.json"), "invalid verdict").unwrap();
                    ready::train_verdict_reads(temp.path(), 7, &[]).unwrap_err()
                }
            };
            let crate::pr_train::MemberGateError::Unavailable(reason) = failure else {
                panic!("evidence failure must not become ineligibility");
            };
            train_service::record_failure(temp.path(), Some(&reason)).unwrap();
        }
        let state: serde_json::Value = serde_json::from_slice(
            &std::fs::read(temp.path().join(".aida/auto-train/failures.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["count"], 3);
        assert_eq!(state["alert"]["sent"], true);
    }
}

// PR #4382 regression, both ways. Approve head A, then update-branch it with
// a clean merge of main. When the PR's own diff is unchanged the carried
// approval covers the new head and the watcher launches no review. When a main
// edit lands inside the PR hunk's context, the merge is still clean but the
// PR's own diff changed: the proof refuses and the watcher must start a fresh
// review of that head (ruling of 2026-11-27).
// trace:BUG-2719 | ai:claude
#[test]
fn bug2719_clean_update_branch_carries_unless_the_pr_diff_changed() {
    use crate::gate::review_carryover::{tests as fixture, CarryOverRefusal};
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (repo, approved) = fixture::fixture();
    let root = repo.path();
    let coverage_of = |head: &str| {
        let head = head.to_string();
        let approved = approved.clone();
        move || {
            fixture::consumer_coverage(root, &approved, &head)
                .ok()
                .map(|proof| {
                    crate::gate::merge_hold_core::carried_approval_report(&proof)["description"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
        }
    };
    let change_at = |head: &str| {
        let mut c = change(0, false);
        c.id = 42;
        c.head = head.to_string();
        c.head_branch = Some("pr".into());
        c
    };
    let store = Store::open(root, "github:github.com/owner/repo").unwrap();

    // Merge-only head B: main moved far from the PR hunk.
    let carried = fixture::clean_merge(root);
    assert_ne!(carried, approved);
    let c = change_at(&carried);
    let reason = coverage_of(&carried)().expect("a clean merge with an unchanged diff carries");
    assert!(reason.contains(&approved), "{reason}");
    assert_eq!(
        probe_unneeded_with_coverage(&store, &c, coverage_of(&carried)).unwrap(),
        Some(reason.clone())
    );
    let (action, _) = select_with_coverage(&store, &c, None, 2, coverage_of(&carried)).unwrap();
    assert!(
        matches!(&action, Action::Skip(why) if *why == reason),
        "a carried approval launches no review: {action:?}"
    );
    assert!(store
        .load()
        .unwrap()
        .entries
        .get("PR-42")
        .is_none_or(|entry| entry.attempts.is_empty()));

    // Merge-only head C from A: main now edits a line inside the hunk context.
    fixture::git(root, &["checkout", "--quiet", "main"]);
    fixture::set_line(root, "a.txt", 7, "a line 7 — main edit near the PR hunk");
    fixture::commit(root, "main: near the hunk");
    fixture::publish_main(root);
    fixture::git(root, &["checkout", "--quiet", "pr"]);
    fixture::git(root, &["reset", "--quiet", "--hard", &approved]);
    let changed = fixture::clean_merge(root);
    assert_eq!(
        fixture::git(
            root,
            &[
                "rev-list",
                "--count",
                &format!("{approved}..{changed}"),
                "--no-merges",
                "--first-parent"
            ]
        ),
        "0",
        "C adds no commit of its own beyond the merge"
    );
    let refusal = fixture::consumer_coverage(root, &approved, &changed)
        .expect_err("a changed PR diff does not carry");
    // The refusal is the patch-id rule, not some unrelated failure.
    let proof =
        crate::gate::review_carryover::prove_carry_over(root, 42, "main", &approved, &changed);
    assert!(
        matches!(proof, Err(CarryOverRefusal::PatchChanged { .. })),
        "{proof:?} ({refusal})"
    );
    let c = change_at(&changed);
    assert_eq!(
        probe_unneeded_with_coverage(&store, &c, coverage_of(&changed)).unwrap(),
        None
    );
    let (action, _) = select_with_coverage(&store, &c, None, 2, coverage_of(&changed)).unwrap();
    assert!(
        matches!(&action, Action::Dispatch(attempt) if attempt.head == changed),
        "a refused carry starts a fresh review of the new head: {action:?}"
    );
}

// Approved A and landed B touch different lines of the same file. A clean
// base merge must traverse watcher suppression and automatic train admission.
// trace:STORY-2763 | ai:codex
#[test]
fn story2763_watcher_overlapping_clean_merge_fast_train_and_strict_review() {
    use crate::gate::review_carryover::{self as carry, tests as fixture};
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    for strict in [false, true] {
        let (repo, approved) = fixture::fixture();
        let root = repo.path();
        let git = |args: &[&str]| {
            let output = crate::test_git::git_command()
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["checkout", "--quiet", "main"]);
        let content = std::fs::read_to_string(root.join("a.txt")).unwrap();
        fixture::write(
            root,
            "a.txt",
            &content.replace("a line 25", "B landed line 25"),
        );
        if strict {
            fixture::write(
                root,
                ".aida/config.toml",
                "[review]\nfreshness = 'strict'\n",
            );
        }
        fixture::commit(root, "B lands on overlapping path");
        git(&["push", "--quiet", "origin", "main"]);
        git(&["fetch", "--quiet", "origin"]);
        git(&["checkout", "--quiet", "pr"]);
        // Establish the AC6 trigger before merging: A and landed B really
        // overlap by path, although their edits merge without a resolution.
        let fork = fixture::git(root, &["merge-base", "HEAD", "origin/main"]);
        let changed_paths = |tip: &str| {
            fixture::git(root, &["diff", "--name-only", &fork, tip])
                .lines()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        };
        assert!(changed_paths("HEAD").contains("a.txt"));
        assert!(changed_paths("origin/main").contains("a.txt"));
        git(&["merge", "--quiet", "--no-edit", "main"]);
        let head = fixture::head(root);
        assert_ne!(head, approved);
        let mut c = change(0, false);
        c.id = 42;
        c.head = head.clone();
        c.head_branch = Some("pr".into());
        let coverage = || {
            fixture::consumer_coverage(root, &approved, &head)
                .ok()
                .map(|proof| {
                    crate::gate::merge_hold_core::carried_approval_report(&proof)["description"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
        };
        let store = Store::open(root, "github:github.com/owner/repo").unwrap();
        assert_eq!(
            probe_unneeded_with_coverage(&store, &c, coverage)
                .unwrap()
                .is_some(),
            !strict
        );
        let (action, _) = select_with_coverage(&store, &c, None, 2, coverage).unwrap();
        let verdict = fixture::approval(&approved);
        let policy = fixture::policy(&verdict);
        let site = carry::CarryOverSite::read_only(root, Some("main"));
        // Exercise the shipping consumer too: watcher suppression must agree
        // with publication, rather than only with the train's evidence mock.
        let ship = crate::gate::approval::pr_ship_approval_gate(
            root,
            42,
            std::slice::from_ref(&verdict),
            Some(&head),
            &policy,
            false,
            true,
            Some(&site),
        );
        if strict {
            assert!(ship.is_err(), "strict cannot publish the old approval");
        } else {
            assert_eq!(ship.unwrap().as_deref(), Some(head.as_str()));
        }
        let approval = ready::approval_at(42, &[verdict], &head, &policy, &site);
        let mut evidence = Fake::ready();
        evidence.approval = approval;
        evidence.head = Ok(head.clone());
        evidence.ci = Ok(green(&head));
        if strict {
            let Action::Dispatch(attempt) = action else {
                panic!("strict policy must reserve a full review: {action:?}");
            };
            let refusal = evidence.approval.as_ref().unwrap_err();
            assert!(refusal.contains("strict"), "{refusal}");
            assert!(train::eligible(&c, &evidence).is_err());
            // Run the reservation rather than merely inspecting its enum.
            // Strict assurance spends one launch, then accepts only a fresh
            // attested approval at the merged destination head.
            let launches = std::cell::Cell::new(0);
            execute_reservation(
                &store,
                &c.key(),
                &attempt.token,
                |_| Ok(()),
                |_| {
                    launches.set(launches.get() + 1);
                    let verdict = fixture::approval(&head);
                    let policy = fixture::policy(&verdict);
                    assert_eq!(
                        crate::gate::approval::pr_ship_approval_gate(
                            root,
                            42,
                            std::slice::from_ref(&verdict),
                            Some(&head),
                            &policy,
                            false,
                            true,
                            Some(&site),
                        )
                        .unwrap()
                        .as_deref(),
                        Some(head.as_str()),
                        "strict ships only after the merged head is reviewed"
                    );
                    evidence.approval = ready::approval_at(42, &[verdict], &head, &policy, &site);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(launches.get(), 1);
            assert_eq!(evidence.approval.as_ref().unwrap().reviewed, head);
            assert!(evidence.approval.as_ref().unwrap().carried.is_none());
            train::eligible(&c, &evidence).unwrap();
            assert!(matches!(
                ready::evaluate(&c, &evidence),
                (Readiness::Ready, Some(_))
            ));
        } else {
            assert!(matches!(action, Action::Skip(_)), "{action:?}");
            assert!(store
                .load()
                .unwrap()
                .entries
                .get(&c.key())
                .is_none_or(|entry| entry.attempts.is_empty()));
            let approval = evidence.approval.as_ref().unwrap();
            assert_eq!(approval.reviewed, approved);
            assert!(
                approval.carried.is_some(),
                "must exercise proved carry-over"
            );
            train::eligible(&c, &evidence).unwrap();
            assert!(matches!(
                ready::evaluate(&c, &evidence),
                (Readiness::Ready, Some(_))
            ));
            // Carry-over supplies review coverage, never destination CI or
            // permission to bypass an intervening merge hold.
            for outcome in [CheckOutcome::Pending, CheckOutcome::Failed] {
                let mut checks = green(&head);
                checks.checks[1].outcome = outcome;
                evidence.ci = Ok(checks);
                assert!(train::eligible(&c, &evidence).is_err());
            }
            evidence.ci = Ok(green(&head));
            evidence.hold = Ok(Some("hold after carry-over".into()));
            assert!(train::eligible(&c, &evidence).is_err());
            evidence.hold = Ok(None);
            evidence.ci = Ok(green(&approved));
            assert!(
                train::eligible(&c, &evidence).is_err(),
                "CI must cover destination head"
            );
            // A proved carry-over covers this destination only. Re-reading
            // the forge head remains mandatory after approval and CI reads.
            // trace:STORY-2763 | ai:codex
            evidence.ci = Ok(green(&head));
            evidence.head = Ok(approved.clone());
            let refusal = train::eligible(&c, &evidence).unwrap_err();
            assert!(
                matches!(refusal, crate::pr_train::MemberGateError::Refused(ref reason)
                    if reason.contains("head moved")),
                "carry-over must refuse a changed destination: {refusal:?}"
            );
            evidence.head = Err("forge head unavailable".into());
            let refusal = train::eligible(&c, &evidence).unwrap_err();
            assert!(
                matches!(refusal, crate::pr_train::MemberGateError::Unavailable(ref reason)
                    if reason.contains("forge head unavailable")),
                "missing destination evidence must stay unavailable: {refusal:?}"
            );
            evidence.head = Ok(head.clone());
            train::eligible(&c, &evidence).unwrap();
        }
    }
}

// trace:TASK-3108 | ai:codex
#[test]
fn stale_overlap_readiness_requires_clean_merge_under_relaxed_policies() {
    use crate::pr_rebase::StaleBasePolicy::{RefuseOnConflict, RefuseOnOverlap, Warn};
    for policy in [RefuseOnOverlap, RefuseOnConflict, Warn] {
        for conflict in [Some(false), Some(true), None] {
            let mut c = change(3, true);
            c.conflict = conflict;
            let evidence = Fake {
                stale_policy: policy,
                ..Fake::ready()
            };
            let (readiness, approval) = ready::evaluate(&c, &evidence);
            if policy != RefuseOnOverlap && conflict == Some(false) {
                assert_eq!(readiness, Readiness::Ready, "{policy:?}");
                assert!(approval.is_some());
                let message = ready::wake_message("repo", &c, &readiness, &approval.unwrap());
                assert!(!message.body.contains("0 commits behind"));
            } else {
                assert!(
                    matches!(readiness, Readiness::NotReady(_)),
                    "{policy:?}: {conflict:?}"
                );
                assert!(approval.is_none());
            }
        }
    }
}

// Exercise the production config reader and cached merge-tree evidence without forge I/O.
// trace:TASK-3108 | ai:codex
#[test]
fn stale_overlap_live_evidence_reads_project_policy() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for args in [
        vec!["init", "-q"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    std::fs::create_dir(root.join(".aida")).unwrap();
    let repo = forge::Repository::load(root).unwrap();
    let live = ready::Live { root, repo: &repo };
    let mut c = change(3, true);
    c.conflict = Some(false);
    assert!(
        !live.clean_stale_overlap(&c).unwrap(),
        "unset policy retains overlap refusal"
    );
    for policy in ["refuse-on-overlap", "refuse-on-conflict", "warn"] {
        std::fs::write(
            root.join(".aida/config.toml"),
            format!("[review]\nstale_base = \"{policy}\"\n"),
        )
        .unwrap();
        for conflict in [false, true] {
            c.conflict = Some(conflict);
            assert_eq!(
                live.clean_stale_overlap(&c).unwrap(),
                policy != "refuse-on-overlap" && !conflict
            );
        }
    }
    std::fs::write(
        root.join(".aida/config.toml"),
        "[review]\nstale_base = \"typo\"\n",
    )
    .unwrap();
    assert!(live.clean_stale_overlap(&c).is_err());
}

// trace:BUG-2725 | ai:codex
#[test]
fn bug_2725_ready_only_with_clean_merge_and_full_head_ci() {
    let mut evidence = Fake::ready();
    let mut c = change(2, false);
    c.conflict = Some(false);
    assert_eq!(
        ready::evaluate(&c, &evidence).0,
        Readiness::ReadyAfterUpdateBranch { behind: 2 }
    );
    evidence.landing.ci_base_freshness = crate::landing_policy::CiBaseFreshness::CleanMerge;
    assert!(not_ready_with(&evidence, &c).contains("full-tier"));
    c.gitlab = true;
    assert_eq!(
        ready::evaluate(&c, &evidence).0,
        Readiness::ReadyAfterUpdateBranch { behind: 2 }
    );
    c.gitlab = false;
    let rows = &mut evidence.ci.as_mut().unwrap().checks;
    rows.push(check("ci-tier: fast", CheckOutcome::Passed));
    for row in rows.iter_mut() {
        row.run_id = Some("22".into());
    }
    for name in [CI_AGGREGATOR_CHECK, "ci-tier: full"] {
        let mut other = check(name, CheckOutcome::Passed);
        other.workflow_id = Some("other".into());
        other.run_id = Some("99".into());
        rows.push(other);
    }
    assert!(not_ready_with(&evidence, &c).contains("full-tier"));
    let rows = &mut evidence.ci.as_mut().unwrap().checks;
    rows.retain(|row| {
        row.workflow_id == Some(CI_WORKFLOW.to_string()) && row.name != "ci-tier: fast"
    });
    rows.push(check("ci-tier: full", CheckOutcome::Passed));
    for row in rows {
        row.run_id = Some("23".into());
        row.run_attempt = Some(1);
    }
    for overlap in [true, false] {
        c.overlap = Some(overlap);
        c.conflict = Some(false);
        let (decision, approval) = ready::evaluate(&c, &evidence);
        assert_eq!(decision, Readiness::ReadyForTrain);
        let wake = ready::wake_message("repo", &c, &decision, &approval.unwrap());
        assert!(wake.body.contains("`aida pr train 7`"));
        assert!(!wake.body.contains("aida pr ship"));
        c.conflict = Some(true);
        assert!(not_ready_with(&evidence, &c).contains("conflict"));
    }
    c.overlap = Some(true);
    c.conflict = Some(false);
    evidence.ci.as_mut().unwrap().checks[1].run_in_progress = true;
    assert!(not_ready_with(&evidence, &c).contains("unsettled"));
    evidence.ci.as_mut().unwrap().checks[1].run_in_progress = false;
    evidence.landing.mode = crate::landing_policy::LandingMode::ReviewGated;
    assert!(not_ready_with(&evidence, &c).contains("overlapping paths"));
}

// trace:STORY-2897 | ai:codex
#[test]
fn story_2897_s1b_covered_red_requires_fresh_base() {
    let mut f = Fake::ready();
    f.landing.mode = crate::landing_policy::LandingMode::ReviewGated;
    f.ci.as_mut().unwrap().checks = vec![
        check(crate::landing_policy::MERGE_HOLD_GATE, CheckOutcome::Passed),
        check(CI_AGGREGATOR_CHECK, CheckOutcome::Failed),
    ];
    assert!(not_ready(&f, &change(0, false)).contains("CI failed"));
    f.episode = Some((format!("{HEAD:040x}"), vec![CI_AGGREGATOR_CHECK.into()]));
    assert_eq!(ready::evaluate(&change(0, false), &f).0, Readiness::Ready);
    assert!(not_ready(&f, &change(1, false)).contains("full-tier CI"));
    f.ci.as_mut()
        .unwrap()
        .checks
        .push(check("other", CheckOutcome::Failed));
    assert!(not_ready(&f, &change(0, false)).contains("CI failed"));
    f.ci.as_mut().unwrap().checks.pop();
    f.ci.as_mut().unwrap().checks[0].outcome = CheckOutcome::Pending;
    assert!(not_ready(&f, &change(0, false)).contains("has not reported success"));
}

/// A behind change, clean merge, green FULL run 23: ready for the train.
// trace:TASK-3879 | ai:claude
fn train_ready() -> (Fake, forge::Change) {
    let mut f = Fake::ready();
    f.landing.ci_base_freshness = crate::landing_policy::CiBaseFreshness::CleanMerge;
    let rows = &mut f.ci.as_mut().unwrap().checks;
    rows.push(check("ci-tier: full", CheckOutcome::Passed));
    for row in rows.iter_mut() {
        row.run_id = Some("23".into());
        row.run_attempt = Some(1);
    }
    let mut c = change(2, true);
    c.conflict = Some(false);
    c.head_branch = Some("feature/example".into());
    assert_eq!(ready::evaluate(&c, &f).0, Readiness::ReadyForTrain);
    (f, c)
}

// AC2 (1): newer label-only runs are looked past; any other newer run decides.
// trace:TASK-3879 | ai:claude
#[test]
fn task_3879_ac2_readiness_looks_past_newer_label_only_runs() {
    let (mut f, c) = train_ready();
    f.runs
        .extend([ci_run(25, 3, "skipped"), ci_run(24, 2, "skipped")]);
    assert_eq!(ready::evaluate(&c, &f).0, Readiness::ReadyForTrain);
    let mut push = ci_run(26, 4, "skipped");
    push["event"] = "push".into();
    for newer in [ci_run(26, 4, "failure"), ci_run(26, 4, "success"), push] {
        f.runs.push(newer);
        assert!(not_ready(&f, &c).contains("CI"));
        f.runs.pop();
    }
}

// AC2 (3): the fake's run listing goes through the production selector.
// trace:TASK-3879 | ai:claude
#[test]
fn task_3879_ac2_readiness_tests_drive_the_real_ci_run_selector() {
    let (mut f, c) = train_ready();
    let mut foreign = ci_run(24, 2, "success");
    foreign["workflow_id"] = serde_json::json!(1);
    f.runs.push(foreign);
    assert!(not_ready(&f, &c).contains("another workflow or head"));
    let (mut f, c) = train_ready();
    f.runs[0]["run_attempt"] = serde_json::json!(2);
    assert!(not_ready(&f, &c).contains("attempt is unsettled"));
}

// AC2 (2): admission needs the readiness verdict; every row where admission
// refused and the report admits still refuses.
// trace:TASK-3879 | ai:claude
#[test]
fn task_3879_ac2_auto_train_admission_follows_readiness_and_never_widens() {
    use crate::pr_train::MemberGateError::Refused;
    let refused = |c: &forge::Change, f: &Fake, why: &str| match train::eligible(c, f) {
        Err(Refused(r)) => assert!(r.contains(why), "{why}: {r}"),
        other => panic!("{why}: {other:?}"),
    };
    let (f, c) = train_ready();
    assert!(train::eligible(&c, &f).is_ok());
    // Narrowed: admission never read the base or the FULL run.
    let mut conflict = c.clone();
    conflict.conflict = Some(true);
    refused(&conflict, &f, "conflict");
    let mut strict = train_ready().0;
    strict.landing = Default::default();
    refused(&c, &strict, "overlapping paths");
    let mut red_full = train_ready().0;
    red_full.runs.push(ci_run(24, 2, "failure"));
    refused(&c, &red_full, "FULL CI");
    // Kept: the report says ready, admission still refuses.
    let mut up_to_date = change(0, false);
    let ready_now = |c: &forge::Change, f: &Fake| ready::evaluate(c, f).0 == Readiness::Ready;
    for branch in [None, Some("train/existing".to_string())] {
        up_to_date.head_branch = branch;
        assert!(ready_now(&up_to_date, &Fake::ready()));
        refused(&up_to_date, &Fake::ready(), "branch");
    }
    up_to_date.head_branch = Some("feature/example".into());
    let mut old = Fake::ready();
    old.approval.as_mut().unwrap().reviewed = "old-head".into();
    assert!(ready_now(&up_to_date, &old));
    refused(&up_to_date, &old, "cover the head");
    let mut covered_red = Fake::ready();
    covered_red.landing.mode = crate::landing_policy::LandingMode::ReviewGated;
    covered_red.ci.as_mut().unwrap().checks = vec![
        check(crate::landing_policy::MERGE_HOLD_GATE, CheckOutcome::Passed),
        check(CI_AGGREGATOR_CHECK, CheckOutcome::Failed),
    ];
    covered_red.episode = Some((format!("{HEAD:040x}"), vec![CI_AGGREGATOR_CHECK.into()]));
    assert!(ready_now(&up_to_date, &covered_red));
    refused(&up_to_date, &covered_red, "not green");
}

// AC2 (4): an invalid default-branch mode never enables the clean-merge train.
// trace:TASK-3879 | ai:claude
#[test]
fn task_3879_ac2_invalid_landing_mode_never_enables_clean_merge() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = |args: &str| {
        let mut git = crate::test_git::git_command();
        assert!(git
            .current_dir(root)
            .args(args.split(' '))
            .status()
            .unwrap()
            .success());
    };
    git("init -q -b main");
    git("remote add origin https://github.com/owner/repo.git");
    std::fs::create_dir(root.join(".aida")).unwrap();
    let repo = forge::Repository::load(root).unwrap();
    let live = ready::Live { root, repo: &repo };
    for (mode, enabled) in [("yolo", false), ("ci-gated", true), ("", false)] {
        std::fs::write(
            root.join(".aida/config.toml"),
            format!("[landing]\nmode = \"{mode}\"\nci_base_freshness = \"clean-merge\"\n"),
        )
        .unwrap();
        git("add .aida/config.toml");
        git("-c user.name=f -c user.email=f@test commit -q -m policy");
        assert_eq!(live.clean_merge_train(), enabled, "mode {mode:?}");
    }
}
