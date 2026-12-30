//! STORY-4458 slice 3A, PR 1: a PRESENTED grant that was put away in
//! `session-grants-archive/` is always refused, with its own reason, and the
//! refusal names no seat. Parents, status, the renewal and the relay see an
//! archived record as an absent one; only the evidence reader (PR 2a, in
//! `story_4458_evidence_tests.rs`) reads one. Every test runs on made records
//! under a temp home.
// trace:STORY-4458 | ai:claude
use super::*;
use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER as USER};

pub(super) struct Fx {
    pub(super) root: PathBuf,
    pub(super) template: SeatGrant,
    pub(super) env: AmbientGuard,
    _tmp: tempfile::TempDir,
}

pub(super) fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let env = AmbientGuard::hermetic_and(
        &root,
        None,
        &[
            ("AIDA_HOME", root.to_str()),
            ("AIDA_AGENT_NAME", None),
            ("AIDA_AGENT_TYPE", None),
            ("AIDA_CONTAINED", None),
        ],
    );
    let seed = test_support::mint_grant_for(&root, USER, "advisor", &["advisor"]);
    let mut template = read_grant(&seed).unwrap();
    std::fs::remove_file(grant_path(&seed).unwrap()).unwrap();
    template.binding = vec!["proc:7@111".into()];
    template.expires_at = Utc::now() + Duration::hours(1);
    Fx {
        root,
        template,
        env,
        _tmp: tmp,
    }
}

pub(super) fn id(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

impl Fx {
    /// A live record made from the template.
    pub(super) fn put(&self, n: u64, edit: impl FnOnce(&mut SeatGrant)) -> String {
        let mut g = self.template.clone();
        g.id = id(n);
        edit(&mut g);
        write_grant(&g).unwrap();
        g.id
    }

    /// The verdict on the live record alone, as on main.
    pub(super) fn live_check(&self, id: &str) -> GrantCheck {
        grant_check_for_at(&self.root, id, USER, Utc::now())
    }

    /// The verdict on a presented grant id (the deputy's runner's way).
    pub(super) fn check(&self, id: &str) -> GrantCheck {
        grant_check_id(&self.root, id)
    }

    /// The verdict on the grant this process exports, at `now`.
    pub(super) fn present(&mut self, id: &str, now: DateTime<Utc>) -> GrantCheck {
        self.env.set_key(GRANT_ENV, id);
        grant_check_at(&self.root, now)
    }
}

pub(super) fn archived_path(id: &str) -> PathBuf {
    let path = grant_archive_dir()
        .unwrap()
        .join(&id[..2])
        .join(format!("{id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

/// Moves the live record into the archive, as the mover of PR 2 will.
pub(super) fn put_away(id: &str) {
    std::fs::rename(grant_path(id).unwrap(), archived_path(id)).unwrap();
}

pub(super) fn expired(g: &mut SeatGrant) {
    g.expires_at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
}

pub(super) fn revoked(g: &mut SeatGrant) {
    g.revoked_at = Some(Utc::now() - Duration::minutes(5));
}

/// The refusal, asserting it names no seat.
pub(super) fn refusal(check: &GrantCheck) -> GrantRejection {
    match check {
        GrantCheck::Rejected { seat, reason, .. } => {
            assert_eq!(*seat, None, "an archived refusal names no seat: {check:?}");
            reason.clone()
        }
        other => panic!("not refused: {other:?}"),
    }
}

fn archive_reads(f: impl FnOnce()) -> usize {
    ARCHIVE_READS.set(0);
    f();
    ARCHIVE_READS.get()
}

/// `PutAway` around `reason`.
fn put_away_as(reason: GrantRejection) -> GrantRejection {
    GrantRejection::PutAway(Some(Box::new(reason)))
}

/// (a) Presented and archived: `PutAway` around the live record's own
/// reason, with the live text word for word, no seat, by both verdicts on a
/// presented grant; an in-date one is `PutAway(None)`, never valid.
/// `ended_only` is no such verdict: `Unreadable`, as for an unknown id.
#[test]
fn story_4458_archived_grant_is_refused_with_its_own_reason() {
    let mut fx = fixture();
    for (n, edit) in [(1, expired as fn(&mut SeatGrant)), (2, revoked)] {
        let id = fx.put(n, edit);
        let GrantCheck::Rejected {
            seat: Some(_),
            reason: live,
            ..
        } = fx.live_check(&id)
        else {
            panic!("the live record is refused with its seat");
        };
        put_away(&id);
        for check in [fx.check(&id), fx.present(&id, Utc::now())] {
            let reason = refusal(&check);
            assert_eq!(reason, put_away_as(live.clone()));
            assert_eq!(reason.to_string(), live.to_string());
        }
    }
    let in_date = fx.put(3, |_| {});
    assert!(matches!(fx.live_check(&in_date), GrantCheck::Valid(_)));
    put_away(&in_date);
    for check in [fx.check(&in_date), fx.present(&in_date, Utc::now())] {
        assert_eq!(refusal(&check), GrantRejection::PutAway(None));
        assert!(check
            .rejection_sentence()
            .unwrap()
            .contains("it was put away with the old grants and can no longer be used"));
    }
    assert_eq!(
        ended_only(&fx.root, &in_date, USER),
        Err(GrantRejection::Unreadable)
    );
}

/// (b) A live child in date whose parent lies only in the archive, expired
/// or in date: `Parent(Unreadable)` with the child's seat, as on main, and
/// the archive is never opened.
#[test]
fn story_4458_child_of_an_archived_parent_is_refused() {
    let mut fx = fixture();
    for (n, edit) in [
        (10, expired as fn(&mut SeatGrant)),
        (20, |_: &mut SeatGrant| {}),
    ] {
        let parent = fx.put(n, edit);
        let child = fx.put(n + 1, |g| g.parent_grant_id = Some(parent.clone()));
        put_away(&parent);
        let reads = archive_reads(|| {
            for check in [fx.check(&child), fx.present(&child, Utc::now())] {
                let GrantCheck::Rejected {
                    seat: Some(_),
                    reason,
                    ..
                } = check
                else {
                    panic!("{n}: the child is refused through its parent");
                };
                assert_eq!(
                    reason,
                    GrantRejection::Parent(Box::new(GrantRejection::Unreadable))
                );
            }
        });
        assert_eq!(reads, 0, "{n}");
    }
}

/// (c) A live file that exists but cannot be read never reaches the archive.
#[test]
fn story_4458_unreadable_live_file_is_not_looked_up() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root reads a mode-000 file");
        return;
    }
    let fx = fixture();
    let id = fx.put(1, |_| {});
    std::fs::copy(grant_path(&id).unwrap(), archived_path(&id)).unwrap();
    let live = grant_path(&id).unwrap();
    std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o000)).unwrap();
    let reads = archive_reads(|| {
        assert_eq!(refusal(&fx.check(&id)), GrantRejection::Unreadable);
    });
    std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(reads, 0);
    // A live file that is there but is broken JSON: `Malformed`.
    std::fs::write(&live, "{").unwrap();
    let reads = archive_reads(|| {
        assert_eq!(refusal(&fx.check(&id)), GrantRejection::Malformed);
    });
    assert_eq!(reads, 0);
}

/// (d) What may lie at the archive path instead of a record.
#[test]
fn story_4458_odd_archive_entries_are_refused() {
    let fx = fixture();
    let record = |n: u64, edit: &dyn Fn(&mut SeatGrant)| {
        let mut g = fx.template.clone();
        g.id = id(n);
        edit(&mut g);
        g
    };
    // A named pipe: the open returns at once, and it is not a file. The
    // watchdog opens the writing end only if the lookup still blocks.
    let pipe = id(1);
    let path = std::ffi::CString::new(archived_path(&pipe).to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog = {
        let (done, path) = (done.clone(), archived_path(&pipe));
        std::thread::spawn(move || {
            for _ in 0..100 {
                if done.load(std::sync::atomic::Ordering::SeqCst) {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            drop(std::fs::OpenOptions::new().write(true).open(path));
            true
        })
    };
    let reason = refusal(&fx.check(&pipe));
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        !watchdog.join().unwrap(),
        "the lookup blocked on a named pipe"
    );
    assert_eq!(reason, GrantRejection::Unreadable);
    // A link to a good record.
    let target = fx.root.join("elsewhere.json");
    std::fs::write(&target, serde_json::to_vec(&record(2, &|_| {})).unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, archived_path(&id(2))).unwrap();
    // A folder.
    std::fs::create_dir(archived_path(&id(3))).unwrap();
    // Over 64 KiB: an in-date record padded with JSON whitespace. At most
    // 64 KiB and one byte are read.
    let mut big = serde_json::to_vec(&record(4, &|_| {})).unwrap();
    big.resize(64 * 1024 + 1, b' ');
    std::fs::write(archived_path(&id(4)), big).unwrap();
    // Exactly 64 KiB still is read: in date, so `PutAway(None)`.
    let mut edge = serde_json::to_vec(&record(5, &|_| {})).unwrap();
    edge.resize(64 * 1024, b' ');
    std::fs::write(archived_path(&id(5)), edge).unwrap();
    // Broken JSON, and a record with another id inside.
    std::fs::write(archived_path(&id(6)), "{").unwrap();
    let other = record(7, &|g| g.id = id(70));
    std::fs::write(archived_path(&id(7)), serde_json::to_vec(&other).unwrap()).unwrap();
    for (n, want) in [
        (2, GrantRejection::Unreadable),
        (3, GrantRejection::Unreadable),
        (4, GrantRejection::Malformed),
        (5, GrantRejection::PutAway(None)),
        (6, GrantRejection::Malformed),
        (7, GrantRejection::Malformed),
    ] {
        assert_eq!(refusal(&fx.check(&id(n))), want, "{n}");
    }
    // Another spelling of a uuid names no archived record.
    let upper = id(0xabc).to_uppercase();
    assert_ne!(upper, id(0xabc));
    std::fs::write(
        archived_path(&id(0xabc)),
        serde_json::to_vec(&record(0xabc, &|_| {})).unwrap(),
    )
    .unwrap();
    assert_eq!(refusal(&fx.check(&upper)), GrantRejection::Unreadable);
}

/// The census, status and the renewal on the ways production calls them,
/// as JSON, with the archive reads they made.
fn production_reads(fx: &Fx, now: DateTime<Utc>) -> (usize, serde_json::Value, serde_json::Value) {
    let live: Vec<_> = std::fs::read_dir(grant_dir().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .map(|p| (std::fs::read(&p).unwrap(), p))
        .collect();
    let mut out = (0, serde_json::Value::Null, serde_json::Value::Null);
    out.0 = archive_reads(|| {
        let held = held_grants_in(&grant_dir().unwrap(), "advisor", now, |_, _| false);
        assert_eq!(held.len(), 300);
        // `aida mandate status`: no principal handed in.
        let inv = grant_inventory(&fx.root, &fx.root, None, now);
        out.1 = serde_json::to_value(inv).unwrap();
        // The renewal below `extend_operator_grants_as_human`'s human check.
        let principal = inventory_principal(read_grant_noting_absence);
        let report = extend_grants(
            &fx.root,
            &fx.root,
            &principal,
            now + Duration::hours(2),
            now,
        );
        out.2 = serde_json::to_value(report.unwrap()).unwrap();
    });
    for (bytes, path) in live {
        std::fs::write(path, bytes).unwrap();
    }
    out
}

/// (e) Counted reads: the census, status and the renewal open none of 2,000
/// archived files but the exported archived grant, once each for the name
/// of its principal (PR 2a), with a live child beside the 300 that expired
/// an hour ago under an archived parent; their answers are those of an
/// empty archive folder.
#[test]
fn story_4458_readers_never_open_the_archive() {
    let mut fx = fixture();
    let old = SeatGrant {
        expires_at: Utc::now() - Duration::days(30),
        ..fx.template.clone()
    };
    let mut archived = Vec::new();
    for n in 0..2_000u64 {
        let mut g = old.clone();
        g.id = format!("{:08x}-0000-4000-8000-{n:012x}", n * 7919 % 0xffff_ffff);
        std::fs::write(archived_path(&g.id), serde_json::to_vec(&g).unwrap()).unwrap();
        archived.push(g.id);
    }
    for n in 1..=100 {
        let root = fx.put(n, |_| {});
        for k in 0..2 {
            fx.put(1000 + n * 2 + k, |g| {
                g.parent_grant_id = Some(root.clone());
                g.launch_cap_recorded = true;
            });
        }
    }
    fx.put(5000, |g| {
        g.parent_grant_id = Some(archived[0].clone());
        g.expires_at = Utc::now() - Duration::hours(1);
    });
    fx.env.set_key(GRANT_ENV, &archived[1]);
    let now = Utc::now();
    let (reads, status, renewal) = production_reads(&fx, now);
    assert_eq!(reads, 2, "status and renewal: the principal's name only");
    let dir = grant_archive_dir().unwrap();
    std::fs::rename(&dir, fx.root.join("archive-away")).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let (_, empty_status, empty_renewal) = production_reads(&fx, now);
    assert_eq!(status, empty_status);
    assert_eq!(renewal, empty_renewal);
}

/// (f) The callers that treat `Expired` and `Revoked` specially see a
/// put-away record as a missing one.
#[test]
fn story_4458_special_callers_refuse_an_archived_grant() {
    let mut fx = fixture();
    for (n, edit) in [(1, expired as fn(&mut SeatGrant)), (2, revoked)] {
        let id = fx.put(n, edit);
        put_away(&id);
        // The expiry notice stays quiet: the refusal names no seat.
        fx.env.set_key(GRANT_ENV, &id);
        assert!(matches!(notice_grant(&fx.root, Utc::now()), Ok(None)));
        // A wait on an ended grant is not offered: `Unreadable`, as on main.
        assert_eq!(
            ended_only(&fx.root, &id, USER),
            Err(GrantRejection::Unreadable)
        );
        let refused = || crate::deputy_shell::attribution::Refusal {
            code: "grant",
            why: "refused".into(),
        };
        // On the presented verdict `PutAway` is a missing record: the
        // forecast is "claim unknown", as for `Unreadable` (still refused at
        // submission).
        let forecast =
            crate::deputy_shell_cmd::grant_forecast(Err(refused()), Some(&fx.check(&id)), false);
        assert!(forecast.starts_with("claim unknown"), "{forecast}");
        // The deputy's own check reads the live folder only, as on main:
        // `Unreadable`, so its forecast is "claim unknown" too.
        let deputy = grant_check_for_principal(&fx.root, &id, USER);
        assert_eq!(refusal(&deputy), GrantRejection::Unreadable);
        let forecast =
            crate::deputy_shell_cmd::grant_forecast(Err(refused()), Some(&deputy), false);
        assert!(forecast.starts_with("claim unknown"), "{forecast}");
    }
}

/// (g) The writers' read never looks into the archive: revoke and bind act
/// on an archived id as on an unknown one, and its file stays as it was.
#[test]
fn story_4458_writers_leave_an_archived_record_alone() {
    let fx = fixture();
    let unknown = id(2);
    let away = fx.put(1, |_| {});
    put_away(&away);
    let before = std::fs::read(archived_path(&away)).unwrap();
    assert!(read_grant(&away).is_err());
    assert_eq!(
        revoke_by_id(&away).unwrap(),
        revoke_by_id(&unknown).unwrap()
    );
    assert!(!revoke_by_id(&away).unwrap());
    let token = "proc:7@222";
    assert!(bind_grant_token(&away, token).is_err());
    assert!(bind_grant_token(&unknown, token).is_err());
    assert_eq!(std::fs::read(archived_path(&away)).unwrap(), before);
    assert!(!grant_path(&away).unwrap().exists());
}

/// (i) The archive's reason is judged at the time handed to the verdict, not
/// at the wall clock: a second before the expiry an archived record is
/// `PutAway(None)`, a second after it is `PutAway` around the live `Expired`,
/// with the live text; the same with the expiry in the past and in the
/// future of the wall clock.
#[test]
fn story_4458_archived_reason_uses_the_verdicts_time() {
    let mut fx = fixture();
    for (n, offset) in [(1, Duration::hours(-1)), (2, Duration::hours(1))] {
        let expiry = Utc::now() + offset;
        let id = fx.put(n, |g| g.expires_at = expiry);
        let (before, after) = (expiry - Duration::seconds(1), expiry + Duration::seconds(1));
        let live_before = fx.present(&id, before);
        assert!(
            !matches!(
                live_before,
                GrantCheck::Rejected {
                    reason: GrantRejection::Expired { .. },
                    ..
                }
            ),
            "{live_before:?}"
        );
        let GrantCheck::Rejected {
            reason: live_after, ..
        } = fx.present(&id, after)
        else {
            panic!("the live record is expired after its expiry");
        };
        assert_eq!(live_after, GrantRejection::Expired { at: expiry });
        put_away(&id);
        assert_eq!(
            refusal(&fx.present(&id, before)),
            GrantRejection::PutAway(None)
        );
        let archived_after = refusal(&fx.present(&id, after));
        assert_eq!(archived_after, put_away_as(live_after.clone()));
        assert_eq!(archived_after.to_string(), live_after.to_string());
    }
}
