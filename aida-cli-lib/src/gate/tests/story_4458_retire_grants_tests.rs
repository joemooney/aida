//! STORY-4458 slice 3A: old grants are put away, readers never open the
//! archive, and a put-away grant is refused like an expired one. Every test
//! runs on a made fixture under its own temp home.
// trace:STORY-4458 | ai:claude
use super::super::{
    extend_grants_for_test, grant_check_for_at, grant_inventory, grant_lock_dir, grant_path,
    held_grants_in, own_process_token, read_grant, revoke_by_id, test_support, write_grant,
    ExtensionOutcome, GrantCheck, GrantRejection, ARCHIVE_READS, BEFORE_LOCKED_RENEWAL,
    GRANT_READS,
};
use super::test_seam::{ResetSeams, AFTER_LISTING, ARCHIVE_DEV, BEFORE_LOCK, BEFORE_RENAME};
use super::*;
use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER as USER};
use std::path::PathBuf;

struct Fx {
    root: PathBuf,
    template: SeatGrant,
    env: AmbientGuard,
    _seams: ResetSeams,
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
            ("USER", Some("story-4458-operator")),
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
        _seams: ResetSeams,
        _tmp: tmp,
    }
}

fn id(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

impl Fx {
    fn put(&self, n: u64, edit: impl FnOnce(&mut SeatGrant)) -> String {
        let mut g = self.template.clone();
        g.id = id(n);
        edit(&mut g);
        write_grant(&g).unwrap();
        g.id
    }
}

fn ended(days: i64) -> DateTime<Utc> {
    Utc::now() - Duration::days(days)
}

fn archived_path(id: &str) -> PathBuf {
    grant_archive_dir()
        .unwrap()
        .join(&id[..2])
        .join(format!("{id}.json"))
}

fn archive_by_hand(id: &str) {
    let to = archived_path(id);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(grant_path(id).unwrap(), to).unwrap();
}

fn live(id: &str) -> bool {
    grant_path(id).unwrap().exists()
}

fn run(days: u32, max: usize) -> Result<RetireReport> {
    retire_grants(
        RetireOptions {
            days,
            max,
            dry_run: false,
        },
        Utc::now(),
    )
}

fn check(root: &Path, id: &str) -> GrantCheck {
    grant_check_for_at(root, id, USER, Utc::now())
}

/// (b) A put-away grant is refused with its own reason and the very sentence
/// its live record gave; a hand-made one that would pass is `Retired`.
#[test]
fn story_4458_archived_grant_is_refused_like_an_expired_one() {
    let fx = fixture();
    let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
    let expired = fx.put(1, |g| g.expires_at = at("2026-01-01T00:00:00Z"));
    let revoked = fx.put(2, |g| g.revoked_at = Some(at("2026-01-02T00:00:00Z")));
    let golden = [
        (expired.clone(), "Session grant 00000000… (advisor) was rejected: it expired at 2026-01-01T00:00Z. Re-enter it at a terminal: `aida role enter advisor`"),
        (revoked.clone(), "Session grant 00000000… (advisor) was rejected: it was revoked at 2026-01-02T00:00Z. Re-enter it at a terminal: `aida role enter advisor`"),
    ];
    let verdict = |id: &str| {
        let c = check(&fx.root, id);
        let GrantCheck::Rejected { reason, .. } = &c else {
            panic!("{id} was not refused: {c:?}");
        };
        (reason.clone(), c.rejection_sentence().unwrap())
    };
    for (id, sentence) in &golden {
        let before = verdict(id);
        assert_eq!(before.1, *sentence);
        archive_by_hand(id);
        assert_eq!(verdict(id), before, "{id}");
        // The writers' read never looks into the archive.
        assert!(read_grant(id).is_err());
        assert!(!revoke_by_id(id).unwrap());
        assert!(!live(id));
    }
    // A child of a put-away parent: refused through its parent.
    let child = fx.put(3, |g| g.parent_grant_id = Some(expired.clone()));
    assert!(matches!(
        check(&fx.root, &child),
        GrantCheck::Rejected { reason: GrantRejection::Parent(p), .. } if matches!(*p, GrantRejection::Expired { .. })
    ));
    // Hand-made: would still be valid, yet put away.
    let valid = fx.put(4, |_| {});
    assert!(matches!(check(&fx.root, &valid), GrantCheck::Valid(_)));
    archive_by_hand(&valid);
    let c = check(&fx.root, &valid);
    assert!(
        matches!(
            &c,
            GrantCheck::Rejected {
                reason: GrantRejection::Retired,
                ..
            }
        ),
        "{c:?}"
    );
    assert!(c.rejection_sentence().unwrap().contains("put away"));
    assert!(super::super::ended_only(&fx.root, &valid, USER).is_err());
    // Unparsable in the archive: malformed, as live.
    std::fs::write(archived_path(&valid), "{").unwrap();
    assert!(matches!(
        check(&fx.root, &valid),
        GrantCheck::Rejected {
            reason: GrantRejection::Malformed,
            ..
        }
    ));
}

/// (a) Renew, status and the census read only the live records (and their
/// parents), never one of 20,000 archived files; status counts them.
#[test]
fn story_4458_readers_never_open_the_archive() {
    let fx = fixture();
    let old = SeatGrant {
        expires_at: ended(30),
        ..fx.template.clone()
    };
    for n in 0..20_000u64 {
        let mut g = old.clone();
        g.id = format!("{:08x}-0000-4000-8000-{n:012x}", n * 7919 % 0xffff_ffff);
        let path = archived_path(&g.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(&g).unwrap()).unwrap();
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
    let reads = |f: &dyn Fn()| {
        GRANT_READS.set(0);
        ARCHIVE_READS.set(0);
        f();
        (GRANT_READS.get(), ARCHIVE_READS.get())
    };
    let census = reads(&|| {
        assert_eq!(
            held_grants_in(&grant_dir().unwrap(), "advisor", now, |_, _| false).len(),
            300
        )
    });
    assert_eq!(census, (300, 0));
    let status = reads(&|| {
        let inv = grant_inventory(&fx.root, &fx.root, Some(USER), now);
        assert_eq!(inv.grants.iter().filter(|g| g.valid).count(), 300);
    });
    assert_eq!(status, (300, 0));
    let renew = reads(&|| {
        let r = extend_grants_for_test(&fx.root, USER, now + Duration::minutes(5), now);
        assert!(
            r.grants.iter().all(|g| g.outcome == ExtensionOutcome::Kept),
            "{}",
            r.text()
        );
    });
    assert_eq!(renew.1, 0);
    assert!(renew.0 <= 300 * 8, "{renew:?}");
    assert_eq!(archived_count().0, 20_000);
    let state = crate::gate::mandate::MandateState::None;
    let text = crate::mandate::operator_status_report(
        &state,
        now,
        Some(&fx.root),
        &fx.root,
        (false, false),
        &[],
    )
    .unwrap();
    let line = format!(
        "20000 put away in {}",
        grant_archive_dir().unwrap().display()
    );
    assert!(text.contains(&line), "{text}");
    let json: serde_json::Value = serde_json::from_str(
        &crate::mandate::operator_status_report(
            &state,
            now,
            Some(&fx.root),
            &fx.root,
            (true, false),
            &[],
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(json["grant_inventory"]["archived_count"], 20_000);
}

/// The mover's fixture: about 30 records. Returns the ids by role.
struct Mover {
    valid: String,
    expired_child: String,
    blocked_root: String,
    young_child: String,
    young: String,
    relay_root: String,
    chain: [String; 3],
    revoked: String,
    filler: Vec<String>,
}

fn mover_fixture(fx: &Fx) -> Mover {
    let valid = fx.put(1, |_| {});
    let expired_child = fx.put(2, |g| {
        g.parent_grant_id = Some(valid.clone());
        g.expires_at = ended(10);
    });
    let blocked_root = fx.put(3, |g| g.expires_at = ended(10));
    let young_child = fx.put(4, |g| {
        g.parent_grant_id = Some(blocked_root.clone());
        g.expires_at = ended(1);
    });
    let young = fx.put(5, |g| g.expires_at = ended(3));
    // An expired relay root a living relay (this process) still holds.
    let relay_root = fx.put(6, |g| {
        g.expires_at = ended(10);
        g.binding = vec![own_process_token().unwrap()];
    });
    let a = fx.put(7, |g| g.expires_at = ended(9));
    let b = fx.put(8, |g| {
        g.parent_grant_id = Some(a.clone());
        g.expires_at = ended(9);
    });
    let c = fx.put(9, |g| {
        g.parent_grant_id = Some(b.clone());
        g.expires_at = ended(9);
    });
    let revoked = fx.put(10, |g| {
        g.revoked_at = Some(ended(12));
        g.expires_at = ended(11);
    });
    let filler = (11..=30)
        .map(|n| fx.put(n, |g| g.expires_at = ended(20)))
        .collect();
    std::fs::write(grant_dir().unwrap().join("notes.txt"), "not a grant").unwrap();
    Mover {
        valid,
        expired_child,
        blocked_root,
        young_child,
        young,
        relay_root,
        chain: [c, b, a],
        revoked,
        filler,
    }
}

/// (c) What is moved and what never is; deepest first.
#[test]
fn story_4458_mover_moves_only_old_records_deepest_first() {
    let fx = fixture();
    let m = mover_fixture(&fx);
    let report = run(7, 500).unwrap();
    for never in [
        &m.valid,
        &m.blocked_root,
        &m.young_child,
        &m.young,
        &m.relay_root,
    ] {
        assert!(
            live(never) && !archived_path(never).exists(),
            "{never} moved: {report:?}"
        );
    }
    assert_eq!(report.skipped_live_child, vec![m.blocked_root.clone()]);
    assert_eq!(report.skipped_live_process, vec![m.relay_root.clone()]);
    let mut moved: Vec<&String> = vec![&m.expired_child, &m.revoked];
    moved.extend(m.chain.iter());
    moved.extend(m.filler.iter());
    for id in &moved {
        assert!(
            !live(id) && archived_path(id).exists(),
            "{id} not moved: {report:?}"
        );
    }
    assert_eq!(report.moved.len(), moved.len());
    let pos = |id: &String| report.moved.iter().position(|m| m == id).unwrap();
    assert!(pos(&m.chain[0]) < pos(&m.chain[1]) && pos(&m.chain[1]) < pos(&m.chain[2]));
    assert_eq!(
        (report.files_read, report.names_ignored, report.left),
        (30, 1, 0)
    );
    // Put away and refused.
    assert!(matches!(
        check(&fx.root, &m.expired_child),
        GrantCheck::Rejected {
            reason: GrantRejection::Expired { .. },
            ..
        }
    ));
}

/// (c) One unparsable grant-shaped file stops the run before any move.
#[test]
fn story_4458_unparsable_grant_file_stops_the_run() {
    let fx = fixture();
    let m = mover_fixture(&fx);
    let bad = id(99);
    std::fs::write(grant_dir().unwrap().join(format!("{bad}.json")), "{").unwrap();
    let err = run(7, 500).unwrap_err().to_string();
    assert!(
        err.contains(&bad) && err.contains("nothing was moved"),
        "{err}"
    );
    assert!(m.filler.iter().all(|id| live(id)));
    assert_eq!(archived_count().0, 0);
}

/// (c) A file removed between the listing and its read is skipped.
#[test]
fn story_4458_file_gone_after_listing_is_skipped() {
    let fx = fixture();
    let m = mover_fixture(&fx);
    let gone = m.filler[0].clone();
    AFTER_LISTING.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_| {
            std::fs::remove_file(grant_path(&gone).unwrap()).unwrap();
        }))
    });
    let report = run(7, 500).unwrap();
    assert_eq!((report.vanished, report.files_read), (1, 29));
    assert!(m.filler[1..].iter().all(|id| archived_path(id).exists()));
}

/// (d) A renewal concurrent with a run, in both orders: nothing is lost and
/// the valid grant is never moved.
#[test]
fn story_4458_renew_concurrent_with_a_run() {
    for renew_inside_run in [true, false] {
        let fx = fixture();
        let m = mover_fixture(&fx);
        let root = fx.root.clone();
        let target = Utc::now() + Duration::hours(3);
        let report = if renew_inside_run {
            BEFORE_RENAME.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |_| {
                    if read_grant(&id(1)).unwrap().expires_at < target {
                        extend_grants_for_test(&root, USER, target, Utc::now());
                    }
                }))
            });
            let r = run(7, 500).unwrap();
            extend_grants_for_test(&fx.root, USER, target, Utc::now());
            r
        } else {
            let out = std::rc::Rc::new(std::cell::RefCell::new(None));
            let sink = out.clone();
            BEFORE_LOCKED_RENEWAL.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |_| {
                    if sink.borrow().is_none() {
                        *sink.borrow_mut() = Some(run(7, 500).unwrap());
                    }
                    Ok(())
                }))
            });
            extend_grants_for_test(&fx.root, USER, target, Utc::now());
            BEFORE_LOCKED_RENEWAL.with(|h| *h.borrow_mut() = None);
            let r = out.borrow_mut().take().unwrap();
            r
        };
        assert!(!report.moved.contains(&m.valid));
        assert!(live(&m.valid) && !archived_path(&m.valid).exists());
        assert_eq!(read_grant(&m.valid).unwrap().expires_at, target);
        assert!(matches!(check(&fx.root, &m.valid), GrantCheck::Valid(_)));
        assert_eq!(report.moved.len(), 25, "{report:?}");
    }
}

/// (d) A revoke concurrent with the move of an expired grant, in both
/// orders. The move holds the record lock; the record ends live, archived,
/// or in both places, and every copy refuses.
#[test]
fn story_4458_revoke_concurrent_with_a_move() {
    use fs2::FileExt;
    for revoke_first in [true, false] {
        let fx = fixture();
        let target = fx.put(1, |g| g.expires_at = ended(10));
        let probe = move |id: &str| {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(grant_lock_dir().unwrap().join(format!("{id}.lock")))
                .unwrap()
        };
        let held = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen = held.clone();
        if revoke_first {
            BEFORE_LOCK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|id| assert!(revoke_by_id(id).unwrap())))
            });
        } else {
            BEFORE_RENAME.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |id| {
                    seen.set(Some(probe(id).try_lock_exclusive().is_err()));
                }))
            });
        }
        let report = run(7, 500).unwrap();
        if revoke_first {
            // Revoked just now: no longer old, so it stays live and refuses.
            assert!(live(&target) && report.moved.is_empty(), "{report:?}");
        } else {
            assert_eq!(
                held.get(),
                Some(true),
                "the record lock was not held for the move"
            );
            assert_eq!(report.moved, vec![target.clone()]);
            // A revoke whose lock file was swept writes the live file again.
            let mut late = serde_json::from_slice::<SeatGrant>(
                &std::fs::read(archived_path(&target)).unwrap(),
            )
            .unwrap();
            late.revoked_at = Some(Utc::now() - Duration::days(9));
            write_grant(&late).unwrap();
            assert!(matches!(
                check(&fx.root, &target),
                GrantCheck::Rejected {
                    reason: GrantRejection::Revoked { .. },
                    ..
                }
            ));
            std::fs::remove_file(grant_path(&target).unwrap()).unwrap();
            assert!(matches!(
                check(&fx.root, &target),
                GrantCheck::Rejected {
                    reason: GrantRejection::Expired { .. },
                    ..
                }
            ));
            write_grant(&late).unwrap();
            assert_eq!(run(7, 500).unwrap().in_both_places, vec![target.clone()]);
        }
        BEFORE_LOCK.with(|h| *h.borrow_mut() = None);
        BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
    }
}

/// (e) Two runs at once: the second says so and moves nothing. A record
/// already in the archive is refused "in both places", both files intact.
#[test]
fn story_4458_one_run_at_a_time_and_never_replaces() {
    let fx = fixture();
    let m = mover_fixture(&fx);
    let nested = std::rc::Rc::new(std::cell::RefCell::new(None));
    let sink = nested.clone();
    BEFORE_RENAME.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_| {
            if sink.borrow().is_none() {
                *sink.borrow_mut() = Some(run(7, 500).unwrap());
            }
        }))
    });
    let first = run(7, 500).unwrap();
    BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
    let second = nested.borrow_mut().take().unwrap();
    assert!(
        second.another_run_active && second.moved.is_empty(),
        "{second:?}"
    );
    assert_eq!(
        second.text(Path::new("x")),
        "another retire-grants run is active; 0 moved\n"
    );
    assert_eq!(first.moved.len(), 25);
    // A hand copy already in the archive.
    let copy = fx.put(40, |g| g.expires_at = ended(10));
    let bytes = std::fs::read(grant_path(&copy).unwrap()).unwrap();
    std::fs::create_dir_all(archived_path(&copy).parent().unwrap()).unwrap();
    std::fs::write(archived_path(&copy), &bytes).unwrap();
    let report = run(7, 500).unwrap();
    assert_eq!(report.in_both_places, vec![copy.clone()]);
    assert!(report
        .text(Path::new("x"))
        .contains(&format!("in both places: {copy}")));
    assert_eq!(std::fs::read(grant_path(&copy).unwrap()).unwrap(), bytes);
    assert_eq!(std::fs::read(archived_path(&copy)).unwrap(), bytes);
    assert!(live(&m.valid));
}

/// (f) An archive on another file system: refused before any move.
#[test]
fn story_4458_other_file_system_is_refused() {
    let fx = fixture();
    let m = mover_fixture(&fx);
    let dev = std::fs::metadata(grant_dir().unwrap()).unwrap().dev();
    ARCHIVE_DEV.with(|d| d.set(Some(dev + 1)));
    let err = run(7, 500).unwrap_err().to_string();
    assert!(err.contains("another file system"), "{err}");
    assert!(m.filler.iter().all(|id| live(id)));
}

/// (g) The valid grants and every renewal target are the same before and
/// after a full run; no lock file of a moved record is left.
#[test]
fn story_4458_full_run_keeps_valid_grants_and_renewal_targets() {
    let fx = fixture();
    let _m = mover_fixture(&fx);
    let now = Utc::now();
    let snapshot = || {
        let inv = grant_inventory(&fx.root, &fx.root, Some(USER), now);
        let valid: Vec<_> = inv
            .grants
            .iter()
            .filter(|g| g.valid)
            .map(|g| (g.id.clone(), g.expires_at))
            .collect();
        let renew = extend_grants_for_test(&fx.root, USER, now + Duration::minutes(30), now);
        let targets: Vec<_> = renew
            .grants
            .iter()
            .filter(|g| g.outcome != ExtensionOutcome::Skipped)
            .map(|g| (g.id.clone(), g.outcome, g.expires_at))
            .collect();
        (valid, targets)
    };
    let before = snapshot();
    assert!(!before.0.is_empty() && !before.1.is_empty());
    let report = run(7, 500).unwrap();
    assert_eq!(snapshot(), before);
    for id in &report.moved {
        assert!(
            !grant_lock_dir()
                .unwrap()
                .join(format!("{id}.lock"))
                .exists(),
            "{id}"
        );
    }
}

/// (h) `--days`: 7 by default, at least 2.
#[test]
fn story_4458_days_default_and_minimum() {
    let _fx = fixture();
    let parsed = |args: &[&str]| {
        let mut argv = vec!["aida", "mandate", "retire-grants"];
        argv.extend_from_slice(args);
        match crate::command_registry::parse_command(argv)
            .registered::<crate::mandate::MandateArgs>()
            .action
        {
            crate::cli::MandateAction::RetireGrants { days, max, .. } => (days, max),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(parsed(&[]), (7, 500));
    let err = run(1, 500).unwrap_err().to_string();
    assert!(err.contains("--days"), "{err}");
    run(2, 500).unwrap();
}

/// (i) Through the command from argv: two moved, the JSON fields, exit 0;
/// refused without a human at a terminal and in a contained lane.
#[test]
fn story_4458_command_from_argv() {
    let mut fx = fixture();
    for n in 1..=3 {
        fx.put(n, |g| g.expires_at = ended(10));
    }
    let action = crate::command_registry::parse_command(vec![
        "aida",
        "mandate",
        "retire-grants",
        "--max",
        "2",
        "--json",
    ])
    .registered::<crate::mandate::MandateArgs>()
    .action;
    let crate::cli::MandateAction::RetireGrants {
        days,
        max,
        dry_run,
        json,
    } = action
    else {
        panic!("{action:?}");
    };
    let mut out = Vec::new();
    let mut command =
        |out: &mut Vec<u8>| crate::mandate::retire_grants_command(days, max, dry_run, json, out);
    let refused = command(&mut out).unwrap_err().to_string();
    assert!(refused.contains("direct human session"), "{refused}");
    fx.env.set_terminal(true);
    fx.env.set_key("AIDA_CONTAINED", "1");
    let refused = command(&mut out).unwrap_err().to_string();
    assert!(refused.contains("contained lane"), "{refused}");
    assert_eq!(archived_count().0, 0);
    fx.env.unset_key("AIDA_CONTAINED");
    command(&mut out).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["moved"], serde_json::json!([id(3), id(2)]));
    assert_eq!(
        (json["files_read"].as_u64(), json["left"].as_u64()),
        (Some(3), Some(1))
    );
    assert_eq!(json["dry_run"], false);
    assert_eq!(archived_count().0, 2);
}
