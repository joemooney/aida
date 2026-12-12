//! TASK-3143: a seat's tool-call hook extends the session key it holds after
//! its grant record was renewed from another keyring. Keyrings are per
//! thread; tests skip (like bug_1934's) when the kernel refuses a keyring.
// trace:TASK-3143 | ai:claude

use super::bug_1934_keyring_tests::{
    daemon_lane, fresh_keyring, key_bound_grant, pinned_env, SUBJECT,
};
use super::*;
use crate::gate::review_authority::with_identity_source;
use crate::grant_keyring::{install, read, KeyRead};
use std::time::Duration as Wait;

/// Run `f` on a thread with its own fresh keyring; `None` = skipped.
fn in_ring<R: Send>(f: impl FnOnce() -> R + Send) -> Option<R> {
    std::thread::scope(|s| s.spawn(|| fresh_keyring().then(f)).join().unwrap())
}
fn leaf(id: &str) -> PathBuf {
    crate::grant_expiry_notice::notice_leaf(id).unwrap()
}
fn audit_lines(id: &str) -> usize {
    std::fs::read_to_string(leaf(id).join("key-extensions.jsonl")).map_or(0, |s| s.lines().count())
}
/// Run `seat` in keyring A. Each `renew()` it calls is done by
/// `renew_elsewhere` on THIS thread: a thread starts in its creator's keyring
/// (and `install` links that one in), so B must never descend from A.
// trace:TASK-3143 | ai:claude
fn seat_with_renewer<R: Send>(id: &str, seat: impl FnOnce(&dyn Fn()) -> R + Send) -> Option<R> {
    std::thread::scope(|s| {
        let (ask, asked) = std::sync::mpsc::channel::<()>();
        let (done, renewed) = std::sync::mpsc::channel::<()>();
        let a = s.spawn(move || {
            let renew = || {
                ask.send(()).unwrap();
                renewed.recv().unwrap();
            };
            fresh_keyring().then(|| seat(&renew))
        });
        while asked.recv().is_ok() {
            renew_elsewhere(id);
            done.send(()).unwrap();
        }
        a.join().unwrap()
    })
}
/// From keyring B (which cannot reach A's key), as `aida mandate renew` does.
/// Call it only from a thread that never possessed A's key.
fn renew_elsewhere(id: &str) {
    let id = id.to_string();
    in_ring(move || {
        assert!(
            !crate::grant_keyring::extend(&id, 60),
            "B cannot reach A's key"
        );
        test_support::rewrite_grant(&id, |g| g.expires_at += Duration::hours(1));
    });
}
fn retime(root: &Path) {
    with_identity_source(daemon_lane(), || {
        crate::grant_expiry_notice::retime_held_key(root)
    });
}
fn sandbox_valid(root: &Path) -> bool {
    with_identity_source(daemon_lane(), || {
        matches!(grant_check(root), GrantCheck::Valid(_))
    })
}

#[test]
fn a_renewal_in_another_keyring_is_adopted_at_the_next_tool_call() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = pinned_env();
    for adopt in [true, false] {
        let secret = new_key_secret();
        let id = key_bound_grant(tmp.path(), &secret);
        env.set_key(GRANT_ENV, &id);
        let valid = seat_with_renewer(&id, |renew| {
            install(&id, secret.as_bytes(), 2).unwrap();
            renew();
            if adopt {
                retime(tmp.path());
            }
            std::thread::sleep(Wait::from_secs(3));
            sandbox_valid(tmp.path())
        });
        let Some(valid) = valid else { return };
        assert_eq!(valid, adopt, "adopt={adopt}");
    }
}

#[test]
fn refused_grants_and_unheld_keys_get_no_extension_and_no_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = pinned_env();
    let root = tmp.path();
    let cases = [
        "revoked",
        "parent-revoked",
        "expired",
        "other-digest",
        "not-held",
    ];
    // One seat thread (keyring) per case; the env is set here between the
    // seat's setup and its retime, and the 3 s waits overlap.
    std::thread::scope(|s| {
        for case in cases {
            // Minted here: the seat thread must not take the env lock this
            // thread holds.
            let parent = test_support::mint_grant_for(root, SUBJECT, "advisor", &["reviewer"]);
            let secret = new_key_secret();
            let own = key_bound_grant(root, &secret);
            env.set_key(GRANT_ENV, &parent);
            let (to_main, from_seat) = std::sync::mpsc::channel();
            let (go, from_main) = std::sync::mpsc::channel::<()>();
            s.spawn(move || {
                if !fresh_keyring() {
                    return to_main.send(None).unwrap();
                }
                let id = match case {
                    "parent-revoked" => issue_child(root, "reviewer", SUBJECT).unwrap().id,
                    _ => own,
                };
                match case {
                    "parent-revoked" => assert!(crate::grant_keyring::extend(&id, 2)),
                    "other-digest" => install(&id, new_key_secret().as_bytes(), 2).unwrap(),
                    "not-held" => {}
                    _ => install(&id, secret.as_bytes(), 2).unwrap(),
                }
                if case == "expired" {
                    test_support::rewrite_grant(&id, |g| {
                        g.expires_at = Utc::now() - Duration::minutes(1)
                    });
                }
                to_main.send(Some(id.clone())).unwrap();
                from_main.recv().unwrap();
                retime(root);
                let files = std::fs::read_dir(leaf(&id)).map_or(0, |d| d.count());
                to_main.send(None).unwrap();
                assert_eq!(files, 0, "{case}: no cache and no audit");
                std::thread::sleep(Wait::from_secs(3));
                let held = matches!(read(&id), KeyRead::Held(_));
                assert!(!held, "{case}: the key keeps its old TTL");
            });
            let Some(id) = from_seat.recv().unwrap() else {
                return;
            };
            match case {
                "revoked" => assert!(revoke_by_id(&id).unwrap()),
                "parent-revoked" => assert!(revoke_by_id(&parent).unwrap()),
                _ => {}
            }
            env.set_key(GRANT_ENV, &id);
            go.send(()).unwrap();
            let _ = from_seat.recv();
        }
    });
}

#[test]
fn one_audit_line_per_deadline_and_a_failed_attempt_stores_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = pinned_env();
    let secret = new_key_secret();
    let id = key_bound_grant(tmp.path(), &secret);
    env.set_key(GRANT_ENV, &id);
    seat_with_renewer(&id, |renew| {
        retime(tmp.path()); // d: the key is not held yet
        assert_eq!(std::fs::read_dir(leaf(&id)).map_or(0, |d| d.count()), 0);
        install(&id, secret.as_bytes(), 2).unwrap();
        retime(tmp.path());
        retime(tmp.path()); // c: same deadline
        assert_eq!(audit_lines(&id), 1);
        renew();
        retime(tmp.path());
        assert_eq!(audit_lines(&id), 2);
        std::thread::sleep(Wait::from_secs(3));
        assert!(sandbox_valid(tmp.path()));
    });
}

#[test]
fn each_keyring_holding_the_grant_gets_its_own_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = pinned_env();
    let (root, secret) = (tmp.path(), new_key_secret());
    let id = key_bound_grant(root, &secret);
    env.set_key(GRANT_ENV, &id);
    renew_elsewhere(&id);
    let turn = std::sync::Barrier::new(2);
    // A retimes first; B then must not be taken for done by A's cache.
    let seat = |first: bool| {
        let ok = fresh_keyring() && install(&id, secret.as_bytes(), 2).is_ok();
        if ok && first {
            retime(root);
        }
        turn.wait();
        if ok && !first {
            retime(root);
        }
        std::thread::sleep(Wait::from_secs(3));
        ok.then(|| sandbox_valid(root))
    };
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| seat(true));
        let b = s.spawn(|| seat(false));
        (a.join().unwrap(), b.join().unwrap())
    });
    if let (Some(a), Some(b)) = (a, b) {
        assert!(a && b, "A={a} B={b}");
        assert_eq!(audit_lines(&id), 2);
    }
}

#[test]
fn handle_prints_the_same_with_a_corrupt_cache_or_an_unwritable_leaf() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut env = pinned_env();
    let (root, secret) = (tmp.path(), new_key_secret());
    let id = key_bound_grant(root, &secret);
    test_support::rewrite_grant(&id, |g| g.expires_at = Utc::now() + Duration::hours(5));
    env.set_key(GRANT_ENV, &id);
    in_ring(|| {
        install(&id, secret.as_bytes(), 600).unwrap();
        let ring = crate::grant_keyring::session_keyring_id().unwrap();
        std::fs::create_dir_all(leaf(&id)).unwrap();
        std::fs::write(
            leaf(&id).join(format!("key-retimed-{ring}")),
            b"\xff no date",
        )
        .unwrap();
        for mode in [0o500, 0o700] {
            std::fs::set_permissions(leaf(&id), std::fs::Permissions::from_mode(mode)).unwrap();
            for (client, today) in [("claude", ""), ("agy", "{}\n")] {
                let mut out = Vec::new();
                crate::grant_expiry_notice::handle_at(client, root, &mut out).unwrap();
                assert_eq!(String::from_utf8(out).unwrap(), today, "mode {mode:o}");
            }
        }
        assert_eq!(audit_lines(&id), 1, "the writable pass extended once");
    });
}
