//! STORY-4458 slice 3A, PR 2a: a grant that was put away is still EVIDENCE
//! OF THE PAST ([`read_grant_evidence`]): a recorded approval keeps its
//! credit, and the operator's principal is still known. It gives no right of
//! today. A broken live record is never replaced by its archived copy. Each
//! test looks at the answer before and after the record is moved by hand
//! into the made-up archive of the temp home.
// trace:STORY-4458 | ai:claude
use super::story_4458_archive_lookup_tests::*;
use super::*;
use crate::gate::review_verdict::{RecordedVerdict, RecorderAttestation, VerdictKind};
use crate::gate::test_support::HERMETIC_TEST_USER as USER;

const SHA: &str = "4458aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(super) const OTHER: &str = "other-operator";

fn hours(h: i64) -> DateTime<Utc> {
    Utc::now() + Duration::hours(h)
}

/// Issued three hours ago, expired an hour ago: a record the mover takes.
fn ended(g: &mut SeatGrant) {
    g.issued_at = hours(-3);
    g.expires_at = hours(-1);
}

/// An approval recorded at `at` by grant `id` for `seat`.
pub(super) fn approval(id: &str, seat: &str, at: DateTime<Utc>) -> RecordedVerdict {
    RecordedVerdict {
        kind: VerdictKind::Approved,
        raw: "approved".into(),
        reviewed_sha: Some(SHA.into()),
        recorded_at: Some(at.to_rfc3339()),
        attestation: Some(RecorderAttestation {
            sha: SHA.into(),
            seat: Some(seat.into()),
            grant_id: Some(id.into()),
            identity: vec!["session:reviewer".into()],
            grant_binding: vec!["proc:7@111".into()],
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Whether the review gate's own check credits `v`.
pub(super) fn credited(root: &Path, v: &RecordedVerdict) -> bool {
    let keys =
        crate::gate::review_authority::verified_authority_keys(root, std::slice::from_ref(v));
    !keys.is_empty()
}

/// The roster also lets `who` hold `seats`.
pub(super) fn allow(root: &Path, who: &str, seats: &[&str]) {
    let seed = test_support::mint_grant_for(root, who, seats[0], seats);
    std::fs::remove_file(grant_path(&seed).unwrap()).unwrap();
}

/// A recorded approval keeps its credit when its grant, a delegated
/// reviewer's parent, or both are put away.
#[test]
fn story_4458_a_recorded_approval_keeps_its_credit() {
    let fx = fixture();
    allow(&fx.root, USER, &["advisor", "reviewer"]);
    let own = fx.put(1, ended);
    let parent = fx.put(2, |g| {
        ended(g);
        g.delegable_seats = vec!["reviewer".into()];
    });
    let child = fx.put(3, |g| {
        ended(g);
        g.seat = "reviewer".into();
        g.parent_grant_id = Some(parent.clone());
    });
    let mine = approval(&own, "advisor", hours(-2));
    let theirs = approval(&child, "reviewer", hours(-2));
    assert!(
        credited(&fx.root, &mine) && credited(&fx.root, &theirs),
        "live"
    );
    put_away(&own);
    put_away(&parent);
    assert!(credited(&fx.root, &mine), "its grant put away");
    assert!(credited(&fx.root, &theirs), "the parent put away");
    put_away(&child);
    assert!(credited(&fx.root, &theirs), "both put away");
}

/// Outside the window of a put-away grant, or after its revocation, an
/// approval has no credit, as with the live record.
#[test]
fn story_4458_a_put_away_grant_credits_only_its_window() {
    let fx = fixture();
    let id = fx.put(1, |g| {
        ended(g);
        g.revoked_at = Some(hours(-1) - Duration::minutes(30));
    });
    let answers = || {
        [-2, -4, -1, 0].map(|h| {
            credited(
                &fx.root,
                &approval(&id, "advisor", hours(h) - Duration::minutes(10)),
            )
        })
    };
    // Inside; before the issue; after the revocation; after the expiry.
    let live = answers();
    assert_eq!(live, [true, false, false, false]);
    put_away(&id);
    assert_eq!(answers(), live);
}

/// A put-away grant gives no right of today: it is not presented (approve),
/// the dispatch re-check refuses it, no renewal covers it, and no child is
/// issued from it; an in-date record put away by hand neither.
#[test]
fn story_4458_a_put_away_grant_gives_no_right_now() {
    let mut fx = fixture();
    for (n, edit) in [
        (1, ended as fn(&mut SeatGrant)),
        (2, |_: &mut SeatGrant| {}),
    ] {
        let id = fx.put(n, edit);
        let now = Utc::now();
        let before = matches!(fx.live_check(&id), GrantCheck::Valid(_));
        assert_eq!(before, n == 2, "{n}: live");
        put_away(&id);
        // Evidence only once it has ended.
        assert_eq!(read_grant_evidence(&id).is_ok(), n == 1, "{n}");
        // Approve: the presented grant is refused, by both verdicts.
        refusal(&fx.check(&id));
        refusal(&fx.present(&id, now));
        // Dispatch: both re-checks read the live record first, and refuse.
        assert!(read_grant(&id).is_err());
        // `grant_authorized_at` alone: neither is valid now.
        let binding = fx.template.binding.clone();
        let valid_now = grant_authorized_at(&fx.root, &id, "advisor", now, &binding);
        assert!(!valid_now, "{n}");
        // Renew: neither the operator's renewal nor the relay's.
        let report = extend_grants(&fx.root, &fx.root, USER, hours(2), now).unwrap();
        assert!(report.grants.iter().all(|g| g.id != id), "{n}");
        assert!(renewable_parent(&fx.root, &id, Duration::hours(1)).is_err());
        // A child.
        let child = issue_launch_child_with_delegation(&fx.root, "advisor", "kid", false, &[]);
        assert!(child.is_err(), "{n}");
    }
}

/// A live child of a parent that was put away by hand while in date: no
/// right now and no credit, as for a missing parent. Once the parent has
/// ended, an approval from within its window has its credit.
#[test]
fn story_4458_a_put_away_parent_is_evidence_once_it_has_ended() {
    let fx = fixture();
    allow(&fx.root, USER, &["advisor", "reviewer"]);
    let parent = fx.put(1, |g| {
        g.issued_at = hours(-3);
        g.delegable_seats = vec!["reviewer".into()];
    });
    let child = fx.put(2, |g| {
        g.issued_at = hours(-3);
        g.seat = "reviewer".into();
        g.parent_grant_id = Some(parent.clone());
    });
    let theirs = approval(&child, "reviewer", hours(-2));
    let binding = &fx.template.binding;
    let answers = || {
        let now = grant_authorized_at(&fx.root, &child, "reviewer", Utc::now(), binding);
        (credited(&fx.root, &theirs), now)
    };
    assert_eq!(answers(), (true, true), "live");
    put_away(&parent);
    assert_eq!(answers(), (false, false), "put away in date");
    let record = archived_record(&parent).unwrap();
    for (what, expires, revoked) in [
        ("ended", hours(-1), None),
        (
            "revoked from ten minutes on",
            record.expires_at,
            Some(Utc::now() + Duration::minutes(10)),
        ),
    ] {
        let mut record = record.clone();
        (record.expires_at, record.revoked_at) = (expires, revoked);
        std::fs::write(archived_path(&parent), serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(answers(), (true, false), "{what}");
    }
}

/// The principal, the status rows and what a renewal does, with the
/// session's grant of `OTHER` at `session`. Live files are put back after.
pub(super) fn operator_answers(
    root: &Path,
    session: &str,
) -> (String, serde_json::Value, Vec<String>) {
    let dir = grant_dir().unwrap();
    let live: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .map(|p| (std::fs::read(&p).unwrap(), p))
        .collect();
    let now = Utc::now();
    let principal = inventory_principal(read_grant_noting_absence);
    let mut status = serde_json::to_value(operator_grant_inventory(root, root, now)).unwrap();
    status["grants"]
        .as_array_mut()
        .unwrap()
        .retain(|g| g["id"] != session);
    let report = extend_grants(root, root, &principal, hours(2), now).unwrap();
    let renewal = report
        .grants
        .iter()
        .filter(|g| g.id != session)
        .map(|g| format!("{} {:?}", g.id, g.outcome))
        .collect();
    for (bytes, path) in live {
        std::fs::write(path, bytes).unwrap();
    }
    (principal, status, renewal)
}

/// Two principals, the session's grant ended and put away: the principal
/// chosen, the status and the renewal's set stay those of the live record.
#[test]
fn story_4458_two_principals_keep_the_sessions_principal() {
    let mut fx = fixture();
    allow(&fx.root, OTHER, &["advisor"]);
    let theirs = |g: &mut SeatGrant| g.principal = OTHER.into();
    let session = fx.put(1, |g| {
        theirs(g);
        ended(g);
    });
    fx.put(2, theirs);
    fx.put(3, theirs);
    fx.put(4, |_| {});
    fx.env.set_key(GRANT_ENV, &session);
    let before = operator_answers(&fx.root, &session);
    assert_eq!(before.0, OTHER);
    assert_eq!(before.2.len(), 2, "{:?}", before.2);
    put_away(&session);
    assert_eq!(operator_answers(&fx.root, &session), before);
}

/// A live record that is broken or names another id, beside a good archived
/// copy: an error, never the copy. Two good records: the live one answers.
#[test]
fn story_4458_a_broken_live_record_is_not_replaced_by_its_copy() {
    let mut fx = fixture();
    allow(&fx.root, OTHER, &["advisor", "reviewer"]);
    let theirs = |g: &mut SeatGrant| {
        g.principal = OTHER.into();
        g.delegable_seats = vec!["reviewer".into()];
        ended(g);
    };
    let own = fx.put(1, theirs);
    let parent = fx.put(2, theirs);
    let child = fx.put(3, |g| {
        theirs(g);
        g.seat = "reviewer".into();
        g.parent_grant_id = Some(parent.clone());
    });
    let mine = approval(&own, "advisor", hours(-2));
    let delegated = approval(&child, "reviewer", hours(-2));
    fx.env.set_key(GRANT_ENV, &own);
    assert!(credited(&fx.root, &mine) && credited(&fx.root, &delegated));
    assert_eq!(inventory_principal(read_grant_noting_absence), OTHER);
    for id in [&own, &parent] {
        std::fs::copy(grant_path(id).unwrap(), archived_path(id)).unwrap();
    }
    let elsewhere = serde_json::to_vec(&SeatGrant {
        id: id(9),
        ..read_grant(&own).unwrap()
    })
    .unwrap();
    for broken in [b"{".to_vec(), elsewhere] {
        for id in [&own, &parent] {
            std::fs::write(grant_path(id).unwrap(), &broken).unwrap();
            assert!(read_grant_evidence(id).is_err());
        }
        assert!(!credited(&fx.root, &mine) && !credited(&fx.root, &delegated));
        assert_eq!(
            inventory_principal(read_grant_noting_absence),
            USER,
            "as for any unreadable record"
        );
    }
    // A live record revoked before the approval, an archived copy that is
    // not: the live one answers.
    let mut revoked = archived_record(&own).unwrap();
    revoked.revoked_at = Some(hours(-3));
    write_grant(&revoked).unwrap();
    assert!(read_grant_evidence(&own).unwrap().revoked_at.is_some());
    assert!(!credited(&fx.root, &mine));
}

/// A link at the live place that leads nowhere is a broken live record, not
/// an absent one: no credit, no name, and the archive is not asked.
#[test]
fn story_4458_a_dangling_live_link_is_not_an_absent_record() {
    let mut fx = fixture();
    allow(&fx.root, OTHER, &["advisor"]);
    let own = fx.put(1, |g| {
        g.principal = OTHER.into();
        ended(g);
    });
    let mine = approval(&own, "advisor", hours(-2));
    fx.env.set_key(GRANT_ENV, &own);
    put_away(&own);
    let answers = || {
        ARCHIVE_READS.set(0);
        let principal = inventory_principal(read_grant_noting_absence);
        (credited(&fx.root, &mine), principal, ARCHIVE_READS.get())
    };
    assert_eq!(answers(), (true, OTHER.into(), 2), "absent");
    std::os::unix::fs::symlink(fx.root.join("nowhere"), grant_path(&own).unwrap()).unwrap();
    assert_eq!(answers(), (false, USER.into(), 0), "a link");
}

/// The live entry could not be read, for another reason than its absence, and
/// is gone at the second look: what the READ found decides. The current user,
/// as for any unreadable record, and the archive is not asked.
#[test]
fn story_4458_a_failed_read_is_not_an_absence_afterwards() {
    let mut fx = fixture();
    let own = fx.put(1, |g| {
        g.principal = OTHER.into();
        ended(g);
    });
    fx.env.set_key(GRANT_ENV, &own);
    put_away(&own);
    let live = grant_path(&own).unwrap();
    let users = fx.put(2, |_| {});
    let shown = || {
        ARCHIVE_READS.set(0);
        let report = operator_grant_inventory(&fx.root, &fx.root, Utc::now());
        let shown = report.grants.iter().any(|g| g.id == users);
        (shown, ARCHIVE_READS.get())
    };
    assert_eq!(shown(), (false, 1), "absent: the rows of the other name");
    std::fs::create_dir(&live).unwrap();
    assert_eq!(shown(), (true, 0), "unreadable: the current user's rows");
    ARCHIVE_READS.set(0);
    let principal = inventory_principal(|id| {
        let answer = read_grant_noting_absence(id);
        assert!(matches!(answer, (Err(GrantRejection::Unreadable), false)));
        std::fs::remove_dir(&live).unwrap();
        answer
    });
    assert_eq!((principal.as_str(), ARCHIVE_READS.get()), (USER, 0));
    assert_eq!(inventory_principal(read_grant_noting_absence), OTHER);
}

/// The session's own grant is a row of the report too: one read, whether it
/// is good or broken, and the first answer is the one that is used. Both
/// ways of reading a live file are counted.
#[test]
fn story_4458_exported_grant_is_read_once() {
    let mut fx = fixture();
    allow(&fx.root, OTHER, &["advisor"]);
    let own = fx.put(1, |g| g.principal = OTHER.into());
    let users = fx.put(2, |_| {});
    fx.env.set_key(GRANT_ENV, &own);
    let files = scan_grant_ids().unwrap().len();
    let rows = || {
        (GRANT_READS.set(0), ARCHIVE_READS.set(0));
        let report = operator_grant_inventory(&fx.root, &fx.root, Utc::now());
        assert_eq!((GRANT_READS.get(), ARCHIVE_READS.get()), (files, 0));
        report.grants.into_iter().map(|g| g.id).collect::<Vec<_>>()
    };
    let live = rows();
    assert!(live.contains(&own) && !live.contains(&users), "{live:?}");
    std::fs::write(grant_path(&own).unwrap(), "{").unwrap();
    let broken = rows();
    assert!(!broken.contains(&own) && broken.contains(&users));
}
