//! STORY-493: the session-end / drain-end auto-trigger calls
//! `maybe_digest_mailbox_best_effort`, which wraps `digest_mailbox_to_canonical`.
//! The call sites themselves `std::process::exit`, so the behavior under test
//! is the shared helper + its best-effort guarantee. trace:STORY-493 | ai:claude
use super::*;
use aida_core::mailbox::{Message, Recipient, SenderSource};
use tempfile::tempdir;

pub(super) fn msg(id: &str) -> Message {
    Message {
        subject: None,
        id: id.to_string(),
        thread_id: "t1".to_string(),
        from: "codex".to_string(),
        to: Recipient::Broadcast,
        timestamp: 1,
        in_reply_to: None,
        body: format!("body-{id}"),
        urgent: false,
        intent: aida_core::mailbox::Intent::Fyi,
        retracted: false,
        deleted: false,
        archived: false,
        from_source: SenderSource::Explicit,
        from_role: None,
        from_seat: None,
        from_session: None,
        from_vendor: None,
        relayed_from: None,
    }
}

/// A project root with a git-initialized `.aida-store/` worktree, mirroring
/// the on-disk layout the auto-triggers run against. Returns (project_root, store_root).
fn project_with_store() -> (tempfile::TempDir, std::path::PathBuf) {
    let proj = tempdir().unwrap();
    let store_root = proj.path().join(".aida-store");
    std::fs::create_dir_all(&store_root).unwrap();
    aida_core::git_ops::init(&store_root).unwrap();
    aida_core::git_ops::configure_user(&store_root, "Test", "test@localhost").unwrap();
    (proj, store_root)
}

#[test]
fn helper_digests_local_messages_and_commits() {
    let (proj, store_root) = project_with_store();
    mailbox_store::write_message(proj.path(), &msg("a")).unwrap();
    mailbox_store::write_message(proj.path(), &msg("b")).unwrap();

    let n = digest_mailbox_to_canonical(&store_root, proj.path()).unwrap();
    assert_eq!(n, 2, "both local messages digest into the canonical store");
    let canon = mailbox_store::read_canonical_messages(&store_root).unwrap();
    assert_eq!(canon.len(), 2);
    // The digest committed on the orphan store: a commit now exists whose
    // message names the digest (confirms staged + committed, not left dirty).
    let log = std::process::Command::new("git")
        .args(["-C", store_root.to_str().unwrap(), "log", "--oneline"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&log.stdout);
    assert!(
        log.contains("mailbox: digest 2 message(s)"),
        "digest should have committed the mailbox dir; git log was:\n{log}"
    );
}

#[test]
fn helper_is_idempotent_double_fire_is_safe() {
    // Double-firing (session-end then drain-end) must not duplicate or error.
    let (proj, store_root) = project_with_store();
    mailbox_store::write_message(proj.path(), &msg("a")).unwrap();

    assert_eq!(
        digest_mailbox_to_canonical(&store_root, proj.path()).unwrap(),
        1
    );
    assert_eq!(
        digest_mailbox_to_canonical(&store_root, proj.path()).unwrap(),
        0,
        "re-digesting writes nothing new (id-keyed, idempotent)"
    );
    assert_eq!(
        mailbox_store::read_canonical_messages(&store_root)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn best_effort_no_local_mailbox_is_a_clean_noop() {
    // No `.aida/mailbox/` layer at all: must not error.
    // `_proj` is kept bound so the TempDir guard isn't dropped early.
    let (_proj, store_root) = project_with_store();
    // Should not panic / not write anything.
    maybe_digest_mailbox_best_effort(&store_root, "test");
    assert!(mailbox_store::read_canonical_messages(&store_root)
        .unwrap()
        .is_empty());
}

#[test]
fn best_effort_swallows_a_digest_error() {
    // Store path with no parent can't derive a project root; the best-effort
    // wrapper must return quietly rather than panic. (A non-git store dir
    // also exercises the Err arm of the wrapper without aborting.)
    let proj = tempdir().unwrap();
    let store_root = proj.path().join(".aida-store");
    std::fs::create_dir_all(&store_root).unwrap();
    // local message present but the store is NOT a git repo → commit fails;
    // the wrapper must log + continue, not propagate.
    mailbox_store::write_message(proj.path(), &msg("a")).unwrap();
    maybe_digest_mailbox_best_effort(&store_root, "test"); // must not panic
}

// ── STORY-643: auto mailbox sync (publish leg) ────────────────────────

/// The publish leg writes the local layer into canonical WITHOUT committing
/// (the store leg's own commit folds it in) and is idempotent + id-keyed:
// re-running stages nothing new. trace:STORY-643 | ai:claude
#[test]
fn publish_for_sync_stages_canonical_without_committing_and_is_idempotent() {
    // trace:BUG-807 | ai:codex — this test asserts the default autosync path, so it must hold
    // the shared env lock with AIDA_MAILBOX_AUTOSYNC unset while sibling tests
    // mutate that process-global knob.
    let _autosync_env = crate::test_env::EnvVarGuard::unset("AIDA_MAILBOX_AUTOSYNC");
    let (proj, store_root) = project_with_store();
    mailbox_store::write_message(proj.path(), &msg("a")).unwrap();
    mailbox_store::write_message(proj.path(), &msg("b")).unwrap();

    let n = maybe_publish_mailbox_for_sync(&store_root, "test");
    assert_eq!(n, 2, "both local messages publish into the canonical store");
    let canon = mailbox_store::read_canonical_messages(&store_root).unwrap();
    assert_eq!(canon.len(), 2);
    // Publish does NOT commit on its own — the canonical files are left as
    // a pending change for the store leg's commit to pick up.
    assert!(
        aida_core::git_ops::has_changes(&store_root).unwrap(),
        "publish leaves the digested files uncommitted for the store leg"
    );
    // Idempotent: re-running stages nothing new (id-keyed).
    assert_eq!(maybe_publish_mailbox_for_sync(&store_root, "test"), 0);
}

// The opt-out (env or config) disables the publish leg entirely. trace:STORY-643
#[test]
fn publish_for_sync_honors_the_opt_out() {
    // trace:BUG-807 | ai:codex — hold the shared env lock across the whole env/config sequence so
    // the default-path sibling cannot observe this test's temporary opt-out.
    let mut autosync_env = crate::test_env::EnvVarGuard::set("AIDA_MAILBOX_AUTOSYNC", "0");
    let (proj, store_root) = project_with_store();
    mailbox_store::write_message(proj.path(), &msg("a")).unwrap();

    // Env opt-out wins; nothing is published.
    assert!(!mailbox_autosync_enabled(proj.path()));
    assert_eq!(maybe_publish_mailbox_for_sync(&store_root, "test"), 0);
    assert!(mailbox_store::read_canonical_messages(&store_root)
        .unwrap()
        .is_empty());
    autosync_env.reset_unset();

    // Default (no env, no config) is on.
    assert!(mailbox_autosync_enabled(proj.path()));

    // Config opt-out is honored when the env is unset.
    std::fs::create_dir_all(proj.path().join(".aida")).unwrap();
    std::fs::write(
        proj.path().join(".aida").join("config.toml"),
        "[mailbox]\nautosync = false\n",
    )
    .unwrap();
    assert!(!mailbox_autosync_enabled(proj.path()));
    // BUG-3039 changes this: the variable may switch copying off, but `1` no
    // longer switches it on against the file's false (it used to).
    autosync_env.reset("1");
    assert!(!mailbox_autosync_enabled(proj.path()));
}

/// BUG-3039: a main checkout with `autosync = false` and a linked worktree
/// whose own configuration lacks the setting; a local message waits in the
/// worktree. Returns (temp dir, worktree, worktree store).
#[rustfmt::skip]
fn worktree_of_a_main_that_says_false() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let (main, wt, store) = (tmp.path().join("main"), tmp.path().join("wt"), tmp.path().join("wt/.aida-store"));
    let git = |args: &[&str]| assert!(aida_testkit::test_git::git_command().arg("-C").arg(&main).args(args).status().unwrap().success());
    std::fs::create_dir_all(main.join(".aida")).unwrap();
    git(&["init", "-q"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "i"]);
    git(&["worktree", "add", "-q", wt.to_str().unwrap()]);
    std::fs::write(main.join(".aida/config.toml"), "[mailbox]\nautosync = false\n").unwrap();
    std::fs::create_dir_all(wt.join(".aida")).unwrap();
    std::fs::write(wt.join(".aida/config.toml"), "[project]\n").unwrap();
    std::fs::create_dir_all(&store).unwrap();
    aida_core::git_ops::init(&store).unwrap();
    mailbox_store::write_message(&wt, &msg("w")).unwrap();
    (tmp, wt, store)
}

// BUG-3039: from such a worktree, each copying place keeps the mail here: the
// store sync's publish leg (push, pull, db sync), the session-end and
// drain-end digest, and the decision the typed `aida mailbox sync` refuses on;
// `AIDA_MAILBOX_AUTOSYNC=1` does not switch it on. trace:BUG-3039 | ai:claude
#[test]
fn bug_3039_the_main_checkouts_false_holds_in_its_worktrees() {
    let mut env = crate::test_env::EnvVarGuard::unset("AIDA_MAILBOX_AUTOSYNC");
    let (_tmp, wt, store) = worktree_of_a_main_that_says_false();
    assert_eq!(maybe_publish_mailbox_for_sync(&store, "test"), 0);
    maybe_digest_mailbox_best_effort(&store, "session-end");
    assert!(mailbox_store::read_canonical_messages(&store)
        .unwrap()
        .is_empty());
    let typed = mailbox_autosync_opt_out(&wt).unwrap_or_default();
    assert!(typed.contains("autosync = false"), "{typed}");
    env.reset("1");
    assert_eq!(maybe_publish_mailbox_for_sync(&store, "test"), 0);
    assert!(mailbox_autosync_opt_out(&wt).is_some());
}

// Session end and drain end honor the opt-out too; the default still copies.
// trace:TASK-b6b1278890774ef993d2ebc327862470-2197 | ai:claude
#[test]
fn best_effort_digest_honors_the_opt_out() {
    let mut autosync_env = crate::test_env::EnvVarGuard::set("AIDA_MAILBOX_AUTOSYNC", "0");
    let copied = |config: Option<&str>| {
        let (proj, store_root) = project_with_store();
        if let Some(config) = config {
            std::fs::create_dir_all(proj.path().join(".aida")).unwrap();
            std::fs::write(proj.path().join(".aida/config.toml"), config).unwrap();
        }
        mailbox_store::write_message(proj.path(), &msg("a")).unwrap();
        maybe_digest_mailbox_best_effort(&store_root, "test");
        mailbox_store::read_canonical_messages(&store_root)
            .unwrap()
            .len()
    };
    let env_off = copied(None);
    autosync_env.reset_unset();
    let got = [
        env_off,
        copied(Some("[mailbox]\nautosync = false\n")),
        copied(None),
    ];
    assert_eq!(got, [0, 0, 1], "env 0, config false, default on");
}

// trace:STORY-1843 | ai:claude — the digest admits its canonical publication
// before the store lock, takes no Lifecycle lock inside the store-writer
// transaction, and its permit row is gone once the transaction returns.
#[test]
fn digest_admits_before_the_store_lock_and_clears_its_permit() {
    let (proj, store_root) = project_with_store();
    aida_core::git_ops::init(proj.path()).unwrap();
    mailbox_store::write_message(proj.path(), &msg("a")).unwrap();

    let (n, classes) = aida_core::mailbox_lifecycle::observe_lock_classes(|| {
        digest_mailbox_to_canonical(&store_root, proj.path()).unwrap()
    });
    assert_eq!(n, 1);
    assert!(
        classes.contains(&"lifecycle"),
        "the publication was admitted: {classes:?}"
    );
    assert!(
        !classes.contains(&aida_core::mailbox_lifecycle::UNDER_LIFECYCLE),
        "{classes:?}"
    );
    assert_eq!(
        aida_core::mailbox_lifecycle::live_canonical_publications(proj.path()).unwrap(),
        0,
        "the canonical permit row clears after the store lock is released"
    );
}
