//! C1 fixtures for the mail-source lifecycle (C SKETCH v1 section 6).
//! trace:STORY-1843 | ai:claude

use super::retire::{
    complete_retirement, retire_source, retire_source_claimed, CopyFault, JournalEntry, Manifest,
    Phase, Point, RefusalReason, RetireOptions, RetireOutcome, COPY_FAULT, CRASH_AT, HOOK_AT,
};
use super::*;
use crate::mailbox::{
    local_mailbox_dir, write_local_message, Intent, Message, Recipient, SenderSource,
};
use crate::process_probe::fixture::FakeProc;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

pub(super) fn repo() -> TempDir {
    super::activation::FRESH_SCAN.with(|f| f.set(true));
    let dir = tempfile::tempdir().unwrap();
    let out = crate::test_git::git_command()
        .args(["init", "-q"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    dir
}

pub(super) fn message(id: &str) -> Message {
    Message {
        subject: None,
        id: id.to_string(),
        thread_id: id.to_string(),
        from: "alice".into(),
        to: Recipient::Agent("bob".into()),
        timestamp: 1,
        in_reply_to: None,
        body: format!("body-{id}"),
        urgent: false,
        intent: Intent::Fyi,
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

pub(super) fn mailbox(root: &Path) -> PathBuf {
    local_mailbox_dir(root)
}

pub(super) fn ensure_mailbox(root: &Path) {
    std::fs::create_dir_all(mailbox(root)).unwrap();
}

pub(super) fn source(root: &Path) -> Source {
    ensure_mailbox(root);
    resolve_source(root)
        .unwrap()
        .expect("a git checkout has an anchor")
}

pub(super) fn record(root: &Path) -> SourceRecord {
    let source = source(root);
    let held = lock(&source.anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
    load_or_create(&source, &held).unwrap()
}

pub(super) fn edit_record(root: &Path, f: impl FnOnce(&mut SourceRecord)) {
    let source = source(root);
    let held = lock(&source.anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
    let mut record = load_or_create(&source, &held).unwrap();
    f(&mut record);
    store_record(&source.anchor, &record, &held).unwrap();
}

/// Name this test process's source build, as each binary does at startup.
pub(super) fn test_source_build() -> String {
    set_source_build("0.0.0", "test", false);
    source_build().expect("named").to_string()
}

pub(super) fn activate(root: &Path) {
    super::activation::FRESH_SCAN.with(|f| f.set(true));
    super::message_state_tests::preserve_canonical(root);
    let anchor = source(root).anchor;
    write_json(
        &anchor.join(ACTIVATION_FILE),
        &Activation {
            schema: SCHEMA,
            all_writer_hosts_admitting: true,
            recorded_at: "2026-10-26T00:00:00Z".into(),
            source_build: Some(test_source_build()),
        },
    )
    .unwrap();
}

/// Messages plus a watermark and a receipt, as a real mailbox holds them.
pub(super) fn seed_mail(root: &Path) {
    write_local_message(root, &message("m1")).unwrap();
    write_local_message(root, &message("m2")).unwrap();
    let read = mailbox(root).join(".read");
    std::fs::create_dir_all(&read).unwrap();
    std::fs::write(read.join("bob.txt"), "1").unwrap();
    let receipts = mailbox(root).join(".read-receipts/bob");
    std::fs::create_dir_all(&receipts).unwrap();
    std::fs::write(receipts.join("m1.txt"), "2").unwrap();
    if source(root).anchor.join(ACTIVATION_FILE).exists() {
        super::message_state_tests::preserve_canonical(root);
    }
}

pub(super) const SEEDED: [&str; 4] = [
    ".read-receipts/bob/m1.txt",
    ".read/bob.txt",
    "m1.json",
    "m2.json",
];

/// Relative paths of every file under `dir`, sorted.
pub(super) fn files_under(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for item in read {
            let path = item.unwrap().path();
            // The creation nonce is not mail.
            if dir == root && path.file_name() == Some(SOURCE_ID_FILE.as_ref()) {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

pub(super) fn opts() -> RetireOptions {
    RetireOptions {
        quiesce_timeout: Duration::from_millis(500),
        ..RetireOptions::default()
    }
}

pub(super) fn retired(outcome: RetireOutcome) -> (super::retire::RetirementTicket, PathBuf) {
    match outcome {
        RetireOutcome::Retired {
            ticket,
            retained_dir,
            ..
        } => (ticket, retained_dir),
        other => panic!("expected Retired, got {other:?}"),
    }
}

pub(super) fn refusal(outcome: RetireOutcome) -> (RefusalReason, Option<PathBuf>) {
    match outcome {
        RetireOutcome::Refused {
            reason,
            retained_dir,
        } => (reason, retained_dir),
        other => panic!("expected Refused, got {other:?}"),
    }
}

fn journal(ticket: &super::retire::RetirementTicket) -> JournalEntry {
    read_json(
        &ticket
            .anchor
            .join(JOURNAL_DIR)
            .join(format!("{}.json", ticket.op_id)),
    )
    .unwrap()
    .unwrap()
}

/// A finished operation's journal entry is deleted, and its key is no longer
/// indexed as pending (F6).
fn assert_pruned(ticket: &super::retire::RetirementTicket) {
    let path = ticket
        .anchor
        .join(JOURNAL_DIR)
        .join(format!("{}.json", ticket.op_id));
    assert!(
        !path.exists(),
        "finished journal {} is pruned",
        path.display()
    );
    let pending = ticket.anchor.join("pending");
    let indexed: Vec<String> = std::fs::read_dir(&pending)
        .map(|d| {
            d.flatten()
                .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        indexed.iter().all(|i| !i.contains(&ticket.op_id)),
        "{indexed:?}"
    );
}

/// Retire and keep the retirement claim, as a caller about to destroy the
/// checkout does: while it is held, admission cannot reopen the source.
fn retire_held(
    root: &Path,
    opts: &RetireOptions,
) -> (RetireOutcome, Option<super::retire::RetirementClaim>) {
    retire_source_claimed(root, opts).unwrap()
}

pub(super) fn assert_retiring(root: &Path) {
    match admit_local_write(root) {
        Err(LifecycleError::SourceRetiring { .. }) => {}
        other => panic!("expected SourceRetiring, got {other:?}"),
    }
}

pub(super) fn assert_open(root: &Path) {
    let permit = admit_local_write(root).unwrap().expect("admitted");
    permit.complete().unwrap();
    assert_eq!(record(root).state, SourceState::Open);
}

// ── Admission ───────────────────────────────────────────────────────────────

#[test]
fn local_write_is_admitted_and_releases_its_permit() {
    let dir = repo();
    let ((), classes) =
        observe_lock_classes(|| write_local_message(dir.path(), &message("m1")).unwrap());
    // Git resolves the anchor before any lock, then two short leaf holds
    // (admit, complete); nothing is entered under either.
    assert_eq!(classes, vec!["git", "lifecycle", "lifecycle"]);
    // The resolved anchor is cached for the process: no Git on later writes.
    let ((), classes) =
        observe_lock_classes(|| write_local_message(dir.path(), &message("m2")).unwrap());
    assert_eq!(classes, vec!["lifecycle", "lifecycle"]);
    assert!(mailbox(dir.path()).join("m1.json").is_file());
    let record = record(dir.path());
    assert_eq!(record.state, SourceState::Open);
    assert!(record.permits.is_empty());
    assert!(record.generation >= 1);
}

#[test]
fn a_live_permit_carries_the_writer_identity_and_generation() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let record = record(dir.path());
    assert_eq!(record.permits.len(), 1);
    assert_eq!(record.permits[0].kind, PermitKind::Local);
    assert_eq!(record.permits[0].generation, record.generation);
    assert_eq!(
        record.permits[0].holder.as_ref().map(|h| h.pid),
        Some(std::process::id())
    );
    drop(permit);
    assert!(super::tests::record(dir.path()).permits.is_empty());
}

#[test]
fn a_checkout_outside_git_writes_without_an_anchor() {
    let dir = tempfile::tempdir().unwrap();
    write_local_message(dir.path(), &message("m1")).unwrap();
    assert!(mailbox(dir.path()).join("m1.json").is_file());
    assert!(resolve_source(dir.path()).unwrap().is_none());
}

#[test]
fn the_anchor_lives_in_the_common_git_dir_and_is_private() {
    let dir = repo();
    let source = source(dir.path());
    let common = std::fs::canonicalize(dir.path().join(".git")).unwrap();
    assert_eq!(source.anchor, common.join("aida/mail-lifecycle"));
    assert_eq!(source.admin, "");
    for sub in ["", SOURCES_DIR, RETAINED_DIR, JOURNAL_DIR] {
        let mode = std::fs::metadata(source.anchor.join(sub))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{sub}");
    }
}

#[test]
fn a_group_writable_common_git_dir_keeps_local_mail_working() {
    // Under umask 002 Git makes the repository's dirs 0775. That mode is the
    // repository's, not the anchor's: mail is admitted and the anchor AIDA
    // creates is still private.
    let dir = repo();
    for path in [dir.path().to_path_buf(), dir.path().join(".git")] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o775)).unwrap();
    }
    write_local_message(dir.path(), &message("m1")).unwrap();
    assert!(mailbox(dir.path()).join("m1.json").is_file());
    let source = source(dir.path());
    for sub in ["", SOURCES_DIR] {
        let mode = std::fs::metadata(source.anchor.join(sub))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{sub}");
    }
    let record_mode = std::fs::metadata(record_path(&source.anchor, &source.key))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(record_mode & 0o777, 0o600);
    assert!(matches!(
        cover_local_write(dir.path()).unwrap(),
        AdmissionCoverage::Admitted(_)
    ));
}

#[test]
fn an_unusable_anchor_delivers_uncovered_and_retirement_refuses() {
    let dir = repo();
    write_local_message(dir.path(), &message("m1")).unwrap();
    let source = source(dir.path());
    let path = record_path(&source.anchor, &source.key);

    // A damaged record: delivery is unchanged, coverage stays unestablished.
    std::fs::write(&path, "not json").unwrap();
    write_local_message(dir.path(), &message("m2")).unwrap();
    assert!(mailbox(dir.path()).join("m2.json").is_file());
    assert!(matches!(
        cover_local_write(dir.path()).unwrap(),
        AdmissionCoverage::Uncovered(Some(_))
    ));
    // Retirement is the side that fails closed.
    assert!(matches!(
        retire_source(dir.path(), &opts()),
        Err(LifecycleError::Corrupt { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"not json");

    // An anchor AIDA can no longer trust: the same.
    std::fs::remove_file(&path).unwrap();
    std::fs::set_permissions(&source.anchor, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_local_message(dir.path(), &message("m3")).unwrap();
    assert!(mailbox(dir.path()).join("m3.json").is_file());
    let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert!(
        matches!(reason, RefusalReason::UnsafeMailbox { .. }),
        "{reason:?}"
    );
    std::fs::set_permissions(&source.anchor, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_linked_worktree_is_its_own_source_under_the_shared_anchor() {
    let dir = repo();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let wt = dir.path().join("wt");
    git(&["worktree", "add", "-q", wt.to_str().unwrap()]);
    let main = source(dir.path());
    let linked = source(&wt);
    assert_eq!(main.anchor, linked.anchor);
    assert_eq!(linked.admin, "wt");
    assert_ne!(main.key, linked.key);
}

#[test]
fn unsafe_record_files_are_refused() {
    let dir = repo();
    write_local_message(dir.path(), &message("m1")).unwrap();
    let source = source(dir.path());
    let path = record_path(&source.anchor, &source.key);
    let real = source.anchor.join("elsewhere.json");
    std::fs::rename(&path, &real).unwrap();

    std::os::unix::fs::symlink(&real, &path).unwrap();
    assert!(matches!(
        admit_local_write(dir.path()),
        Err(LifecycleError::Unsafe { .. })
    ));
    std::fs::remove_file(&path).unwrap();

    std::fs::hard_link(&real, &path).unwrap();
    assert!(matches!(
        admit_local_write(dir.path()),
        Err(LifecycleError::Unsafe { .. })
    ));
    std::fs::remove_file(&path).unwrap();

    let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        admit_local_write(dir.path()),
        Err(LifecycleError::Unsafe { .. })
    ));
}

#[test]
fn a_symlinked_lock_file_is_refused() {
    let dir = repo();
    let source = source(dir.path());
    std::os::unix::fs::symlink("/dev/null", source.anchor.join(LOCK_FILE)).unwrap();
    assert!(matches!(
        lock(&source.anchor, LIFECYCLE_LOCK_TIMEOUT),
        Err(LifecycleError::Unsafe { .. })
    ));
}

// ── Lock discipline ─────────────────────────────────────────────────────────

#[test]
fn the_lifecycle_lock_is_a_bounded_try() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder_anchor = anchor.clone();
    let holder = std::thread::spawn(move || {
        let _held = lock(&holder_anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
        taken_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    taken_rx.recv().unwrap();
    let start = Instant::now();
    assert!(matches!(
        lock(&anchor, Duration::from_millis(150)),
        Err(LifecycleError::LockTimeout { .. })
    ));
    assert!(start.elapsed() < Duration::from_secs(2));
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    drop(lock(&anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap());
}

#[test]
fn the_lifecycle_lock_is_a_leaf_in_both_directions() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let held = lock(&anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
    assert!(lifecycle_lock_held());
    assert!(matches!(
        lock(&anchor, LIFECYCLE_LOCK_TIMEOUT),
        Err(LifecycleError::LockOrder(_))
    ));
    let store = tempfile::tempdir().unwrap();
    let err = crate::db::with_store_write_lock(store.path(), || Ok(())).unwrap_err();
    assert!(err.to_string().contains("lifecycle lock"), "{err}");
    drop(held);
    assert!(!lifecycle_lock_held());

    let inside = crate::db::with_store_write_lock(store.path(), || {
        Ok(matches!(
            lock(&anchor, LIFECYCLE_LOCK_TIMEOUT),
            Err(LifecycleError::LockOrder(_))
        ))
    });
    assert!(
        inside.unwrap(),
        "a Store-held region must not take Lifecycle"
    );
}

#[test]
fn git_and_the_pool_lock_never_start_under_lifecycle() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let root = dir.path().to_path_buf();
    // The assertion is a debug assertion; the class is recorded either way.
    if cfg!(debug_assertions) {
        let held = lock(&anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
        let git = std::panic::catch_unwind(|| crate::git_ops::host_git_command(&root));
        assert!(git.is_err(), "Git built under the Lifecycle lock");
        let pool =
            std::panic::catch_unwind(|| crate::worktree_pool::with_state_lock(&root, |_| Ok(())));
        assert!(
            pool.is_err(),
            "the pool lock taken under the Lifecycle lock"
        );
        drop(held);
    }
    let ((), classes) = observe_lock_classes(|| {
        drop(crate::git_ops::host_git_command(&root));
    });
    assert_eq!(classes, vec!["git"]);
}

// ── Permit rows ─────────────────────────────────────────────────────────────

pub(super) fn dead_identity() -> ProcessIdentity {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let identity = ProbeSource::system().capture(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    identity
}

#[test]
fn admission_reaps_rows_whose_writer_is_proven_dead() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let dead = dead_identity();
    edit_record(dir.path(), |r| {
        r.permits = vec![
            Permit {
                permit_id: "dead".into(),
                kind: PermitKind::Local,
                holder: Some(dead.clone()),
                generation: r.generation,
            },
            Permit {
                permit_id: "unknown".into(),
                kind: PermitKind::Local,
                holder: None,
                generation: r.generation,
            },
        ]
    });
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let ids: Vec<String> = record(dir.path())
        .permits
        .into_iter()
        .map(|p| p.permit_id)
        .collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(ids[0], "unknown");
    permit.complete().unwrap();
    assert_eq!(record(dir.path()).permits.len(), 1);
}

#[test]
fn a_failed_release_keeps_the_row_for_drop_to_retry() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let anchor = source(dir.path()).anchor;
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _held = lock(&anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
        taken_tx.send(()).unwrap();
        // Past complete()'s bounded try, inside Drop's retry.
        std::thread::sleep(LIFECYCLE_LOCK_TIMEOUT + Duration::from_millis(600));
    });
    taken_rx.recv().unwrap();
    assert!(matches!(
        permit.complete(),
        Err(LifecycleError::LockTimeout { .. })
    ));
    holder.join().unwrap();
    assert!(record(dir.path()).permits.is_empty());
}

// ── Retirement ──────────────────────────────────────────────────────────────

#[test]
fn an_empty_source_retires_and_completes_after_removal() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let (outcome, _claim) = retire_held(dir.path(), &opts());
    let (ticket, retained) = retired(outcome);
    assert_retiring(dir.path());
    let manifest: Manifest = read_json(&retained.join("manifest.json")).unwrap().unwrap();
    assert_eq!(manifest.count, 0);

    assert!(matches!(
        complete_retirement(&ticket),
        Err(LifecycleError::NotRemoved { .. })
    ));
    std::fs::remove_dir_all(dir.path().join(".aida")).unwrap();
    let key = journal(&ticket).key;
    complete_retirement(&ticket).unwrap();
    assert_pruned(&ticket);
    assert!(!record_path(&ticket.anchor, &key).exists());
}

#[test]
fn an_absent_mailbox_is_created_so_it_can_be_fenced() {
    let dir = repo();
    let (outcome, _claim) = retire_held(dir.path(), &opts());
    retired(outcome);
    assert!(mailbox(dir.path()).is_dir());
    assert_retiring(dir.path());
}

#[test]
fn an_unpreserved_source_refuses_and_reopens() {
    let dir = repo();
    seed_mail(dir.path());
    let (reason, retained) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert!(matches!(reason, RefusalReason::MessageState { .. }));
    assert!(retained.is_some());
    assert_eq!(files_under(&mailbox(dir.path())), SEEDED);
    assert_open(dir.path());
}

#[test]
fn receipt_bytes_without_messages_can_be_preserved_without_activation() {
    let dir = repo();
    ensure_mailbox(dir.path());
    std::fs::create_dir_all(mailbox(dir.path()).join(".read")).unwrap();
    std::fs::write(mailbox(dir.path()).join(".read/x.txt"), "").unwrap();
    let (_, retained) = retired(retire_source(dir.path(), &opts()).unwrap());
    assert!(retained.join("data/.read/x.txt").exists());
}

#[test]
fn an_activated_source_preserves_mail_receipts_and_watermarks() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let before = record(dir.path()).generation;
    let (ticket, retained) = retired(retire_source(dir.path(), &opts()).unwrap());
    assert_eq!(files_under(&mailbox(dir.path())), Vec::<String>::new());
    assert_eq!(files_under(&retained.join("data")), SEEDED);
    let manifest: Manifest = read_json(&retained.join("manifest.json")).unwrap().unwrap();
    assert_eq!(manifest.count, SEEDED.len());
    assert_eq!(manifest.generation, before);
    assert_eq!(manifest.original_path, mailbox(dir.path()));
    let m1 = manifest
        .files
        .iter()
        .find(|f| f.path == Path::new("m1.json"))
        .unwrap();
    let bytes = std::fs::read(retained.join("data/m1.json")).unwrap();
    assert_eq!(m1.sha256, hex(&Sha256::digest(&bytes)));
    assert_eq!(journal(&ticket).phase, Phase::Committed);
    assert!(matches!(
        record(dir.path()).state,
        SourceState::Retired { .. }
    ));
}

#[test]
fn a_cross_device_copy_preserves_and_verifies() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let opts = RetireOptions {
        force_copy: true,
        ..opts()
    };
    let (_, retained) = retired(retire_source(dir.path(), &opts).unwrap());
    assert_eq!(files_under(&retained.join("data")), SEEDED);
    assert_eq!(files_under(&mailbox(dir.path())), Vec::<String>::new());
}

#[test]
fn a_cross_device_manifest_mismatch_refuses_and_keeps_the_source() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    COPY_FAULT.with(|f| f.set(Some(CopyFault::Corrupt)));
    let opts = RetireOptions {
        force_copy: true,
        ..opts()
    };
    let outcome = retire_source(dir.path(), &opts);
    COPY_FAULT.with(|f| f.set(None));
    let (reason, _) = refusal(outcome.unwrap());
    assert!(
        matches!(reason, RefusalReason::ManifestMismatch { .. }),
        "{reason:?}"
    );
    assert_eq!(files_under(&mailbox(dir.path())), SEEDED);
    assert_open(dir.path());
}

#[test]
fn a_full_disk_refuses_and_keeps_the_source() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    COPY_FAULT.with(|f| f.set(Some(CopyFault::DiskFull)));
    let opts = RetireOptions {
        force_copy: true,
        ..opts()
    };
    let outcome = retire_source(dir.path(), &opts);
    COPY_FAULT.with(|f| f.set(None));
    let (reason, _) = refusal(outcome.unwrap());
    assert!(
        matches!(reason, RefusalReason::PreserveFailed { .. }),
        "{reason:?}"
    );
    assert_eq!(files_under(&mailbox(dir.path())), SEEDED);
    assert_open(dir.path());
}

#[test]
fn a_symlink_in_the_mailbox_refuses_preservation() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    std::os::unix::fs::symlink("/etc/hostname", mailbox(dir.path()).join("zz.json")).unwrap();
    let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert!(
        matches!(reason, RefusalReason::PreserveFailed { .. }),
        "{reason:?}"
    );
    let mut expected: Vec<String> = SEEDED.iter().map(|s| s.to_string()).collect();
    expected.push("zz.json".into());
    assert_eq!(files_under(&mailbox(dir.path())), expected);
    assert_open(dir.path());
}

// ── Writers around the fence ────────────────────────────────────────────────

#[test]
fn a_writer_admitted_before_the_fence_finishes_and_is_captured() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let root = dir.path().to_path_buf();
    let retirer = std::thread::spawn(move || {
        super::activation::FRESH_SCAN.with(|f| f.set(true));
        let opts = RetireOptions {
            quiesce_timeout: Duration::from_secs(20),
            ..RetireOptions::default()
        };
        retire_source(&root, &opts)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(record(dir.path()).state, SourceState::Fenced { .. }) {
        assert!(Instant::now() < deadline, "the retirer never fenced");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The admitted writer finishes its write after the fence...
    std::fs::write(
        mailbox(dir.path()).join("m3.json"),
        serde_json::to_vec(&message("m3")).unwrap(),
    )
    .unwrap();
    super::message_state_tests::preserve_canonical(dir.path());
    permit.complete().unwrap();
    // ...and the barrier waited for it, so the write is preserved.
    let (_, retained) = retired(retirer.join().unwrap().unwrap());
    assert!(retained.join("data/m3.json").is_file());
    assert_eq!(files_under(&mailbox(dir.path())), Vec::<String>::new());
}

#[test]
fn a_writer_after_the_fence_is_refused() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let root = dir.path().to_path_buf();
    let refused = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = refused.clone();
    HOOK_AT.with(|h| {
        *h.borrow_mut() = Some((
            Point::AfterFence,
            Box::new(move || {
                let err = write_local_message(&root, &message("late")).unwrap_err();
                let inner = err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<LifecycleError>());
                seen.set(matches!(inner, Some(LifecycleError::SourceRetiring { .. })));
            }),
        ))
    });
    let outcome = retire_source(dir.path(), &opts()).unwrap();
    assert!(refused.get(), "the post-fence write was not refused");
    let (_, retained) = retired(outcome);
    assert!(!mailbox(dir.path()).join("late.json").exists());
    assert_eq!(files_under(&retained.join("data")), Vec::<String>::new());
}

#[test]
fn a_non_admitting_late_writer_is_caught_and_everything_is_kept() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let late = mailbox(dir.path()).join("late.json");
    let late_path = late.clone();
    HOOK_AT.with(|h| {
        *h.borrow_mut() = Some((
            Point::BeforeFinalCheck,
            Box::new(move || std::fs::write(&late_path, "{}").unwrap()),
        ))
    });
    let (reason, retained) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert_eq!(
        reason,
        RefusalReason::LateWriter {
            entries: vec!["late.json".into()]
        }
    );
    // The tree keeps the late write and gets the preserved bytes back; the
    // retained copy is kept too.
    let mut expected: Vec<String> = SEEDED.iter().map(|s| s.to_string()).collect();
    expected.push("late.json".into());
    expected.sort();
    assert_eq!(files_under(&mailbox(dir.path())), expected);
    let retained = retained.expect("the retained copy is kept");
    assert_eq!(files_under(&retained.join("data")), SEEDED);
    assert_open(dir.path());
}

#[test]
fn a_write_into_a_listed_subdirectory_during_preserve_refuses_and_reopens() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    // `.read` is listed and moved first; a writer that takes no permit adds
    // to it before it is removed.
    let extra = mailbox(dir.path()).join(".read/alice.txt");
    let extra_path = extra.clone();
    HOOK_AT.with(|h| {
        *h.borrow_mut() = Some((
            Point::MidPreserve,
            Box::new(move || std::fs::write(&extra_path, "3").unwrap()),
        ))
    });
    let (reason, retained) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert!(
        matches!(reason, RefusalReason::StateChanged { .. }),
        "{reason:?}"
    );
    assert!(retained.is_some());
    let mut expected: Vec<String> = SEEDED.iter().map(|s| s.to_string()).collect();
    expected.push(".read/alice.txt".into());
    expected.sort();
    assert_eq!(files_under(&mailbox(dir.path())), expected);
    assert_open(dir.path());
}

#[test]
fn a_permit_with_unknown_liveness_refuses() {
    let dir = repo();
    ensure_mailbox(dir.path());
    for holder in [
        None,
        Some(ProcessIdentity {
            pid: 1,
            start: "not-a-linux-identity".into(),
        }),
    ] {
        edit_record(dir.path(), |r| {
            r.permits = vec![Permit {
                permit_id: "p".into(),
                kind: PermitKind::Local,
                holder: holder.clone(),
                generation: r.generation,
            }]
        });
        let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
        assert!(
            matches!(reason, RefusalReason::UnknownWriterLiveness { .. }),
            "{reason:?}"
        );
        assert_eq!(record(dir.path()).state, SourceState::Open);
    }
}

#[test]
fn a_permit_whose_writer_is_proven_dead_is_reaped() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let procfs = tempfile::tempdir().unwrap();
    let _fake = FakeProc::new(procfs.path(), "boot-a");
    edit_record(dir.path(), |r| {
        r.permits = vec![Permit {
            permit_id: "p".into(),
            kind: PermitKind::Local,
            holder: Some(ProcessIdentity {
                pid: 4242,
                start: "linux:boot-a:7".into(),
            }),
            generation: r.generation,
        }]
    });
    let opts = RetireOptions {
        probe: ProbeSource::at(procfs.path()),
        ..opts()
    };
    retired(retire_source(dir.path(), &opts).unwrap());
    assert!(record(dir.path()).permits.is_empty());
}

#[test]
fn a_live_writer_past_the_bounded_wait_refuses() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let opts = RetireOptions {
        quiesce_timeout: Duration::from_millis(100),
        ..opts()
    };
    let (reason, _) = refusal(retire_source(dir.path(), &opts).unwrap());
    assert_eq!(reason, RefusalReason::LiveWriters { permits: 1 });
    permit.complete().unwrap();
    assert_open(dir.path());
}

#[test]
fn a_busy_lock_refuses_retirement_instead_of_blocking() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _held = lock(&anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
        taken_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    taken_rx.recv().unwrap();
    let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert_eq!(reason, RefusalReason::LockBusy);
    release_tx.send(()).unwrap();
    holder.join().unwrap();
}

// ── Crash replay ────────────────────────────────────────────────────────────

fn crash_then_replay(at: Point) {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    CRASH_AT.with(|c| c.set(Some(at)));
    let crashed = retire_source(dir.path(), &opts());
    CRASH_AT.with(|c| c.set(None));
    assert!(
        matches!(crashed, Err(LifecycleError::InjectedCrash(_))),
        "{at:?}: {crashed:?}"
    );
    // Whatever survived the crash, no new admission gets in once the fence
    // is durable, and the next call replays forward to the same retirement.
    if at != Point::Journal(Phase::Fenced) {
        assert_retiring(dir.path());
    }
    let (outcome, _claim) = retire_held(dir.path(), &opts());
    let (ticket, retained) = retired(outcome);
    assert_eq!(files_under(&retained.join("data")), SEEDED, "{at:?}");
    assert_eq!(files_under(&mailbox(dir.path())), Vec::<String>::new());
    assert_eq!(journal(&ticket).phase, Phase::Committed);
    let entries = std::fs::read_dir(ticket.anchor.join(JOURNAL_DIR))
        .unwrap()
        .count();
    assert_eq!(
        entries, 1,
        "{at:?}: replay must not start a second operation"
    );
    assert_retiring(dir.path());
}

#[test]
fn a_crash_after_each_journal_phase_replays_forward() {
    for phase in [
        Phase::Fenced,
        Phase::Quiesced,
        Phase::Preserved,
        Phase::Committed,
    ] {
        crash_then_replay(Point::Journal(phase));
    }
}

#[test]
fn a_crash_after_the_fence_or_mid_preserve_replays_forward() {
    crash_then_replay(Point::AfterFence);
    crash_then_replay(Point::MidPreserve);
    crash_then_replay(Point::BeforeFinalCheck);
}

#[test]
fn a_crash_after_removed_finishes_on_the_next_completion() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let (ticket, _) = retired(retire_source(dir.path(), &opts()).unwrap());
    let key = journal(&ticket).key;
    std::fs::remove_dir_all(dir.path().join(".aida")).unwrap();
    CRASH_AT.with(|c| c.set(Some(Point::Journal(Phase::Removed))));
    let crashed = complete_retirement(&ticket);
    CRASH_AT.with(|c| c.set(None));
    assert!(matches!(crashed, Err(LifecycleError::InjectedCrash(_))));
    assert_eq!(journal(&ticket).phase, Phase::Removed);
    assert!(record_path(&ticket.anchor, &key).exists());
    complete_retirement(&ticket).unwrap();
    assert_pruned(&ticket);
    assert!(!record_path(&ticket.anchor, &key).exists());
}

#[test]
fn a_crash_after_aborted_reopens_on_the_next_call() {
    let dir = repo();
    seed_mail(dir.path());
    CRASH_AT.with(|c| c.set(Some(Point::Journal(Phase::Aborted))));
    let crashed = retire_source(dir.path(), &opts());
    CRASH_AT.with(|c| c.set(None));
    assert!(matches!(crashed, Err(LifecycleError::InjectedCrash(_))));
    assert_retiring(dir.path());
    let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert!(matches!(reason, RefusalReason::MessageState { .. }));
    assert_eq!(files_under(&mailbox(dir.path())), SEEDED);
    assert_open(dir.path());
}

#[test]
fn a_crash_after_a_late_writer_abort_restores_on_replay() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let late = mailbox(dir.path()).join("late.json");
    HOOK_AT.with(|h| {
        *h.borrow_mut() = Some((
            Point::BeforeFinalCheck,
            Box::new(move || std::fs::write(&late, "{}").unwrap()),
        ))
    });
    CRASH_AT.with(|c| c.set(Some(Point::Journal(Phase::Aborted))));
    let crashed = retire_source(dir.path(), &opts());
    CRASH_AT.with(|c| c.set(None));
    assert!(matches!(crashed, Err(LifecycleError::InjectedCrash(_))));
    // The preserved bytes are out of the tree until the abort is replayed.
    assert_eq!(files_under(&mailbox(dir.path())), vec!["late.json"]);
    // Publish the late message before retrying: replay restores the source,
    // and its next retirement requires canonical preservation too.
    std::fs::write(
        mailbox(dir.path()).join("late.json"),
        serde_json::to_vec(&message("late")).unwrap(),
    )
    .unwrap();
    super::message_state_tests::preserve_canonical(dir.path());
    let (_, retained) = retired(retire_source(dir.path(), &opts()).unwrap());
    let mut expected: Vec<String> = SEEDED.iter().map(|s| s.to_string()).collect();
    expected.push("late.json".into());
    expected.sort();
    assert_eq!(files_under(&retained.join("data")), expected);
}

#[test]
fn generations_are_minted_monotonically_across_a_reused_source() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let first = record(dir.path()).generation;
    let (ticket, _) = retired(retire_source(dir.path(), &opts()).unwrap());
    std::fs::remove_dir_all(dir.path().join(".aida")).unwrap();
    complete_retirement(&ticket).unwrap();
    write_local_message(dir.path(), &message("next")).unwrap();
    let next = record(dir.path());
    assert!(next.generation > first);
    assert_eq!(next.state, SourceState::Open);
}

#[test]
fn the_anchor_cache_follows_a_worktree_re_added_under_another_admin_name() {
    let dir = repo();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let wt = dir.path().join("wt");
    git(&["worktree", "add", "-q", "--detach", wt.to_str().unwrap()]);
    assert_eq!(source(&wt).admin, "wt");
    // The path comes back under another admin name while this process still
    // holds the first resolution.
    git(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
    let other = dir.path().join("other/wt");
    git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    git(&["worktree", "add", "-q", "--detach", wt.to_str().unwrap()]);
    let readded = source(&wt);
    assert_eq!(readded.admin, "wt1");
    // Permits go under the key retirement computes for the new checkout.
    let permit = admit_local_write(&wt).unwrap().unwrap();
    assert_eq!(record(&wt).key, readded.key);
    assert_eq!(record(&wt).permits.len(), 1);
    permit.complete().unwrap();
}

// ── Exclusive retirement ────────────────────────────────────────────────────

#[test]
fn a_second_driver_refuses_while_the_first_holds_the_claim() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let root = dir.path().to_path_buf();
    let second = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = second.clone();
    // A is preserved and about to run its final check when B starts on the
    // same source.
    HOOK_AT.with(|h| {
        *h.borrow_mut() = Some((
            Point::BeforeFinalCheck,
            Box::new(move || {
                let b = std::thread::spawn(move || {
                    let opts = RetireOptions {
                        claim_timeout: Duration::from_millis(100),
                        ..opts()
                    };
                    retire_source(&root, &opts).unwrap()
                });
                *seen.borrow_mut() = Some(b.join().unwrap());
            }),
        ))
    });
    let (outcome, claim) = retire_held(dir.path(), &opts());
    let (ticket, retained) = retired(outcome);
    let (reason, kept) = refusal(second.borrow_mut().take().expect("B ran"));
    assert_eq!(reason, RefusalReason::RetiringElsewhere);
    assert_eq!(kept, None);
    // B touched nothing: A's retirement stands and completes.
    assert_eq!(journal(&ticket).phase, Phase::Committed);
    assert_eq!(files_under(&retained.join("data")), SEEDED);
    assert_eq!(files_under(&mailbox(dir.path())), Vec::<String>::new());
    assert_retiring(dir.path());
    // A later driver adopts the committed operation instead of aborting it.
    drop(claim);
    let (again, _) = retired(retire_source(dir.path(), &opts()).unwrap());
    assert_eq!(again, ticket);
    assert_eq!(journal(&ticket).phase, Phase::Committed);
    std::fs::remove_dir_all(dir.path().join(".aida")).unwrap();
    complete_retirement(&ticket).unwrap();
    assert_pruned(&ticket);
}

#[test]
fn abort_never_undoes_a_committed_operation() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let (ticket, retained) = retired(retire_source(dir.path(), &opts()).unwrap());
    // A driver still holding the operation at Preserved fails its check.
    let mut stale = journal(&ticket);
    stale.phase = Phase::Preserved;
    let err = super::retire::abort(
        stale,
        RefusalReason::StateChanged {
            detail: "the source is no longer fenced by this operation".into(),
        },
    )
    .unwrap_err();
    assert!(matches!(err, LifecycleError::Corrupt { .. }), "{err:?}");
    assert_eq!(journal(&ticket).phase, Phase::Committed);
    assert!(matches!(
        record(dir.path()).state,
        SourceState::Retired { .. }
    ));
    assert_eq!(files_under(&mailbox(dir.path())), Vec::<String>::new());
    assert_eq!(files_under(&retained.join("data")), SEEDED);
}

// ── Staging files left by a crashed copy ────────────────────────────────────

fn only_journal(root: &Path) -> JournalEntry {
    let dir = source(root).anchor.join(JOURNAL_DIR);
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    read_json(&entries.pop().unwrap()).unwrap().unwrap()
}

fn retained_data(entry: &JournalEntry) -> PathBuf {
    entry
        .anchor
        .join(RETAINED_DIR)
        .join(&entry.key)
        .join(entry.generation.to_string())
        .join("data")
}

fn copy_crash(root: &Path) -> PathBuf {
    let force = RetireOptions {
        force_copy: true,
        ..opts()
    };
    COPY_FAULT.with(|f| f.set(Some(CopyFault::Crash)));
    let crashed = retire_source(root, &force);
    COPY_FAULT.with(|f| f.set(None));
    assert!(
        matches!(crashed, Err(LifecycleError::InjectedCrash(_))),
        "{crashed:?}"
    );
    let data = retained_data(&only_journal(root));
    let staged: Vec<String> = files_under(&data)
        .into_iter()
        .filter(|f| f.contains(".copy."))
        .collect();
    assert_eq!(
        staged.len(),
        1,
        "the crash left its staging file: {staged:?}"
    );
    data
}

#[test]
fn a_crash_mid_copy_leaves_no_staging_file_in_the_retained_copy() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    copy_crash(dir.path());
    let force = RetireOptions {
        force_copy: true,
        ..opts()
    };
    let (_, retained) = retired(retire_source(dir.path(), &force).unwrap());
    assert_eq!(files_under(&retained.join("data")), SEEDED);
    let manifest: Manifest = read_json(&retained.join("manifest.json")).unwrap().unwrap();
    assert_eq!(manifest.count, SEEDED.len());
}

#[test]
fn a_staging_file_is_never_restored_into_the_mailbox() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let data = copy_crash(dir.path());
    // Another stale copy lands after preservation, with a late writer.
    let late = mailbox(dir.path()).join("late.json");
    let planted = data.join(".m1.json.copy.4242.7");
    let probe = planted.clone();
    HOOK_AT.with(|h| {
        *h.borrow_mut() = Some((
            Point::BeforeFinalCheck,
            Box::new(move || {
                std::fs::write(&late, "{}").unwrap();
                std::fs::write(&planted, "partial").unwrap();
            }),
        ))
    });
    let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
    assert!(
        matches!(reason, RefusalReason::LateWriter { .. }),
        "{reason:?}"
    );
    let mut expected: Vec<String> = SEEDED.iter().map(|s| s.to_string()).collect();
    expected.push("late.json".into());
    expected.sort();
    assert_eq!(files_under(&mailbox(dir.path())), expected);
    assert!(!probe.exists());
    assert_open(dir.path());
}

#[test]
fn a_staging_file_alone_does_not_make_a_source_mail_bearing() {
    let dir = repo();
    ensure_mailbox(dir.path());
    CRASH_AT.with(|c| c.set(Some(Point::Journal(Phase::Quiesced))));
    let crashed = retire_source(dir.path(), &opts());
    CRASH_AT.with(|c| c.set(None));
    assert!(matches!(crashed, Err(LifecycleError::InjectedCrash(_))));
    let data = retained_data(&only_journal(dir.path()));
    for dir in [
        data.parent().unwrap().parent().unwrap(),
        data.parent().unwrap(),
        &data,
    ] {
        ensure_dir(dir, true).unwrap();
    }
    std::fs::write(data.join(".m1.json.copy.4242.0"), "partial").unwrap();
    // Not activated: only real bytes would refuse.
    let (_, retained) = retired(retire_source(dir.path(), &opts()).unwrap());
    assert_eq!(files_under(&retained.join("data")), Vec::<String>::new());
}

// ── Journal bound (F6) ──────────────────────────────────────────────────────

fn journal_files(root: &Path) -> usize {
    std::fs::read_dir(source(root).anchor.join(JOURNAL_DIR))
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn finished_operations_leave_no_journal_behind() {
    let dir = repo();
    seed_mail(dir.path());
    // Refused (no canonical preservation) three times: each Aborted entry is pruned.
    for _ in 0..3 {
        let (reason, _) = refusal(retire_source(dir.path(), &opts()).unwrap());
        assert!(matches!(reason, RefusalReason::MessageState { .. }));
    }
    assert_eq!(journal_files(dir.path()), 0, "aborted entries are pruned");
    // Retired then reopened: the Reopened entry is pruned too.
    activate(dir.path());
    let (outcome, claim) = retire_held(dir.path(), &opts());
    let (ticket, _) = retired(outcome);
    assert_eq!(
        journal_files(dir.path()),
        1,
        "a live retirement keeps its entry"
    );
    super::retire::reopen_retirement(&ticket).unwrap();
    drop(claim);
    assert_pruned(&ticket);
    assert_eq!(journal_files(dir.path()), 0);
    assert_eq!(files_under(&mailbox(dir.path())), SEEDED);
}

#[test]
fn a_damaged_journal_of_another_operation_does_not_fail_this_retirement() {
    // F6: the pending index is read per key, so one unreadable entry is not
    // a repo-wide fail-closed.
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let journal_dir = source(dir.path()).anchor.join(JOURNAL_DIR);
    std::fs::write(
        journal_dir.join("00000000-0000-0000-0000-000000000000.json"),
        b"{ not json",
    )
    .unwrap();
    // The one-time migration of an index-less anchor reads every entry and
    // fails closed on a damaged one; an indexed anchor never reads it.
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(source(dir.path()).anchor.join("pending"))
        .unwrap();
    let (outcome, _claim) = retire_held(dir.path(), &opts());
    let (_, retained) = retired(outcome);
    assert_eq!(files_under(&retained.join("data")), SEEDED);
}

#[test]
fn an_anchor_without_an_index_indexes_its_unfinished_journal_once() {
    // An anchor written before the index: crash right after the Fenced
    // journal write, then drop the index as an older build never wrote it.
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    CRASH_AT.with(|c| c.set(Some(Point::Journal(Phase::Fenced))));
    let crashed = retire_source(dir.path(), &opts());
    CRASH_AT.with(|c| c.set(None));
    assert!(matches!(crashed, Err(LifecycleError::InjectedCrash(_))));
    let anchor = source(dir.path()).anchor;
    std::fs::remove_dir_all(anchor.join("pending")).unwrap();
    let interrupted = only_journal(dir.path());

    let (outcome, _claim) = retire_held(dir.path(), &opts());
    let (ticket, _) = retired(outcome);
    assert_eq!(
        ticket.op_id, interrupted.op_id,
        "the migrated index adopts it"
    );
    assert!(anchor.join("pending").is_dir());
}

// ── BUG-011: source identity is per mailbox-directory creation ──────────────

// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn two_creations_on_one_injected_inode_get_distinct_keys() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = dir.path().join(".aida").join("mailbox");
    let mut nonces = Vec::new();
    for _ in 0..2 {
        create_mailbox_dir(&mailbox).unwrap();
        nonces.push(
            read_source_id(&mailbox)
                .unwrap()
                .expect("minted at creation"),
        );
        std::fs::remove_dir_all(&mailbox).unwrap();
    }
    // The same (dev, ino) for both, as when a freed inode is handed back.
    let common = Path::new("/repo/.git");
    let key = |nonce: &str| source_key(common, "wt", 7, 42, Some(nonce));
    assert_ne!(key(&nonces[0]), key(&nonces[1]));
    assert_ne!(key(&nonces[0]), source_key(common, "wt", 7, 42, None));
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn a_legacy_mailbox_without_a_nonce_keeps_its_key() {
    let dir = repo();
    std::fs::create_dir_all(mailbox(dir.path())).unwrap();
    let meta = std::fs::metadata(mailbox(dir.path())).unwrap();
    let resolved = source(dir.path());
    let common = std::fs::canonicalize(dir.path().join(".git")).unwrap();
    let mut h = Sha256::new();
    h.update(common.as_os_str().as_encoded_bytes());
    h.update([0]);
    h.update([0]);
    h.update(format!("{}:{}", meta.dev(), meta.ino()).as_bytes());
    assert_eq!(resolved.key, hex(&h.finalize()), "the pre-nonce key");
    assert!(!mailbox(dir.path()).join(SOURCE_ID_FILE).exists());
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn a_written_mailbox_is_born_with_a_private_nonce_that_is_never_mail() {
    let dir = repo();
    write_local_message(dir.path(), &message("m1")).unwrap();
    let id = mailbox(dir.path()).join(SOURCE_ID_FILE);
    let meta = std::fs::symlink_metadata(&id).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(files_under(&mailbox(dir.path())), ["m1.json"]);
    let listed = crate::mailbox::read_local_messages(dir.path()).unwrap();
    assert_eq!(listed.len(), 1);
    // A second creation attempt keeps the directory and its nonce.
    let before = std::fs::read(&id).unwrap();
    create_mailbox_dir(&mailbox(dir.path())).unwrap();
    assert_eq!(std::fs::read(&id).unwrap(), before);
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn a_malformed_or_unreadable_nonce_fails_closed() {
    let dir = repo();
    write_local_message(dir.path(), &message("m1")).unwrap();
    let id = mailbox(dir.path()).join(SOURCE_ID_FILE);
    std::fs::remove_file(&id).unwrap();
    std::fs::write(&id, "not-a-nonce\n").unwrap();
    assert!(matches!(
        resolve_source(dir.path()),
        Err(LifecycleError::Unsafe { .. })
    ));
    std::fs::remove_file(&id).unwrap();
    std::os::unix::fs::symlink("/dev/null", &id).unwrap();
    assert!(matches!(
        resolve_source(dir.path()),
        Err(LifecycleError::Unsafe { .. })
    ));
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn retirement_leaves_the_nonce_with_its_mailbox() {
    let dir = repo();
    seed_mail(dir.path());
    activate(dir.path());
    let id = mailbox(dir.path()).join(SOURCE_ID_FILE);
    assert!(id.is_file(), "the first write minted it");
    let (outcome, _claim) = retire_held(dir.path(), &opts());
    let (_, retained) = retired(outcome);
    assert_eq!(files_under(&retained.join("data")), SEEDED);
    assert!(!retained.join("data").join(SOURCE_ID_FILE).exists());
    assert!(id.is_file(), "it stays with the generation it names");
}

/// A creator that loses the race keeps the directory already there and
/// leaves no staging behind.
// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn a_creator_that_loses_the_race_keeps_the_existing_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = dir.path().join(".aida").join("mailbox");
    let winner = mailbox.clone();
    BEFORE_PLACE
        .with(|h| *h.borrow_mut() = Some(Box::new(move || std::fs::create_dir(&winner).unwrap())));
    create_mailbox_dir(&mailbox).unwrap();
    assert!(mailbox.is_dir());
    assert!(
        !mailbox.join(SOURCE_ID_FILE).exists(),
        "the winner was kept, not replaced"
    );
    let left: Vec<_> = std::fs::read_dir(dir.path().join(".aida"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["mailbox"], "no staging left behind");
}

/// Without a no-replace rename the nonce era is recorded first, so a
/// resolver in the window before the nonce lands refuses instead of keying
/// the new directory as legacy.
// trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
#[test]
fn without_noreplace_the_window_before_the_nonce_fails_closed() {
    let dir = repo();
    let root = dir.path().to_path_buf();
    let in_window = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = in_window.clone();
    NOREPLACE_UNSUPPORTED.with(|f| f.set(true));
    IN_PLACE_WINDOW.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            *seen.borrow_mut() = Some(resolve_source(&root));
        }))
    });
    let created = create_mailbox_dir(&mailbox(dir.path()));
    NOREPLACE_UNSUPPORTED.with(|f| f.set(false));
    created.unwrap();
    let window = in_window.borrow_mut().take().expect("the window ran");
    assert!(
        matches!(window, Err(LifecycleError::Unsafe { .. })),
        "{window:?}"
    );
    assert!(mailbox(dir.path()).join(SOURCE_ID_FILE).is_file());
    let resolved = resolve_source(dir.path()).unwrap().expect("anchored");
    assert_eq!(resolved.mailbox, mailbox(dir.path()));
}

// ── while_quiet ─────────────────────────────────────────────────────────────
// trace:STORY-4595 | ai:claude

/// Whether another thread finds the Lifecycle lock busy right now.
fn busy_elsewhere(anchor: &Path) -> bool {
    let anchor = anchor.to_path_buf();
    let taken = std::thread::spawn(move || lock(&anchor, Duration::from_millis(50)).map(drop));
    matches!(
        taken.join().unwrap(),
        Err(LifecycleError::LockTimeout { .. })
    )
}

fn quiet_refused<T: std::fmt::Debug>(got: Result<T>) -> String {
    match got {
        Err(LifecycleError::NotQuiet(why)) => why,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn story_4595_delete_while_quiet_runs_under_the_lock_with_only_its_own_row() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let soon = || Instant::now() + Duration::from_millis(200);
    let ran = permit.while_quiet(soon(), || busy_elsewhere(&anchor));
    assert!(ran.unwrap(), "f runs while the lock is held");
    assert!(!busy_elsewhere(&anchor), "and it is released after f");
    // A row of a writer proven dead does not count.
    let dead = dead_identity();
    edit_record(dir.path(), |r| {
        r.permits.push(Permit {
            permit_id: "dead".into(),
            kind: PermitKind::Local,
            holder: Some(dead),
            generation: r.generation,
        })
    });
    assert_eq!(permit.while_quiet(soon(), || 7).unwrap(), 7);
    permit.complete().unwrap();
}

#[test]
fn story_4595_delete_while_quiet_waits_for_a_living_or_unknown_row() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let other = admit_local_write(dir.path()).unwrap().unwrap();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(150);
    let why = quiet_refused(permit.while_quiet(deadline, || panic!("ran beside a writer")));
    assert!(why.contains("1 other writers"), "{why}");
    assert!(start.elapsed() >= Duration::from_millis(150));
    other.complete().unwrap();
    // A row whose writer recorded no process: its life cannot be told.
    edit_record(dir.path(), |r| {
        r.permits.push(Permit {
            permit_id: "unknown".into(),
            kind: PermitKind::Canonical,
            holder: None,
            generation: r.generation,
        })
    });
    let deadline = Instant::now() + Duration::from_millis(100);
    let why = quiet_refused(permit.while_quiet(deadline, || panic!("ran beside a writer")));
    assert!(why.contains("1 other writers"), "{why}");
    edit_record(dir.path(), |r| {
        r.permits.retain(|p| p.permit_id != "unknown")
    });
    // A writer that ends before the deadline is waited for.
    let other = admit_local_write(dir.path()).unwrap().unwrap();
    let ends = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        other.complete().unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let ran = permit.while_quiet(deadline, || ());
    ends.join().unwrap();
    ran.unwrap();
}

#[test]
fn story_4595_delete_while_quiet_refuses_a_source_being_retired() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    edit_record(dir.path(), |r| {
        r.state = SourceState::Fenced {
            op_id: "op".into(),
            reason: "test".into(),
        }
    });
    let why = quiet_refused(permit.while_quiet(deadline, || panic!("ran while fenced")));
    assert!(why.contains("no longer open"), "{why}");
    // Open again, but under a new generation: the permit is of the old one.
    edit_record(dir.path(), |r| {
        r.state = SourceState::Open;
        r.generation += 1;
    });
    quiet_refused(permit.while_quiet(deadline, || panic!("ran in a new generation")));
    // Its own row gone.
    edit_record(dir.path(), |r| r.permits.clear());
    quiet_refused(permit.while_quiet(deadline, || panic!("ran without its row")));
}

#[test]
fn story_4595_delete_while_quiet_counts_a_busy_lock_as_waiting() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let held = anchor.clone();
    let holder = std::thread::spawn(move || {
        let _held = lock(&held, LIFECYCLE_LOCK_TIMEOUT).unwrap();
        taken_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
    });
    taken_rx.recv().unwrap();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(150);
    let refused = permit.while_quiet(deadline, || panic!("ran without the lock"));
    let elapsed = start.elapsed();
    // Released before an assertion can fail, so the holder always ends.
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    assert!(quiet_refused(refused).contains("lock stayed busy"));
    assert!(elapsed < LIFECYCLE_LOCK_TIMEOUT, "{elapsed:?}");
    // Released while waiting: it runs.
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _held = lock(&anchor, LIFECYCLE_LOCK_TIMEOUT).unwrap();
        taken_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    });
    taken_rx.recv().unwrap();
    let ran = permit.while_quiet(Instant::now() + Duration::from_secs(5), || 1);
    holder.join().unwrap();
    assert_eq!(ran.unwrap(), 1);
}

#[test]
fn story_4595_delete_while_quiet_never_runs_after_its_deadline() {
    let dir = repo();
    ensure_mailbox(dir.path());
    let permit = admit_local_write(dir.path()).unwrap().unwrap();
    let expired = permit.while_quiet(Instant::now(), || panic!("ran with only its own row"));
    quiet_refused(expired);
    // A writer that ends after the first look; the test's clock says the
    // deadline is not over until the look after that end, which finds it over.
    let other = std::cell::RefCell::new(admit_local_write(dir.path()).unwrap());
    let end = Instant::now() + Duration::from_secs(60);
    let reads = std::cell::Cell::new(0);
    let clock = || {
        reads.set(reads.get() + 1);
        // The second reading: the first look saw the writer, who ends now.
        if reads.get() == 2 {
            other.take().unwrap().complete().unwrap();
        }
        // The fifth: the look after that end.
        match reads.get() < 5 {
            true => end - Duration::from_secs(1),
            false => end + Duration::from_millis(1),
        }
    };
    let why = quiet_refused(permit.at(end, clock, || panic!("ran after its deadline")));
    assert!(why.contains("0 other writers"), "{why}");
    assert!(other.borrow().is_none(), "the other writer ended");
    assert_eq!(reads.get(), 6, "the clock was read up to the last look");
}
