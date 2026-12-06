//! Gate-level stand-in for the launcher regression: a post-verdict publication
//! whose retry fetch stalls on the hub. The fixture stalls with `sh`.
// trace:BUG-2824 | ai:claude
#![cfg(unix)]

use super::*;
use std::time::{Duration, Instant};

#[test]
fn bug_2824_stalled_publication_retry_leaves_the_store_write_lock_free() {
    if !tests::available() {
        return;
    }
    let f = tests::Fixture::new_with_forge(false);
    let (a, b) = (f.a.join(".aida-store"), f.b.join(".aida-store"));
    let home = f.temp.path().join("home-2824");
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("AIDA_CONTAINED", None),
        ("AIDA_SESSION_ID", None),
    ]);
    // A publishes first, so B's first push loses the race and B retries.
    persist(&a, &[("note-a.txt".to_string(), b"a".to_vec())], true).unwrap();
    let hub_tip = head(&a).unwrap();
    // Keep the transport busy beyond the publication's own fetch deadline.
    // The marker covers execution of the real retry fetch after rejection.
    let started = b.join(".git/bug-2824-fetch-started");
    std::fs::write(
        b.join(".git/bug-2824-upload-pack"),
        "touch .git/bug-2824-fetch-started || exit 1\nexec sleep 90\n",
    )
    .unwrap();
    git(
        &b,
        &[
            "config",
            "remote.origin.uploadpack",
            "sh .git/bug-2824-upload-pack",
        ],
    )
    .unwrap();
    let store = b.clone();
    let publication = std::thread::spawn(move || {
        // Production waits a minute. Six seconds stalls for four before git is
        // stopped, which is long enough for the contender below.
        aida_core::git_ops::set_locked_remote_test_deadline(Some(Duration::from_secs(6)));
        persist(&store, &[("note-b.txt".to_string(), b"b".to_vec())], true)
    });
    let wait = |budget: Duration, what: &str, done: &dyn Fn() -> bool| {
        let end = Instant::now() + budget;
        while !done() {
            assert!(Instant::now() < end, "watchdog: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    wait(
        Duration::from_secs(20),
        "the retry fetch never reached the hub",
        &|| started.exists() || publication.is_finished(),
    );
    assert!(
        started.exists(),
        "publication returned before starting the retry fetch"
    );
    // An independent writer acquires the lock while the fetch is stalled.
    let (tx, rx) = std::sync::mpsc::channel();
    let contender = b.clone();
    std::thread::spawn(move || {
        let got = aida_core::db::with_store_write_lock(&contender, || Ok(()));
        let _ = tx.send(got.is_ok());
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(10)),
        Ok(true),
        "the stalled publication fetch held the store write lock"
    );
    assert!(!publication.is_finished(), "the fetch was not stalled");
    wait(
        Duration::from_secs(20),
        "the publication never returned after the retry fetch stalled",
        &|| publication.is_finished(),
    );
    let error = publication.join().unwrap().unwrap_err();
    let diagnostic = format!("{error:#}");
    assert!(
        diagnostic.contains("git fetch") && diagnostic.contains("timed out"),
        "{diagnostic}"
    );
    let local_tip = head(&b).unwrap();
    assert_eq!(
        blob(&b, &local_tip, "note-b.txt").unwrap().as_deref(),
        Some(b"b".as_slice())
    );
    assert!(blob(&b, &local_tip, "note-a.txt").unwrap().is_none());
    let hub = f.temp.path().join("store.git");
    assert_eq!(head(&hub).unwrap(), hub_tip);
}

#[test]
fn bug_2824_publication_retry_refuses_a_changed_store_branch() {
    if !tests::available() {
        return;
    }
    let f = tests::Fixture::new_with_forge(false);
    let (a, b) = (f.a.join(".aida-store"), f.b.join(".aida-store"));
    let home = f.temp.path().join("home-2824");
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("AIDA_CONTAINED", None),
        ("AIDA_SESSION_ID", None),
    ]);
    persist_checked(&a, &[("note-a.txt".into(), b"a".to_vec())], true, None).unwrap();
    git(
        &b,
        &[
            "config",
            "remote.origin.uploadpack",
            "git branch other && git symbolic-ref HEAD refs/heads/other && exec git-upload-pack",
        ],
    )
    .unwrap();
    let error =
        persist_checked(&b, &[("note-b.txt".into(), b"b".to_vec())], true, None).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("store branch changed during review publication"),
        "{error:#}"
    );
    assert_eq!(
        head(&b).unwrap(),
        text(git(&b, &["rev-parse", "aida-store"]).unwrap()).unwrap()
    );
    let hub = f.temp.path().join("store.git");
    assert_eq!(head(&hub).unwrap(), head(&a).unwrap());
}
