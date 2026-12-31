//! STORY-4458 slice 3A, PR 2: `aida mandate retire-grants` puts old grant
//! records away and nothing else. Every test works on made records under its
//! own temp home; the real grant store is never touched.
// trace:STORY-4458 | ai:claude
use super::super::{
    extend_grants_for_test, grant_check_id, grant_inventory, grant_lock_dir, grant_path,
    own_process_token, pid_binding_token, read_grant, renewable_parent, revoke_by_id, test_support,
    write_grant, ExtensionOutcome, GrantCheck, BEFORE_LOCKED_RENEWAL, GRANT_ENV,
};
use super::test_seam::{ResetSeams, AFTER_LISTING, ARCHIVE_DEV, BEFORE_LOCK, BEFORE_RENAME};
use super::*;
use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER as USER};
use std::os::unix::ffi::OsStrExt;

pub(crate) const DEAD: &str = "proc:3999999@111";

struct Fx {
    root: PathBuf,
    template: SeatGrant,
    env: AmbientGuard,
    living: Vec<std::process::Child>,
    _seams: ResetSeams,
    _tmp: tempfile::TempDir,
}

impl Drop for Fx {
    fn drop(&mut self) {
        for child in &mut self.living {
            let _ = child.kill();
            let _ = child.wait();
        }
        super::super::test_support::FOREIGN_NAMESPACE.with(|f| f.set(None));
    }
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
            (GRANT_ENV, None),
            ("USER", Some("story-4458-operator")),
            ("USERNAME", None),
        ],
    );
    let seed = test_support::mint_grant_for(&root, USER, "advisor", &["advisor"]);
    let mut template = read_grant(&seed).unwrap();
    std::fs::remove_file(grant_path(&seed).unwrap()).unwrap();
    template.binding = vec![DEAD.into()];
    template.expires_at = Utc::now() + Duration::hours(1);
    Fx {
        root,
        template,
        env,
        living: Vec::new(),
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

    /// A running process and its binding token.
    fn living_token(&mut self) -> (u32, String) {
        let child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .unwrap();
        let pid = child.id();
        self.living.push(child);
        (pid, pid_binding_token(pid).unwrap())
    }

    /// The command's operator floor passes: a terminal on the host.
    fn as_operator(&mut self) {
        self.env.set_terminal(true);
        super::super::test_support::FOREIGN_NAMESPACE.with(|f| f.set(Some(false)));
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

fn live(id: &str) -> bool {
    grant_path(id).unwrap().exists()
}

fn away(id: &str) -> bool {
    !live(id) && archived_path(id).exists()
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

fn skipped(report: &RetireReport, reason: &str) -> Vec<String> {
    let mut ids = report.skipped.get(reason).cloned().unwrap_or_default();
    ids.sort();
    ids
}

/// The fixtures of test a, by what the mover must do with them.
struct A {
    never: Vec<String>,
    moved: Vec<String>,
    chain: [String; 3],
    live_child_parent: String,
    living: String,
    foreign: String,
    no_process: [String; 2],
}

fn a_fixture(fx: &mut Fx) -> A {
    let valid = fx.put(1, |_| {});
    let valid_child = fx.put(2, |g| {
        g.parent_grant_id = Some(valid.clone());
        g.launch_cap_recorded = true;
    });
    let ended_child = fx.put(3, |g| {
        g.parent_grant_id = Some(valid.clone());
        g.expires_at = ended(10);
    });
    let live_child_parent = fx.put(4, |g| g.expires_at = ended(10));
    let young_child = fx.put(5, |g| {
        g.parent_grant_id = Some(live_child_parent.clone());
        g.expires_at = ended(1);
    });
    let young = fx.put(6, |g| g.revoked_at = Some(ended(3)));
    let (_, token) = fx.living_token();
    let living = fx.put(7, |g| {
        g.expires_at = ended(10);
        g.binding = vec![token];
    });
    let foreign = fx.put(8, |g| {
        g.expires_at = ended(10);
        g.binding = vec!["proc:3999999@pidns-1/111".into()];
    });
    let unbound_29 = fx.put(9, |g| {
        g.expires_at = ended(29);
        g.binding.clear();
    });
    let key_29 = fx.put(10, |g| {
        g.expires_at = ended(29);
        g.binding = vec![format!("key:{}", "ab".repeat(32))];
    });
    let a = fx.put(11, |g| g.expires_at = ended(9));
    let b = fx.put(12, |g| {
        g.parent_grant_id = Some(a.clone());
        g.expires_at = ended(9);
    });
    let c = fx.put(13, |g| {
        g.parent_grant_id = Some(b.clone());
        g.revoked_at = Some(ended(8));
        g.expires_at = ended(9);
    });
    let unbound_31 = fx.put(14, |g| {
        g.expires_at = ended(31);
        g.binding.clear();
    });
    let key_31 = fx.put(15, |g| {
        g.expires_at = ended(31);
        g.binding = vec![format!("key:{}", "cd".repeat(32))];
    });
    std::fs::write(grant_dir().unwrap().join("notes.txt"), "not a grant").unwrap();
    A {
        never: vec![
            valid,
            valid_child,
            live_child_parent.clone(),
            young_child,
            young,
            living.clone(),
            foreign.clone(),
            unbound_29.clone(),
            key_29.clone(),
        ],
        moved: vec![
            ended_child,
            c.clone(),
            b.clone(),
            a.clone(),
            unbound_31,
            key_31,
        ],
        chain: [c, b, a],
        live_child_parent,
        living,
        foreign,
        no_process: [unbound_29, key_29],
    }
}

/// (a) What is never moved, what is, and why each stays; a chain goes
/// deepest first in one run.
#[test]
fn story_4458_a_what_is_moved_and_what_never_is() {
    let mut fx = fixture();
    let a = a_fixture(&mut fx);
    let report = run(7, 500).unwrap();
    for id in &a.never {
        assert!(
            live(id) && !archived_path(id).exists(),
            "{id} moved: {report:?}"
        );
    }
    for id in &a.moved {
        assert!(away(id), "{id} not moved: {report:?}");
    }
    let mut moved = report.moved.clone();
    moved.sort();
    let mut want = a.moved.clone();
    want.sort();
    assert_eq!(moved, want);
    let at = |id: &String| report.moved.iter().position(|m| m == id).unwrap();
    assert!(at(&a.chain[0]) < at(&a.chain[1]) && at(&a.chain[1]) < at(&a.chain[2]));
    assert_eq!(
        skipped(&report, LIVE_CHILD),
        vec![a.live_child_parent.clone()]
    );
    let mut living = vec![a.living.clone(), a.foreign.clone()];
    living.sort();
    assert_eq!(skipped(&report, LIVE_PROCESS), living);
    assert_eq!(skipped(&report, NAMES_NO_PROCESS), a.no_process.to_vec());
    assert_eq!((report.files_read, report.left), (15, 0));
    // A put-away grant that is presented is refused.
    assert!(matches!(
        grant_check_id(&fx.root, &a.chain[0]),
        GrantCheck::Rejected {
            reason: super::super::GrantRejection::PutAway(Some(_)),
            ..
        }
    ));
    let text = report.text();
    assert!(text.starts_with(&format!(
        "6 moved to {}",
        grant_archive_dir().unwrap().display()
    )));
    assert!(
        text.contains("skipped 2 (names no process, younger than 30 days)"),
        "{text}"
    );
}

/// (b) A running process presents an expired root as a relay does: the root
/// stays and the relay's two readings of it are the same after the run.
/// Once the process ended, the next run moves it.
#[test]
fn story_4458_b_a_running_relays_expired_root_stays() {
    let mut fx = fixture();
    let presented = fx.put(1, |g| {
        g.expires_at = ended(10);
        g.binding = vec![own_process_token().unwrap()];
    });
    let (pid, token) = fx.living_token();
    let other = fx.put(2, |g| {
        g.expires_at = ended(10);
        g.binding = vec![token];
    });
    fx.env.set_key(GRANT_ENV, &presented);
    let readings = |root: &Path| {
        (
            crate::relay_grant::hold(root, "advisor", false),
            format!(
                "{:?}",
                renewable_parent(root, &presented, Duration::hours(2)).map(|g| g.id)
            ),
        )
    };
    let before = readings(&fx.root);
    assert!(before.0.is_some(), "an expired presented root holds");
    let report = run(7, 500).unwrap();
    assert!(live(&presented) && live(&other), "{report:?}");
    let mut kept = vec![presented.clone(), other.clone()];
    kept.sort();
    assert_eq!(skipped(&report, LIVE_PROCESS), kept);
    assert_eq!(readings(&fx.root), before);
    let mut child = fx.living.pop().unwrap();
    assert_eq!(child.id(), pid);
    child.kill().unwrap();
    child.wait().unwrap();
    let report = run(7, 500).unwrap();
    assert_eq!(report.moved, vec![other.clone()]);
    assert!(away(&other) && live(&presented));
    assert_eq!(readings(&fx.root), before);
}

/// (c) `--max` cuts a chain: the parent of a child left over stays, and the
/// next run takes both.
#[test]
fn story_4458_c_max_cuts_a_chain() {
    let fx = fixture();
    let a = fx.put(1, |g| g.expires_at = ended(9));
    let b = fx.put(2, |g| {
        g.parent_grant_id = Some(a.clone());
        g.expires_at = ended(9);
    });
    let c = fx.put(3, |g| {
        g.parent_grant_id = Some(b.clone());
        g.expires_at = ended(9);
    });
    let first = run(7, 1).unwrap();
    assert_eq!((first.moved.clone(), first.left), (vec![c.clone()], 1));
    assert_eq!(skipped(&first, LIVE_CHILD), vec![a.clone()]);
    assert!(away(&c) && live(&b) && live(&a));
    assert!(first.text().contains("1 left for the next run"));
    let second = run(7, 500).unwrap();
    assert_eq!(second.moved, vec![b.clone(), a.clone()]);
    assert!(away(&b) && away(&a));
}

/// (d) One broken file with a grant's name stops the run before the first
/// move and is named.
#[test]
fn story_4458_d_one_broken_file_stops_the_run() {
    let fx = fixture();
    let old: Vec<String> = (1..=5)
        .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
        .collect();
    let bad = grant_dir().unwrap().join(format!("{}.json", id(99)));
    let other_id = {
        let mut g = fx.template.clone();
        g.id = id(98);
        serde_json::to_vec(&g).unwrap()
    };
    for broken in 0..3 {
        match broken {
            0 => std::fs::write(&bad, "{").unwrap(),
            1 => std::fs::write(&bad, &other_id).unwrap(),
            _ => std::fs::create_dir(&bad).unwrap(),
        }
        let err = run(7, 500).unwrap_err().to_string();
        assert!(
            err.contains(&id(99)) && err.contains("nothing was moved"),
            "{err}"
        );
        assert!(old.iter().all(|id| live(id)));
        assert_eq!(archived_count(), (0, true));
        let _ = std::fs::remove_file(&bad);
    }
}

/// (d) A file gone between the listing and its read is skipped and named;
/// the run goes on.
#[test]
fn story_4458_d_a_vanished_file_is_skipped() {
    let fx = fixture();
    let old: Vec<String> = (1..=5)
        .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
        .collect();
    let gone = old[0].clone();
    let named = gone.clone();
    AFTER_LISTING.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_| {
            std::fs::remove_file(grant_path(&gone).unwrap()).unwrap();
        }))
    });
    let report = run(7, 500).unwrap();
    assert_eq!(report.files_read, 4);
    assert_eq!(skipped(&report, GONE), vec![named]);
    assert_eq!(report.moved, old[1..].to_vec());
}

/// (e) A renewal of a valid grant beside a run, both orders: the valid
/// grant is extended and never moved; the old ones are moved.
#[test]
fn story_4458_e_renewal_beside_a_run() {
    for renewal_inside_the_run in [true, false] {
        let fx = fixture();
        let valid = fx.put(1, |_| {});
        let old: Vec<String> = (2..=4)
            .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
            .collect();
        let (root, target) = (fx.root.clone(), Utc::now() + Duration::hours(3));
        let report = if renewal_inside_the_run {
            let renewed = std::rc::Rc::new(std::cell::Cell::new(false));
            let once = renewed.clone();
            BEFORE_RENAME.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |_| {
                    if !once.replace(true) {
                        extend_grants_for_test(&root, USER, target, Utc::now());
                    }
                }))
            });
            let report = run(7, 500).unwrap();
            assert!(renewed.get());
            report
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
            let report = out.borrow_mut().take().unwrap();
            report
        };
        assert_eq!(report.moved, old);
        assert!(live(&valid) && !archived_path(&valid).exists());
        assert_eq!(read_grant(&valid).unwrap().expires_at, target);
        assert!(matches!(
            super::super::grant_check_for_at(&fx.root, &valid, USER, Utc::now()),
            GrantCheck::Valid(_)
        ));
    }
}

/// (e) A revoke beside the move of an ended record, both orders. Revoked
/// first: it is younger now and stays. The move first, holding the record
/// lock: the revoke writes nothing. A revoke that still writes the live file
/// (its lock file swept while held): both copies refuse, the next run names
/// it and replaces nothing.
#[test]
fn story_4458_e_revoke_beside_the_move() {
    use fs2::FileExt;
    for revoke_first in [true, false] {
        let fx = fixture();
        let target = fx.put(1, |g| g.expires_at = ended(10));
        let bytes = std::fs::read(grant_path(&target).unwrap()).unwrap();
        let held = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen = held.clone();
        let revoker = std::rc::Rc::new(std::cell::RefCell::new(None));
        let thread = revoker.clone();
        if revoke_first {
            BEFORE_LOCK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|id| assert!(revoke_by_id(id).unwrap())))
            });
        } else {
            BEFORE_RENAME.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |id| {
                    let lock = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .open(grant_lock_dir().unwrap().join(format!("{id}.lock")))
                        .unwrap();
                    seen.set(Some(lock.try_lock_exclusive().is_err()));
                    let id = id.to_string();
                    *thread.borrow_mut() = Some(std::thread::spawn(move || {
                        revoke_by_id(&id).unwrap_or(false)
                    }));
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }))
            });
        }
        let report = run(7, 500).unwrap();
        BEFORE_LOCK.with(|h| *h.borrow_mut() = None);
        BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
        if revoke_first {
            assert!(live(&target) && report.moved.is_empty(), "{report:?}");
            assert!(read_grant(&target).unwrap().revoked_at.is_some());
            continue;
        }
        assert_eq!(
            held.get(),
            Some(true),
            "the record lock was not held for the move"
        );
        assert!(!revoker.borrow_mut().take().unwrap().join().unwrap());
        assert_eq!(report.moved, vec![target.clone()]);
        assert!(!live(&target));
        assert_eq!(std::fs::read(archived_path(&target)).unwrap(), bytes);
        // A late revoke whose lock file was swept writes the live file again.
        let mut late: SeatGrant = serde_json::from_slice(&bytes).unwrap();
        late.revoked_at = Some(ended(8));
        write_grant(&late).unwrap();
        let live_bytes = std::fs::read(grant_path(&target).unwrap()).unwrap();
        assert!(matches!(
            grant_check_id(&fx.root, &target),
            GrantCheck::Rejected {
                reason: super::super::GrantRejection::Revoked { .. },
                ..
            }
        ));
        let again = run(7, 500).unwrap();
        assert_eq!(skipped(&again, IN_BOTH_PLACES), vec![target.clone()]);
        assert_eq!(
            std::fs::read(grant_path(&target).unwrap()).unwrap(),
            live_bytes
        );
        assert_eq!(std::fs::read(archived_path(&target)).unwrap(), bytes);
    }
}

/// (e) A record that became younger between the scan and its lock (revoked
/// anew) stays: the rule is judged again under the lock.
#[test]
fn story_4458_e_a_record_revoked_anew_after_the_scan_stays() {
    let fx = fixture();
    let target = fx.put(1, |g| g.expires_at = ended(10));
    let other = fx.put(2, |g| g.expires_at = ended(10));
    let victim = target.clone();
    BEFORE_LOCK.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |id| {
            if id == victim {
                let mut g = read_grant(id).unwrap();
                g.revoked_at = Some(Utc::now());
                write_grant(&g).unwrap();
            }
        }))
    });
    let report = run(7, 500).unwrap();
    assert_eq!(report.moved, vec![other]);
    assert_eq!(skipped(&report, YOUNGER_NOW), vec![target.clone()]);
    assert!(live(&target) && !archived_path(&target).exists());
}

/// (f) Two runs at once: the second says so, moves nothing and succeeds.
#[test]
fn story_4458_f_two_runs_at_once() {
    let fx = fixture();
    let old: Vec<String> = (1..=3)
        .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
        .collect();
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
    let second = nested.borrow_mut().take().unwrap();
    assert!(
        second.another_run_active && second.moved.is_empty(),
        "{second:?}"
    );
    assert_eq!(
        second.text(),
        "another retire-grants run is active; 0 moved\n"
    );
    assert_eq!(first.moved, old);
    let lock = std::fs::symlink_metadata(grant_archive_dir().unwrap().join(".run.lock")).unwrap();
    assert!(lock.is_file());
    assert_eq!(lock.permissions().mode() & 0o777, 0o600);
}

/// (f) A copy in the archive already: named "in both places", both files
/// byte for byte as before.
#[test]
fn story_4458_f_a_copy_in_the_archive_is_never_replaced() {
    let fx = fixture();
    let copy = fx.put(1, |g| g.expires_at = ended(10));
    let live_bytes = std::fs::read(grant_path(&copy).unwrap()).unwrap();
    let archived_bytes = serde_json::to_vec(&read_grant(&copy).unwrap()).unwrap();
    assert_ne!(live_bytes, archived_bytes);
    let archive = grant_archive_dir().unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&archive)
        .unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(archive.join(&copy[..2]))
        .unwrap();
    std::fs::write(archived_path(&copy), &archived_bytes).unwrap();
    let report = run(7, 500).unwrap();
    assert!(report.moved.is_empty());
    assert_eq!(skipped(&report, IN_BOTH_PLACES), vec![copy.clone()]);
    assert!(report
        .text()
        .contains(&format!("skipped 1 (in both places):\n  {copy}\n")));
    assert_eq!(
        std::fs::read(grant_path(&copy).unwrap()).unwrap(),
        live_bytes
    );
    assert_eq!(std::fs::read(archived_path(&copy)).unwrap(), archived_bytes);
}

/// (f) An archive on another file system, a link, or not of mode 700:
/// refused before the first move.
#[test]
fn story_4458_f_the_archive_must_be_private_and_beside_the_store() {
    let fx = fixture();
    let old: Vec<String> = (1..=3)
        .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
        .collect();
    let dev = std::fs::metadata(grant_dir().unwrap()).unwrap().dev();
    ARCHIVE_DEV.with(|d| d.set(Some(dev + 1)));
    let err = run(7, 500).unwrap_err().to_string();
    assert!(err.contains("another file system"), "{err}");
    ARCHIVE_DEV.with(|d| d.set(None));
    let archive = grant_archive_dir().unwrap();
    std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o750)).unwrap();
    let err = run(7, 500).unwrap_err().to_string();
    assert!(err.contains("must be 700"), "{err}");
    std::fs::remove_dir_all(&archive).unwrap();
    let elsewhere = fx.root.join("elsewhere");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    std::os::unix::fs::symlink(&elsewhere, &archive).unwrap();
    let err = run(7, 500).unwrap_err().to_string();
    assert!(err.contains("not a real directory"), "{err}");
    assert!(old.iter().all(|id| live(id)));
}

/// (g) The set of valid grants and each renewal's target are the same after
/// a run over every fixture of (a); no lock file of a moved record is left.
#[test]
fn story_4458_g_valid_grants_and_renewal_targets_do_not_change() {
    let mut fx = fixture();
    let _a = a_fixture(&mut fx);
    let target = Utc::now() + Duration::hours(3);
    let snapshot = |fx: &Fx| {
        let now = Utc::now();
        let renewal = extend_grants_for_test(&fx.root, USER, target, now);
        let mut targets: Vec<_> = renewal
            .grants
            .iter()
            .filter(|g| g.outcome != ExtensionOutcome::Skipped)
            .map(|g| (g.id.clone(), g.expires_at))
            .collect();
        targets.sort();
        let inventory = grant_inventory(&fx.root, &fx.root, Some(USER), now);
        let mut valid: Vec<_> = inventory
            .grants
            .iter()
            .filter(|g| g.valid)
            .map(|g| (g.id.clone(), g.expires_at))
            .collect();
        valid.sort();
        assert!(renewal
            .grants
            .iter()
            .all(|g| g.outcome != ExtensionOutcome::Refused));
        (valid, targets)
    };
    let before = snapshot(&fx);
    assert_eq!(before.0.len(), 2, "{before:?}");
    assert_eq!(before.1, before.0);
    let report = run(7, 500).unwrap();
    assert_eq!(report.moved.len(), 6);
    assert_eq!(snapshot(&fx), before);
    for id in &report.moved {
        let lock = grant_lock_dir().unwrap().join(format!("{id}.lock"));
        assert!(!lock.exists(), "{id}");
    }
}

/// (h) `--days`: 7 by default, 1 refused naming the flag, 2 runs. Not the
/// operator, a contained lane, off the host: the refusal of the other
/// operator commands, and nothing created, not even the archive folder.
#[test]
fn story_4458_h_days_and_who_may_run_it() {
    let mut fx = fixture();
    fx.put(1, |g| g.expires_at = ended(10));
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
    assert_eq!(parsed(&["--days", "2", "--max", "3"]), (2, 3));
    let nothing_made = || {
        assert!(!grant_archive_dir().unwrap().exists());
        assert!(!grant_lock_dir().unwrap().exists());
        assert!(live(&id(1)));
    };
    for days in [0, 1] {
        let err = run(days, 500).unwrap_err().to_string();
        assert!(err.contains("`--days` must be at least 2"), "{err}");
        nothing_made();
    }
    let as_operator = || {
        retire_grants_as_operator(RetireOptions {
            days: 7,
            max: 500,
            dry_run: false,
        })
    };
    let refused = |r: Result<RetireReport>| {
        assert_eq!(
            r.unwrap_err().to_string(),
            crate::gate::mandate::MANDATE_HUMAN_REFUSAL
        );
        nothing_made();
    };
    fx.as_operator();
    fx.env.set_terminal(false);
    refused(as_operator());
    fx.as_operator();
    fx.env.set_key("AIDA_AGENT_NAME", "claude-implementer-1");
    refused(as_operator());
    fx.env.unset_key("AIDA_AGENT_NAME");
    fx.env.set_key("AIDA_CONTAINED", "1");
    refused(as_operator());
    fx.env.unset_key("AIDA_CONTAINED");
    super::super::test_support::FOREIGN_NAMESPACE.with(|f| f.set(Some(true)));
    refused(as_operator());
    fx.as_operator();
    fx.env.set_key("USER", " ");
    refused(as_operator());
    fx.env.set_key("USER", "story-4458-operator");
    assert_eq!(as_operator().unwrap().moved, vec![id(1)]);
    fx.put(2, |g| g.expires_at = ended(3));
    assert_eq!(run(2, 500).unwrap().moved, vec![id(2)]);
}

/// The action `aida <argv>` parses to.
fn mandate_action(argv: &[&str]) -> crate::cli::MandateAction {
    let mut full = vec!["aida", "mandate"];
    full.extend_from_slice(argv);
    crate::command_registry::parse_command(full)
        .registered::<crate::mandate::MandateArgs>()
        .action
}

/// `aida mandate retire-grants <args>` as the operator runs it, its output.
pub(crate) fn retire_from_argv(args: &[&str]) -> String {
    try_retire_from_argv(args).unwrap()
}

/// [`retire_from_argv`], its refusal too.
fn try_retire_from_argv(args: &[&str]) -> Result<String> {
    let mut argv = vec!["retire-grants"];
    argv.extend_from_slice(args);
    let crate::cli::MandateAction::RetireGrants {
        days,
        max,
        dry_run,
        json,
    } = mandate_action(&argv)
    else {
        panic!("{argv:?}");
    };
    let mut out = Vec::new();
    crate::mandate::retire_grants_command(days, max, dry_run, json, &mut out)?;
    Ok(String::from_utf8(out).unwrap())
}

/// (i) From argv: `--max 2 --json` moves two and says so in its fields.
#[test]
fn story_4458_i_max_2_json_from_argv() {
    let mut fx = fixture();
    fx.as_operator();
    for n in 1..=3 {
        fx.put(n, |g| g.expires_at = ended(10));
    }
    let out = retire_from_argv(&["--max", "2", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["moved"], serde_json::json!([id(1), id(2)]));
    assert_eq!(json["files_read"], 3);
    assert_eq!(json["left"], 1);
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["another_run_active"], false);
    assert_eq!(json["skipped"], serde_json::json!({}));
    assert_eq!(
        json["folder"],
        grant_archive_dir().unwrap().to_str().unwrap()
    );
    assert_eq!(archived_count(), (2, true));
}

/// Counts what is opened inside the watched folders, by inotify: every
/// open of a file or of the folder itself, whoever opens it. Open and close
/// events alternate, so the kernel never folds two opens into one.
struct Opens {
    fd: i32,
    watched: HashMap<i32, PathBuf>,
}

impl Opens {
    fn watch(dirs: &[PathBuf]) -> Self {
        // SAFETY: plain syscalls on a descriptor this struct owns.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
        let mut watched = HashMap::new();
        for dir in dirs {
            let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
            let mask = libc::IN_OPEN | libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE;
            // SAFETY: as above.
            let wd = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) };
            assert!(
                wd >= 0,
                "{}: {}",
                dir.display(),
                std::io::Error::last_os_error()
            );
            watched.insert(wd, dir.clone());
        }
        Opens { fd, watched }
    }

    /// Every event so far: the path (the folder itself for its own events)
    /// and the mask.
    fn events(&self) -> Vec<(PathBuf, u32)> {
        let size = std::mem::size_of::<libc::inotify_event>();
        let (mut out, mut buf) = (Vec::new(), vec![0u8; 1 << 16]);
        loop {
            // SAFETY: reads into a buffer of the given length.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return out;
            }
            let mut at = 0;
            while at < n as usize {
                // SAFETY: the kernel wrote a whole event at `at`.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
                assert_eq!(ev.mask & libc::IN_Q_OVERFLOW, 0, "inotify queue overflowed");
                let name = &buf[at + size..at + size + ev.len as usize];
                let name = name.split(|b| *b == 0).next().unwrap_or_default();
                let dir = &self.watched[&ev.wd];
                let path = match name.is_empty() {
                    true => dir.clone(),
                    false => dir.join(std::ffi::OsStr::from_bytes(name)),
                };
                out.push((path, ev.mask));
                at += size + ev.len as usize;
            }
        }
    }

    /// Opens of files (not folders), by path.
    fn files_opened(events: &[(PathBuf, u32)]) -> HashMap<PathBuf, usize> {
        let mut counts = HashMap::new();
        for (path, mask) in events {
            if mask & libc::IN_OPEN != 0 && mask & libc::IN_ISDIR == 0 {
                *counts.entry(path.clone()).or_default() += 1;
            }
        }
        counts
    }
}

impl Drop for Opens {
    fn drop(&mut self) {
        // SAFETY: closes the descriptor this struct owns.
        unsafe { libc::close(self.fd) };
    }
}

/// (i) From argv: `--dry-run` moves nothing, creates and locks nothing, and
/// opens no record for writing.
#[test]
fn story_4458_i_dry_run_from_argv() {
    let mut fx = fixture();
    fx.as_operator();
    let old: Vec<String> = (1..=3)
        .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
        .collect();
    let before: Vec<_> = old
        .iter()
        .map(|id| std::fs::read(grant_path(id).unwrap()).unwrap())
        .collect();
    let opens = Opens::watch(&[grant_dir().unwrap()]);
    let text = retire_from_argv(&["--dry-run"]);
    assert!(text.starts_with("3 would put away to "), "{text}");
    let json: serde_json::Value =
        serde_json::from_str(&retire_from_argv(&["--dry-run", "--json"])).unwrap();
    assert_eq!(json["would_put_away"], serde_json::json!(old));
    assert_eq!(json["moved"], serde_json::json!([]));
    let events = opens.events();
    assert!(
        events
            .iter()
            .all(|(_, mask)| mask & libc::IN_CLOSE_WRITE == 0),
        "{events:?}"
    );
    assert_eq!(Opens::files_opened(&events).len(), 3, "{events:?}");
    for (id, bytes) in old.iter().zip(before) {
        assert_eq!(std::fs::read(grant_path(id).unwrap()).unwrap(), bytes);
    }
    assert!(!grant_archive_dir().unwrap().exists());
    assert!(!grant_lock_dir().unwrap().exists());
}

/// `aida mandate status [--json]` from argv, as anyone runs it.
fn status_from_argv(json: bool) {
    let mut argv = vec!["status"];
    if json {
        argv.push("--json");
    }
    crate::mandate::handle_mandate(&mandate_action(&argv)).unwrap();
}

/// `n` valid grant files in the archive, spread over its subfolders.
fn archive_records(fx: &Fx, n: u64) -> Vec<PathBuf> {
    let archive = grant_archive_dir().unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&archive)
        .unwrap();
    let mut subs = HashSet::new();
    for k in 0..n {
        let mut g = fx.template.clone();
        g.id = format!("{:02x}{:06x}-0000-4000-8000-{k:012x}", k % 256, k);
        g.expires_at = ended(40);
        let path = archived_path(&g.id);
        if subs.insert(path.parent().unwrap().to_path_buf()) {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(path.parent().unwrap())
                .unwrap();
        }
        std::fs::write(path, serde_json::to_vec(&g).unwrap()).unwrap();
    }
    let mut subs: Vec<PathBuf> = subs.into_iter().collect();
    subs.push(archive);
    subs
}

/// (i) From argv: status with 2,000 names in the archive opens none of them
/// and says how many were put away, where.
#[test]
fn story_4458_i_status_from_argv_opens_no_archived_record() {
    let fx = fixture();
    let archive = archive_records(&fx, 2_000);
    assert_eq!(archived_count(), (2_000, true));
    let opens = Opens::watch(&archive);
    status_from_argv(false);
    status_from_argv(true);
    let opened = Opens::files_opened(&opens.events());
    assert!(opened.is_empty(), "{opened:?}");
    let state = crate::gate::mandate::MandateState::None;
    let now = Utc::now();
    let report = |json| {
        crate::mandate::operator_status_report(&state, now, None, &fx.root, (json, false), &[])
            .unwrap()
    };
    let line = format!(
        "2000 put away in {}\n",
        grant_archive_dir().unwrap().display()
    );
    assert!(report(false).contains(&line), "{}", report(false));
    let json: serde_json::Value = serde_json::from_str(&report(true)).unwrap();
    assert_eq!(json["grant_inventory"]["archived_count"], 2_000);
    assert_eq!(json["grant_inventory"]["archived_count_complete"], true);
}

/// (j) Status counts its openings, no time measured: 40 active and 2,000
/// archived records. Status and `--json` open nothing in the archive, every
/// active record at least once and none more than twice, and read the
/// active folder once each. After 30 of the 40 are put away, 12 at most.
#[test]
fn story_4458_j_status_opens_only_the_active_records() {
    let fx = fixture();
    let mut archive = archive_records(&fx, 2_000);
    let old: Vec<String> = (1..=30)
        .map(|n| fx.put(n, |g| g.expires_at = ended(10)))
        .collect();
    let valid: Vec<String> = (31..=40).map(|n| fx.put(n, |_| {})).collect();
    let live_dir = grant_dir().unwrap();
    archive.push(live_dir.clone());
    let count = |watch: &[PathBuf], active: &[String], most: usize| {
        for json in [false, true] {
            let opens = Opens::watch(watch);
            status_from_argv(json);
            let events = opens.events();
            let opened = Opens::files_opened(&events);
            assert!(
                opened
                    .keys()
                    .all(|p| p.parent() == Some(live_dir.as_path())),
                "json={json}: an archived record was opened: {opened:?}"
            );
            for id in active {
                let n = opened.get(&grant_path(id).unwrap()).copied().unwrap_or(0);
                assert!((1..=2).contains(&n), "json={json}: {id} opened {n} times");
            }
            let total: usize = opened.values().sum();
            assert!(total <= most, "json={json}: {total} openings: {opened:?}");
            let folder_reads = events
                .iter()
                .filter(|(p, m)| *p == live_dir && m & libc::IN_OPEN != 0)
                .count();
            assert_eq!(
                folder_reads, 1,
                "json={json}: the active folder was read {folder_reads} times"
            );
        }
    };
    let all: Vec<String> = old.iter().chain(&valid).cloned().collect();
    count(&archive, &all, 42);
    let report = run(7, 500).unwrap();
    assert_eq!(report.moved, old);
    let sub = archived_path(&old[0]).parent().unwrap().to_path_buf();
    if !archive.contains(&sub) {
        archive.push(sub);
    }
    count(&archive, &valid, 12);
}

/// A copy of live record `id` in the archive, its folders of mode 700.
fn archive_copy(id: &str) {
    let path = archived_path(id);
    let mut dirs = std::fs::DirBuilder::new();
    dirs.recursive(true).mode(0o700);
    dirs.create(path.parent().unwrap()).unwrap();
    std::fs::copy(grant_path(id).unwrap(), path).unwrap();
}

fn json_from_argv(args: &[&str]) -> serde_json::Value {
    let mut args = args.to_vec();
    args.push("--json");
    serde_json::from_str(&retire_from_argv(&args)).unwrap()
}

fn ended_10(g: &mut SeatGrant) {
    g.expires_at = ended(10);
}

/// (1) In another pid namespace the command is refused from argv and
/// creates nothing, though the familiar init and a session id other than
/// zero say "host"; in the initial one the same argv runs.
#[test]
fn story_4458_k_only_the_initial_pid_namespace_runs_it() {
    let mut fx = fixture();
    fx.as_operator();
    let old = fx.put(1, ended_10);
    for init in ["systemd", "init", "launchd"] {
        let foreign = super::super::foreign_namespace_from(4458, init);
        assert!(!foreign, "{init} with session 4458 looks like the host");
        super::super::test_support::FOREIGN_NAMESPACE.with(|f| f.set(Some(foreign)));
        let refused = crate::gate::review_authority::with_pid_namespace(Some("4026532458"), || {
            try_retire_from_argv(&["--json"])
        });
        let err = refused.unwrap_err().to_string();
        assert_eq!(err, crate::gate::mandate::MANDATE_HUMAN_REFUSAL);
        assert!(!grant_archive_dir().unwrap().exists() && !grant_lock_dir().unwrap().exists());
        assert!(live(&old));
    }
    assert_eq!(json_from_argv(&[])["moved"], serde_json::json!([old]));
}

/// (2, 3) A child already in both places and its old parent: the preview
/// looks at the archive and names what the run then does, each id on its
/// own line in text, and the same in JSON.
#[test]
fn story_4458_l_the_preview_names_what_the_run_does() {
    let mut fx = fixture();
    fx.as_operator();
    let parent = fx.put(1, ended_10);
    let child = fx.put(2, |g| {
        ended_10(g);
        g.parent_grant_id = Some(parent.clone());
    });
    let other = fx.put(3, ended_10);
    archive_copy(&child);
    let preview = json_from_argv(&["--dry-run"]);
    assert_eq!(preview["would_put_away"], serde_json::json!([other]));
    let skipped = serde_json::json!({"in both places": [child], "live child": [parent]});
    assert_eq!(preview["skipped"], skipped);
    let text = retire_from_argv(&["--dry-run"]);
    let folder = grant_archive_dir().unwrap();
    let want = format!(
        "1 would put away to {}; 3 grant files read\n  {other}\n\
         skipped 1 (in both places):\n  {child}\n\
         skipped 1 (live child):\n  {parent}\n0 left for the next run\n",
        folder.display()
    );
    assert_eq!(text, want);
    assert_eq!(
        retire_from_argv(&[]),
        want.replace("would put away", "moved")
    );
    assert!(away(&other) && live(&parent) && live(&child));
}

/// (4) `--max 2` counts moved records only: three in both places and a busy
/// one before two movable ones, all worked through in one run. Once the
/// lock waits are spent, the rest is left for the next run.
#[test]
fn story_4458_m_max_counts_only_what_was_moved() {
    use fs2::FileExt;
    let mut fx = fixture();
    fx.as_operator();
    let both: Vec<String> = (1..=3)
        .map(|n| {
            let id = fx.put(n, ended_10);
            archive_copy(&id);
            id
        })
        .collect();
    let busy = fx.put(4, ended_10);
    // Held from a file of its own; taken again after a run, whose sweep
    // removes the lock files of ended grants.
    let hold = || {
        std::fs::create_dir_all(grant_lock_dir().unwrap()).unwrap();
        let held = std::fs::File::create(grant_lock_dir().unwrap().join(format!("{busy}.lock")));
        held.as_ref().unwrap().try_lock_exclusive().unwrap();
        held
    };
    let held = hold();
    let movable = [fx.put(5, ended_10), fx.put(6, ended_10)];
    let out = json_from_argv(&["--max", "2"]);
    assert_eq!(out["moved"], serde_json::json!(movable));
    assert_eq!(out["skipped"]["in both places"], serde_json::json!(both));
    assert_eq!(out["skipped"]["busy"], serde_json::json!([busy]));
    assert_eq!(out["left"], 0);
    let later = [fx.put(7, ended_10), fx.put(8, ended_10)];
    drop(held);
    let _held = hold();
    super::test_seam::LOCK_WAITS.with(|w| w.set(Some(std::time::Duration::from_secs(1))));
    let out = json_from_argv(&[]);
    assert_eq!(out["skipped"]["busy"], serde_json::json!([busy]));
    assert_eq!(
        (out["moved"].clone(), out["left"].clone()),
        (serde_json::json!([]), 2.into())
    );
    assert!(live(&later[0]) && live(&later[1]));
}

/// (5) Under the lock a record is gone, broken or not readable, or its lock
/// fails other than busy: each stays where it is and is counted and named,
/// in text and in JSON.
#[test]
fn story_4458_n_nothing_is_silent() {
    for json in [false, true] {
        let mut fx = fixture();
        fx.as_operator();
        let ids: Vec<String> = (1..=5).map(|n| fx.put(n, ended_10)).collect();
        let lock_dir = grant_lock_dir().unwrap();
        std::fs::create_dir_all(lock_dir.join(format!("{}.lock", ids[3]))).unwrap();
        BEFORE_LOCK.with(|h| {
            *h.borrow_mut() = Some(Box::new(|id| {
                let path = grant_path(id).unwrap();
                match id.chars().last() {
                    Some('1') => std::fs::remove_file(path).unwrap(),
                    Some('2') => std::fs::write(path, "{").unwrap(),
                    Some('3') => {
                        std::fs::remove_file(&path).unwrap();
                        std::fs::create_dir(path).unwrap();
                    }
                    _ => {}
                }
            }))
        });
        let reasons = [GONE, BROKEN, NOT_READABLE, LOCK_ERROR];
        match json {
            true => {
                let out = json_from_argv(&[]);
                for (id, reason) in ids.iter().zip(reasons) {
                    assert_eq!(out["skipped"][reason], serde_json::json!([id]), "{out}");
                }
                assert_eq!(out["moved"], serde_json::json!([ids[4]]));
            }
            false => {
                let text = retire_from_argv(&[]);
                for (id, reason) in ids.iter().zip(reasons) {
                    let line = format!("skipped 1 ({reason}):\n  {id}\n");
                    assert!(text.contains(&line), "{text}");
                }
            }
        }
        assert!(ids[..4].iter().all(|id| !archived_path(id).exists()));
        assert!(live(&ids[1]) && live(&ids[3]));
    }
}

/// (6) A named pipe, a link or a file of mode 644 at `.run.lock`: refused
/// before the first move, and the pipe does not hang the run.
#[test]
fn story_4458_o_the_run_lock_must_be_a_private_file() {
    for kind in ["pipe", "link", "mode 644"] {
        let mut fx = fixture();
        fx.as_operator();
        let old = fx.put(1, ended_10);
        let archive = grant_archive_dir().unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&archive)
            .unwrap();
        let lock = archive.join(".run.lock");
        let elsewhere = fx.root.join("elsewhere.lock");
        std::fs::write(&elsewhere, "").unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o600)).unwrap();
        match kind {
            "pipe" => {
                let path = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
                // SAFETY: makes a named pipe at a NUL-terminated path.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            "link" => std::os::unix::fs::symlink(&elsewhere, &lock).unwrap(),
            _ => {
                std::fs::write(&lock, "").unwrap();
                std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        // A reader opened late frees a writer that waits on the pipe.
        let (pipe, started) = (lock.clone(), std::time::Instant::now());
        let unblock = (kind == "pipe").then(|| {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let mut reader = std::fs::OpenOptions::new();
                let _ = reader.read(true).custom_flags(libc::O_NONBLOCK).open(pipe);
            })
        });
        let err = format!("{:#}", try_retire_from_argv(&[]).unwrap_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{kind}: it waited"
        );
        assert!(
            err.contains("run lock") && err.contains("nothing was moved"),
            "{kind}: {err}"
        );
        assert!(live(&old) && !archived_path(&old).exists(), "{kind}");
        unblock.map(|t| t.join().unwrap());
    }
}

/// (7) The archive is counted by name: a canonical id in its own shard
/// counts; another name, a wrong shard, a folder or a file at the top do
/// not, nor does a folder with a record's name. A listing that failed says
/// "at least", never a silent zero.
#[test]
fn story_4458_p_the_archive_counts_canonical_ids_in_their_shard() {
    let fx = fixture();
    archive_records(&fx, 3);
    let archive = grant_archive_dir().unwrap();
    std::fs::create_dir_all(archive.join("notes/backup.json")).unwrap();
    std::fs::write(archive.join("notes/backup.json/x.json"), "").unwrap();
    std::fs::create_dir(archive.join("00").join(format!("{}.json", id(70)))).unwrap();
    std::fs::write(archive.join("01").join(format!("{}.json", id(71))), "").unwrap();
    let upper = format!("{}.json", id(0xab).to_uppercase());
    std::fs::write(archive.join("00").join(upper), "").unwrap();
    std::fs::write(archive.join(format!("{}.json", id(72))), "").unwrap();
    assert_eq!(archived_count(), (3, true));
    std::fs::rename(&archive, fx.root.join("moved-archive")).unwrap();
    std::fs::write(&archive, "not a folder").unwrap();
    assert_eq!(archived_count(), (0, false));
    let state = crate::gate::mandate::MandateState::None;
    let report = |json| {
        let opts = (json, false);
        crate::mandate::operator_status_report(&state, Utc::now(), None, &fx.root, opts, &[])
            .unwrap()
    };
    assert!(
        report(false).contains("at least 0 put away in"),
        "{}",
        report(false)
    );
    let json: serde_json::Value = serde_json::from_str(&report(true)).unwrap();
    assert_eq!(json["grant_inventory"]["archived_count_complete"], false);
}

/// (8) PR 2a's evidence with the real command doing the move: a recorded
/// approval keeps its credit, also of a delegated reviewer whose parent was
/// put away in the same run.
#[test]
fn story_4458_q_the_command_keeps_a_recorded_approval() {
    use super::super::story_4458_evidence_tests::{allow, approval, credited};
    let mut fx = fixture();
    fx.as_operator();
    allow(&fx.root, USER, &["advisor", "reviewer"]);
    let old = |g: &mut SeatGrant| {
        g.issued_at = ended(12);
        ended_10(g);
    };
    let own = fx.put(1, old);
    let parent = fx.put(2, |g| {
        old(g);
        g.delegable_seats = vec!["reviewer".into()];
    });
    let child = fx.put(3, |g| {
        old(g);
        g.seat = "reviewer".into();
        g.parent_grant_id = Some(parent.clone());
    });
    let approve = |id: &str, seat| {
        let mut v = approval(id, seat, ended(11));
        v.attestation.as_mut().unwrap().grant_binding = vec![DEAD.into()];
        v
    };
    let (mine, theirs) = (approve(&own, "advisor"), approve(&child, "reviewer"));
    assert!(
        credited(&fx.root, &mine) && credited(&fx.root, &theirs),
        "live"
    );
    let out = json_from_argv(&[]);
    assert_eq!(out["moved"], serde_json::json!([child, own, parent]));
    assert!(credited(&fx.root, &mine), "its grant put away");
    assert!(credited(&fx.root, &theirs), "with its parent");
}

/// (8) Two principals, the session's grant put away by the command: the
/// principal chosen, the status and the renewal's set stay the same.
#[test]
fn story_4458_r_the_command_keeps_the_sessions_principal() {
    use super::super::story_4458_evidence_tests::{allow, operator_answers, OTHER};
    let mut fx = fixture();
    fx.as_operator();
    allow(&fx.root, OTHER, &["advisor"]);
    let theirs = |g: &mut SeatGrant| g.principal = OTHER.into();
    let session = fx.put(1, |g| {
        theirs(g);
        ended_10(g);
    });
    fx.put(2, theirs);
    fx.put(3, theirs);
    fx.put(4, |_| {});
    fx.env.set_key(GRANT_ENV, &session);
    let before = operator_answers(&fx.root, &session);
    assert_eq!(before.0, OTHER);
    assert_eq!(json_from_argv(&[])["moved"], serde_json::json!([session]));
    assert_eq!(operator_answers(&fx.root, &session), before);
}
