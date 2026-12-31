//! BUG-3123: an approval counts only from a reviewer grant, an advisor grant
//! or a person at the terminal. Request-changes stay as they were for every
//! seat, and a change that has already landed is not judged again.
// trace:BUG-3123 | ai:claude

use super::*;
use crate::gate::review_verdict::{self as rv, RecordedVerdict, RecorderAttestation, VerdictKind};
use crate::gate::seat_authority as sa;
use crate::gate::ship::{approval_authority_refusal, ApprovalAuthorityRefusal};

const SPEC: &str = "BUG-93123";
const PR: u64 = 93123;
const BRANCH: &str = "bug-93123-work";

/// Every seat name the program knows, and whether a grant for it approves.
const DECIDED: &[(&str, bool)] = &[
    ("reviewer", true),
    ("advisor", true),
    ("implementer", false),
    ("product", false),
    ("integrator", false),
    ("guest", false),
    ("requester", false),
    ("human", false),
    ("auditor", false),
    ("dispatch", false),
    ("orchestrator", false),
    ("operator", false),
    ("integration", false),
    ("dialog", false),
    ("review-publication", false),
    ("", false),
    (" reviewer", false),
    ("Reviewer", false),
];

fn decided(seat: &str) -> bool {
    DECIDED
        .iter()
        .find(|(name, _)| *name == seat)
        .unwrap_or_else(|| panic!("decide whether {seat} may approve"))
        .1
}

#[test]
fn bug_3123_every_seat_the_program_knows_is_decided() {
    let known = crate::role::STARTER_ROLES
        .iter()
        .map(|(name, _, _)| *name)
        .chain(crate::role::AGENT_ROLES.iter().copied())
        .chain(sa::BASELINE_SEATS.iter().copied())
        .chain(sa::FOLD_SEATS.iter().copied())
        .chain(crate::seat_occupancy::config::MAPPED_SEATS.iter().copied())
        .chain(crate::lane_liveness::ROUTES.iter().map(|r| r.seat))
        .chain(crate::agent_registry::POOL_ROLES.iter().copied())
        .chain(aida_core::team::core_role_names())
        .chain([
            crate::gate::dispatch_deps::HUMAN_ROUTE,
            crate::seat_occupancy::ORCHESTRATOR,
            crate::gate::mandate::MANDATE_SEAT,
            crate::mail_backlog::OPERATOR_SEAT,
            crate::advisor_handshake::ADVISOR_ROLE,
            crate::codex_native_sandbox::GATE_LEDGER_ROLE,
        ]);
    for seat in known {
        for name in std::iter::once(seat.to_string()).chain(sa::builtin_default_delegations(seat)) {
            decided(&name);
        }
    }
}

/// A guard seated by a grant whose seat is exactly `seat` (the mint trims
/// names, so an odd one is written onto a reviewer grant afterwards).
fn seated(
    root: &Path,
    seat: &str,
    extra: &[(&'static str, Option<&str>)],
) -> (AmbientGuard, sa::SeatGrant) {
    let mut pins = vec![
        ("AIDA_PROJECT_ROOT", root.to_str()),
        ("AIDA_DRIVE_ROOT", root.to_str()),
        ("AIDA_REVIEW_VERDICT_FILE", None),
        ("AIDA_SESSION_ID", Some("bug3123-reviewer-session")),
    ];
    pins.extend_from_slice(extra);
    let mint = if seat.trim().is_empty() || seat == " reviewer" {
        "reviewer"
    } else {
        seat
    };
    let guard = AmbientGuard::hermetic_with_seat_and(root, mint, &[], &pins);
    let id = sa::current_grant(root).expect("seated").id;
    let grant = sa::test_support::rewrite_grant(&id, |g| g.seat = seat.to_string());
    (guard, grant)
}

type AmbientGuard = crate::test_env::AmbientGuard;

fn record(root: &Path, head: &str, verdict: &str) -> anyhow::Result<()> {
    let subject = crate::ReviewPrSubject {
        head_ref: BRANCH.into(),
        commit_subjects: Vec::new(),
    };
    let findings = if verdict == "approved" {
        vec![]
    } else {
        vec!["fix it".to_string()]
    };
    crate::with_review_pr_subject(subject, || {
        crate::handle_review_record_fixture_at(
            root.to_path_buf(),
            SPEC,
            verdict,
            Some(head),
            Some(BRANCH),
            Some("reviewed"),
            &findings,
            &[],
            Some(PR),
        )
    })
}

fn ship_refusal(root: &Path, v: &RecordedVerdict) -> Option<ApprovalAuthorityRefusal> {
    let candidates = std::slice::from_ref(v);
    let policy =
        crate::gate::approval::ship_approval_policy(root, &[SPEC.into()], Some(BRANCH), candidates);
    approval_authority_refusal(candidates, &policy)
}

fn promotion(root: &Path, v: &RecordedVerdict) -> Result<(), String> {
    let candidates = std::slice::from_ref(v);
    let policy =
        crate::gate::approval::ship_approval_policy(root, &[SPEC.into()], Some(BRANCH), candidates);
    crate::gate::approval::approval_authority_of(PR, candidates, &policy, true)
}

fn recorded(root: &Path) -> Option<RecordedVerdict> {
    rv::read_recorded_verdict(root, SPEC)
}

/// An approval as an older binary wrote it: the ledger row made by hand,
/// with a valid grant for `grant`'s seat.
fn written_before(root: &Path, head: &str, grant: &sa::SeatGrant, closed: bool) -> RecordedVerdict {
    written(root, head, &attested(head, grant), closed)
}

fn attested(head: &str, grant: &sa::SeatGrant) -> RecorderAttestation {
    RecorderAttestation {
        sha: head.into(),
        seat: Some(grant.seat.clone()),
        grant_id: Some(grant.id.clone()),
        identity: vec!["session:bug3123-older-recorder".into()],
        grant_binding: grant.binding.clone(),
        ..Default::default()
    }
}

fn written(root: &Path, head: &str, att: &RecorderAttestation, closed: bool) -> RecordedVerdict {
    let now = chrono::Utc::now().to_rfc3339();
    let mut obj = serde_json::json!({"verdict": "approved", "reviewed_sha": head,
        "reviewed_branch": BRANCH, "recorded_by": "an older binary", "recorded_at": now,
        "recorder_attestation": att});
    if closed {
        obj["closed_by_merge"] = serde_json::json!(head);
        obj["closed_at"] = serde_json::json!(now);
    }
    rv::write_verdict_object(&rv::verdict_path(root, SPEC), obj.as_object().unwrap()).unwrap();
    recorded(root).expect("the hand-written row reads back")
}

/// (a) + (b): every seat at recording; an approval only from the list, a
/// request-changes from every seat but the implementer, as before.
#[test]
fn bug_3123_recording_takes_an_approval_only_from_the_list() {
    for (seat, approves) in DECIDED {
        let root = tempfile::tempdir().unwrap();
        let head = crate::test_git::commit_fixture(root.path());
        let (_guard, _) = seated(
            root.path(),
            seat,
            &[("AIDA_AGENT_NAME", Some("bug3123-agent"))],
        );
        let result = record(root.path(), &head, "approved");
        if *approves {
            result.unwrap_or_else(|e| panic!("{seat:?}: {e:#}"));
            let v = recorded(root.path()).expect("recorded");
            assert_eq!(ship_refusal(root.path(), &v), None, "{seat:?}");
        } else {
            let err = format!("{:#}", result.expect_err(seat));
            let expected = if seat.trim() != *seat || seat.is_empty() || *seat == "dialog" {
                // No roster allows such a name (`dialog` is read as the
                // advisor): the grant check refuses first.
                "was rejected".to_string()
            } else if *seat == "implementer" {
                "implementer seat cannot record".to_string()
            } else {
                format!("refused: a `{seat}` seat cannot record an approval; request changes")
            };
            assert!(err.contains(&expected), "{seat:?}: {err}");
            // Round 2: who may approve and how stands behind every diagnosis.
            assert!(err.ends_with(rv::APPROVAL_ROUTES), "{seat:?}: {err}");
            assert!(recorded(root.path()).is_none(), "{seat:?}");
        }
        // The fixture spec is not in the store, so parking it fails after
        // the refusal is recorded; the record is what this asks.
        let changes = record(root.path(), &head, "request-changes");
        let kind = recorded(root.path()).map(|v| v.kind);
        if matches!(*seat, "implementer" | "" | " reviewer" | "dialog") {
            assert!(kind.is_none(), "{seat:?}: {changes:?}");
            let err = format!("{:#}", changes.expect_err(seat));
            assert!(!err.contains(rv::APPROVAL_ROUTES), "{seat:?}: {err}");
        } else {
            assert_eq!(
                kind,
                Some(VerdictKind::RequestChanges),
                "{seat:?}: {changes:?}"
            );
        }
    }
}

/// (a) at ship and (d): an approval of every seat written before this change;
/// the open change ships only on the list, and the refusal says who may.
#[test]
fn bug_3123_an_earlier_approval_of_another_seat_does_not_ship() {
    for (seat, approves) in DECIDED {
        let root = tempfile::tempdir().unwrap();
        let head = crate::test_git::commit_fixture(root.path());
        let (_guard, grant) = seated(root.path(), seat, &[]);
        let v = written_before(root.path(), &head, &grant, false);
        let refusal = ship_refusal(root.path(), &v);
        if *approves {
            assert_eq!(refusal, None, "{seat:?}");
            continue;
        }
        let Some(ApprovalAuthorityRefusal::Unattested { reason, .. }) = refusal else {
            panic!("{seat:?}: {refusal:?}");
        };
        if !matches!(*seat, "implementer" | "") {
            let expected = format!(
                "recorded by a `{seat}` seat; {} record",
                rv::APPROVAL_SEATS_TEXT
            );
            assert!(reason.contains(&expected), "{seat:?}: {reason}");
        }
        let text = crate::gate::ship::approval_authority_refusal_message(
            PR,
            &ApprovalAuthorityRefusal::Unattested {
                recorded_by: String::new(),
                reason,
            },
        );
        assert!(!text.contains("non-implementer"), "{text}");
        // (b): its request-changes is authorized as before.
        let att = v.attestation.as_ref().unwrap();
        let old_rule = !matches!(*seat, "implementer" | "");
        assert_eq!(
            att.authorizes(Some(&head), VerdictKind::RequestChanges),
            old_rule,
            "{seat:?}"
        );
        assert!(
            !att.authorizes(Some(&head), VerdictKind::Approved),
            "{seat:?}"
        );
    }
}

/// (e): a person at the terminal approves with no grant, a product grant or
/// a reviewer grant; the flag without its receipt gives nothing.
#[test]
fn bug_3123_a_person_approves_by_the_receipt_never_by_the_flag() {
    for seat in [None, Some("product"), Some("reviewer")] {
        let root = tempfile::tempdir().unwrap();
        let head = crate::test_git::commit_fixture(root.path());
        let person = [("AIDA_AGENT_NAME", None), ("AIDA_AGENT_TYPE", None)];
        let _guard = match seat {
            Some(seat) => seated(root.path(), seat, &person).0,
            None => AmbientGuard::hermetic_and(
                root.path(),
                None,
                &[
                    ("AIDA_PROJECT_ROOT", root.path().to_str()),
                    ("AIDA_DRIVE_ROOT", root.path().to_str()),
                    ("AIDA_REVIEW_VERDICT_FILE", None),
                    ("AIDA_SESSION_ID", Some("bug3123-person-session")),
                    ("AIDA_AGENT_NAME", None),
                    ("AIDA_AGENT_TYPE", None),
                ],
            ),
        };
        crate::gate::solo_review::with_test_human_terminal("yes", || {
            record(root.path(), &head, "approved")
        })
        .unwrap_or_else(|e| panic!("{seat:?}: {e:#}"));
        let v = recorded(root.path()).expect("recorded");
        let att = v.attestation.clone().unwrap();
        assert!(att.human_at_tty && att.receipt_id.is_some(), "{att:?}");
        assert_eq!(att.seat.as_deref(), seat);
        assert_eq!(ship_refusal(root.path(), &v), None, "{seat:?}");
        if seat != Some("product") {
            continue;
        }
        let other = crate::gate::review_authority::write_human_receipt(
            "0123456789abcdef0123456789abcdef01234567",
            SPEC,
            &att.identity,
            false,
            true,
        )
        .unwrap();
        for receipt in [None, Some(other), Some(uuid::Uuid::new_v4().to_string())] {
            let mut forged = v.clone();
            forged.attestation.as_mut().unwrap().receipt_id = receipt.clone();
            assert!(ship_refusal(root.path(), &forged).is_some(), "{receipt:?}");
        }
    }
}

/// (h): the author's own session is refused also with an advisor grant.
#[test]
fn bug_3123_the_author_with_an_advisor_grant_is_still_refused() {
    let root = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(root.path());
    let l =
        super::bug_1918_review_authority_tests::lease("aaaa3123bbbb", SPEC, root.path().join("wt"));
    {
        let _env =
            crate::test_env::EnvVarsGuard::apply(&[("AIDA_SESSION_ID", Some("bug3123-author"))]);
        record_authoring_lease(root.path(), &l);
    }
    let _guard = AmbientGuard::hermetic_with_seat_and(
        root.path(),
        "advisor",
        &[],
        &[("AIDA_SESSION_ID", Some("bug3123-author"))],
    );
    let err = crate::handle_review_record_at(
        root.path().to_path_buf(),
        SPEC,
        "approved",
        Some(&head),
        Some("main"),
        Some("lgtm"),
        &[],
        &[],
        None,
    )
    .expect_err("the author does not approve its own work");
    assert!(
        err.to_string().contains("cannot approve its own work"),
        "{err}"
    );
}

/// (i) + (j) + (k): a landed change keeps its answer in the views; the same
/// closed record gives no credit at ship or at promotion; an open approval
/// of a seat off the list needs review and promotes nothing.
#[test]
fn bug_3123_a_landed_change_is_not_judged_again() {
    let root = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(root.path());
    let (_guard, reviewer) = seated(root.path(), "reviewer", &[]);
    let product = sa::test_support::mint_grant_for(
        root.path(),
        aida_core::team::HERMETIC_TEST_USER,
        "product",
        &[],
    );
    let product = sa::read_grant(&product).unwrap();
    let view = |v: &RecordedVerdict, relation| {
        rv::review_actionability(root.path(), SPEC, Some(v), relation)
    };
    let shown = || {
        let (_, display, _) =
            crate::review_verdict_show_body(root.path(), SPEC, |_| rv::TipRelation::Unknown)
                .unwrap();
        display["actionability"].clone()
    };
    let promotion = |v: &RecordedVerdict| promotion(root.path(), v);
    for grant in [&reviewer, &product] {
        let closed = written_before(root.path(), &head, grant, true);
        assert_eq!(
            view(&closed, rv::TipRelation::Unknown),
            rv::ReviewActionability::Resolved,
            "{}",
            grant.seat
        );
        assert_eq!(shown(), "resolved", "{}", grant.seat);
        assert_eq!(
            ship_refusal(root.path(), &closed),
            Some(ApprovalAuthorityRefusal::NoApproval)
        );
        assert!(promotion(&closed).is_err(), "{}", grant.seat);
        assert!(
            !crate::gate::review_approval::independent_approval_authorized(
                root.path(),
                &[SPEC.into()],
                Some(BRANCH),
                &closed
            )
        );

        let open = written_before(root.path(), &head, grant, false);
        let on_list = grant.seat == "reviewer";
        let expected = if on_list {
            rv::ReviewActionability::Resolved
        } else {
            rv::ReviewActionability::NeedsReview
        };
        assert_eq!(
            view(&open, rv::TipRelation::AtReviewedSha),
            expected,
            "{}",
            grant.seat
        );
        match promotion(&open) {
            Ok(()) => assert!(on_list),
            Err(why) => {
                assert!(!on_list, "{why}");
                assert!(
                    why.contains("a `product` seat") && why.contains(rv::APPROVAL_SEATS_TEXT),
                    "{why}"
                );
            }
        }
    }
    // A closed refusal reads resolved, as before.
    let mut refusal = written_before(root.path(), &head, &product, true);
    refusal.kind = VerdictKind::RequestChanges;
    assert_eq!(
        view(&refusal, rv::TipRelation::Unknown),
        rv::ReviewActionability::Resolved
    );
}

/// Round 2 (2): a valid grant off the list with no agent attribution meets
/// the terminal check; the refusal of its approval keeps that diagnosis and
/// says who may approve, the refusal of its request-changes does not.
#[test]
fn bug_3123_a_grant_without_attribution_is_told_who_may_approve() {
    let root = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(root.path());
    let unnamed = [("AIDA_AGENT_NAME", None), ("AIDA_AGENT_TYPE", None)];
    let (_guard, _) = seated(root.path(), "product", &unnamed);
    let no_terminal = crate::gate::solo_review::TEST_NO_TERMINAL;
    for (verdict, told) in [("approved", true), ("request-changes", false)] {
        let err = crate::gate::solo_review::with_test_human_terminal(no_terminal, || {
            record(root.path(), &head, verdict)
        })
        .expect_err(verdict);
        let err = format!("{err:#}");
        assert!(
            err.contains("a valid product seat grant was found"),
            "{err}"
        );
        assert_eq!(err.ends_with(rv::APPROVAL_ROUTES), told, "{err}");
        assert!(recorded(root.path()).is_none(), "{verdict}");
    }
}

/// Round 2 (1): a person's approval beside a product grant, once landed,
/// keeps the proof main chose: the grant. Main answered resolved for a valid
/// grant whose receipt is gone, and needs-review for a grant that is not
/// valid beside a receipt that is there. Open, the same records follow the
/// new rule; closed, the ship and the promotion check refuse them.
#[test]
fn bug_3123_a_landed_record_keeps_the_proof_main_chose() {
    use rv::ReviewActionability::{NeedsReview, Resolved};
    let root = tempfile::tempdir().unwrap();
    let head = crate::test_git::commit_fixture(root.path());
    let (_guard, product) = seated(root.path(), "product", &[]);
    let identity = vec!["session:bug3123-older-recorder".to_string()];
    let receipt =
        crate::gate::review_authority::write_human_receipt(&head, SPEC, &identity, false, true)
            .unwrap();
    let gone = uuid::Uuid::new_v4().to_string();
    let not_valid = uuid::Uuid::new_v4().to_string();
    let view = |v: &RecordedVerdict, relation| {
        rv::review_actionability(root.path(), SPEC, Some(v), relation)
    };
    for (grant, receipt, on_main, open_answer) in [
        (&product.id, &gone, Resolved, NeedsReview),
        (&not_valid, &receipt, NeedsReview, Resolved),
    ] {
        let att = RecorderAttestation {
            grant_id: Some(grant.clone()),
            human_at_tty: true,
            receipt_id: Some(receipt.clone()),
            ..attested(&head, &product)
        };
        let closed = written(root.path(), &head, &att, true);
        assert_eq!(view(&closed, rv::TipRelation::Unknown), on_main, "{att:?}");
        assert_eq!(
            ship_refusal(root.path(), &closed),
            Some(ApprovalAuthorityRefusal::NoApproval)
        );
        assert!(promotion(root.path(), &closed).is_err(), "{att:?}");
        let open = written(root.path(), &head, &att, false);
        let answer = view(&open, rv::TipRelation::AtReviewedSha);
        assert_eq!(answer, open_answer, "{att:?}");
        let ships = ship_refusal(root.path(), &open).is_none();
        assert_eq!(ships, open_answer == Resolved, "{att:?}");
    }
}
