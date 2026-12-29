//! STORY-4458 slice 3A, PR 1: a grant that was put away in
//! `session-grants-archive/` is always refused, with its own reason, and the
//! refusal names no seat. Every test runs on made records under a temp home.
// trace:STORY-4458 | ai:claude
use super::*;
use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER as USER};

struct Fx {
    root: PathBuf,
    template: SeatGrant,
    _env: AmbientGuard,
    _tmp: tempfile::TempDir,
}

fn fixture() -> Fx {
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
        _env: env,
        _tmp: tmp,
    }
}

fn id(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

impl Fx {
    /// A live record made from the template.
    fn put(&self, n: u64, edit: impl FnOnce(&mut SeatGrant)) -> String {
        let mut g = self.template.clone();
        g.id = id(n);
        edit(&mut g);
        write_grant(&g).unwrap();
        g.id
    }

    fn check(&self, id: &str) -> GrantCheck {
        grant_check_for_at(&self.root, id, USER, Utc::now())
    }
}

fn archived_path(id: &str) -> PathBuf {
    let path = grant_archive_dir()
        .unwrap()
        .join(&id[..2])
        .join(format!("{id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

/// Moves the live record into the archive, as the mover of PR 2 will.
fn put_away(id: &str) {
    std::fs::rename(grant_path(id).unwrap(), archived_path(id)).unwrap();
}

fn expired(g: &mut SeatGrant) {
    g.expires_at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
}

fn revoked(g: &mut SeatGrant) {
    g.revoked_at = Some(Utc::now() - Duration::minutes(5));
}

/// The refusal, asserting it names no seat.
fn refusal(check: &GrantCheck) -> GrantRejection {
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

/// (a) Presented and archived: its own reason with the live text, no seat;
/// an in-date one is `Retired`, never valid.
#[test]
fn story_4458_archived_grant_is_refused_with_its_own_reason() {
    let fx = fixture();
    for (n, edit) in [(1, expired as fn(&mut SeatGrant)), (2, revoked)] {
        let id = fx.put(n, edit);
        let GrantCheck::Rejected {
            seat: Some(_),
            reason: live,
            ..
        } = fx.check(&id)
        else {
            panic!("the live record is refused with its seat");
        };
        put_away(&id);
        let reason = refusal(&fx.check(&id));
        assert_eq!(reason, live);
        assert_eq!(reason.to_string(), live.to_string());
    }
    let in_date = fx.put(3, |_| {});
    assert!(matches!(fx.check(&in_date), GrantCheck::Valid(_)));
    put_away(&in_date);
    let check = fx.check(&in_date);
    assert_eq!(refusal(&check), GrantRejection::Retired);
    assert!(check
        .rejection_sentence()
        .unwrap()
        .contains("it was put away with the old grants and can no longer be used"));
    assert_eq!(
        ended_only(&fx.root, &in_date, USER),
        Err(GrantRejection::Retired)
    );
}

/// (b) A live child in date whose parent lies only in the archive.
#[test]
fn story_4458_child_of_an_archived_parent_is_refused() {
    let fx = fixture();
    for (n, edit, want) in [
        (10, expired as fn(&mut SeatGrant), "expired"),
        (20, |_: &mut SeatGrant| {}, "retired"),
    ] {
        let parent = fx.put(n, edit);
        let child = fx.put(n + 1, |g| g.parent_grant_id = Some(parent.clone()));
        put_away(&parent);
        let GrantCheck::Rejected {
            reason: GrantRejection::Parent(inner),
            ..
        } = fx.check(&child)
        else {
            panic!("{want}: the child is refused through its parent");
        };
        match want {
            "expired" => assert!(matches!(*inner, GrantRejection::Expired { .. })),
            _ => assert_eq!(*inner, GrantRejection::Retired),
        }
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
    // Over 64 KiB: an in-date record padded with JSON whitespace.
    let mut big = serde_json::to_vec(&record(4, &|_| {})).unwrap();
    big.resize(64 * 1024 + 1, b' ');
    std::fs::write(archived_path(&id(4)), big).unwrap();
    // Exactly 64 KiB still is read: in date, so `Retired`.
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
        (5, GrantRejection::Retired),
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

/// (e) Counted reads: a live grant costs no archive read, a miss one; the
/// readers of the live folder never open one of 20,000 archived files.
#[test]
fn story_4458_readers_never_open_the_archive() {
    let fx = fixture();
    let live = fx.put(1, |_| {});
    assert_eq!(archive_reads(|| drop(fx.check(&live))), 0);
    assert_eq!(archive_reads(|| drop(fx.check(&id(2)))), 1);
    std::fs::remove_file(grant_path(&live).unwrap()).unwrap();
    let old = SeatGrant {
        expires_at: Utc::now() - Duration::days(30),
        ..fx.template.clone()
    };
    for n in 0..20_000u64 {
        let mut g = old.clone();
        g.id = format!("{:08x}-0000-4000-8000-{n:012x}", n * 7919 % 0xffff_ffff);
        std::fs::write(archived_path(&g.id), serde_json::to_vec(&g).unwrap()).unwrap();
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
    let now = Utc::now();
    let census = archive_reads(|| {
        GRANT_READS.set(0);
        let held = held_grants_in(&grant_dir().unwrap(), "advisor", now, |_, _| false);
        assert_eq!(held.len(), 300);
        assert_eq!(GRANT_READS.get(), 300);
    });
    assert_eq!(census, 0);
    let status = archive_reads(|| {
        let inv = grant_inventory(&fx.root, &fx.root, Some(USER), now);
        assert_eq!(inv.grants.len(), 300);
    });
    assert_eq!(status, 0);
    let renew = archive_reads(|| {
        drop(extend_grants_for_test(
            &fx.root,
            USER,
            now + Duration::minutes(5),
            now,
        ))
    });
    assert_eq!(renew, 0);
}

/// (f) The callers that treat `Expired` and `Revoked` specially.
#[test]
fn story_4458_special_callers_refuse_an_archived_grant() {
    let fx = fixture();
    for (n, edit) in [(1, expired as fn(&mut SeatGrant)), (2, revoked)] {
        let id = fx.put(n, edit);
        put_away(&id);
        // The expiry notice stays quiet; it never reads the missing record.
        assert!(matches!(
            notice_grant_from_check(fx.check(&id), read_grant),
            Ok(None)
        ));
        // A wait on an ended grant is not offered.
        assert!(ended_only(&fx.root, &id, USER).is_err());
        // The deputy's forecast says the submission would be refused.
        let refused = crate::deputy_shell::attribution::Refusal {
            code: "grant",
            why: "refused".into(),
        };
        let forecast =
            crate::deputy_shell_cmd::grant_forecast(Err(refused), Some(&fx.check(&id)), false);
        assert!(forecast.starts_with("would be refused"), "{forecast}");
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
