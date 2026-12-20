// trace:BUG-2863 | ai:codex
use super::*;
use crate::ownership::store::{Expect, OwnershipStore};
use crate::test_env::AmbientGuard;
use std::cell::RefCell;
use std::fs::{self, File};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(crate) fn fixture() -> (tempfile::TempDir, AmbientGuard, crate::SessionLease) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ambient =
        AmbientGuard::hermetic_with_seat_and(root, "implementer", &[], &[("AIDA_CONTAINED", None)]);
    assert!(crate::test_git::git_command()
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    let lease = toml::from_str(
        r#"id = "review-receipt"
scope = "PR-12"
slug = "review"
owner = "test@example.com"
worktree_path = ""
branch = "pr-12"
started_at = "2026-11-09T00:00:00Z"
hostname = "test"
review_verb = true
pr_head_sha = "h12"
"#,
    )
    .unwrap();
    write_lease(root, &lease);
    set_holder(root, &lease);
    (tmp, ambient, lease)
}

fn write_lease(root: &Path, lease: &crate::SessionLease) {
    let path = crate::lease_path(root, &lease.id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, toml::to_string(lease).unwrap()).unwrap();
}

fn store(root: &Path) -> OwnershipStore {
    OwnershipStore::for_project(root).unwrap().unwrap()
}

fn set_holder(root: &Path, lease: &crate::SessionLease) {
    let (key, phase) = dual::key_for_lease(lease, &|_| None).unwrap();
    let holder = dual::holder_for_lease(lease, &dual::WriterFacts::here(), Utc::now());
    store(root)
        .update(&key, "test", Expect::Any, |_| {
            Some((
                Ownership {
                    key: key.clone(),
                    generation: 0,
                    holder: Some(holder),
                    phase,
                },
                None,
            ))
        })
        .unwrap();
}

pub(crate) fn receipt_count(root: &Path) -> usize {
    store(root)
        .journal()
        .iter()
        .filter(|entry| entry.op == "review_finished")
        .count()
}

fn writer_lock_file(root: &Path) -> File {
    let path = root
        .join(".aida/sessions")
        .join(crate::session::LEASE_WRITE_LOCK);
    File::create(path).unwrap()
}

pub(crate) fn hold_writer(root: &Path) -> File {
    let file = writer_lock_file(root);
    // Waits: a parallel fork can hold a released lock for a moment.
    fs2::FileExt::lock_exclusive(&file).unwrap();
    file
}

fn assert_receipt_with_busy_writer(
    root: &Path,
    lease: &crate::SessionLease,
    wait: Duration,
    expected: ReceiptOutcome,
) {
    let root_owned = root.to_owned();
    let (ready, started) = mpsc::channel();
    let (release, stop) = mpsc::channel();
    let watchdog = Duration::from_secs(10);
    let writer = std::thread::spawn(move || {
        let _lock = hold_writer(&root_owned);
        ready.send(()).unwrap();
        let _ = stop.recv_timeout(watchdog);
    });
    started.recv_timeout(watchdog).expect("lease writer ready");
    let start = Instant::now();
    let outcome = try_receipt(root, lease, wait);
    let elapsed = start.elapsed();
    let lock_probe = fs2::FileExt::try_lock_exclusive(&writer_lock_file(root));
    let _ = release.send(());
    writer.join().unwrap();
    assert!(
        matches!(lock_probe, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "lease writer released the flock before the receipt call returned"
    );
    if wait == BUSY {
        assert!(elapsed < Duration::from_secs(5), "receipt took {elapsed:?}");
    }
    assert_eq!(outcome.unwrap(), expected);
}

const READY: Duration = Duration::from_secs(30);
const BUSY: Duration = Duration::from_millis(50);

fn try_receipt(root: &Path, lease: &crate::SessionLease, wait: Duration) -> Result<ReceiptOutcome> {
    let until = Some(Instant::now() + wait);
    review_finished_until(root, lease, until, until)
}

fn publish(root: &Path, lease: &crate::SessionLease) {
    assert_eq!(
        try_receipt(root, lease, READY).unwrap(),
        ReceiptOutcome::Published
    );
}

#[test]
fn bug2863_exact_receipt_is_adopted_past_a_busy_lease_writer() {
    let (tmp, _ambient, mut lease) = fixture();
    let root = tmp.path();
    publish(root, &lease);
    assert_receipt_with_busy_writer(root, &lease, READY, ReceiptOutcome::AlreadyPublished);
    let mut other = lease.clone();
    other.id = "other-review".into();
    assert_receipt_with_busy_writer(root, &other, BUSY, ReceiptOutcome::Deferred);

    set_holder(root, &lease);
    lease.active_pid = Some(std::process::id());
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    lease.active_pid_start_time = crate::process_probe::process_start_identity(std::process::id());
    write_lease(root, &lease);
    publish(root, &lease);
    assert_receipt_with_busy_writer(root, &lease, BUSY, ReceiptOutcome::Deferred);
}

#[test]
fn bug2863_receipt_that_arrives_during_the_wait_is_adopted() {
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    assert_eq!(receipt_count(root), 0);
    let publication_root = root.to_owned();
    let publication_lease = lease.clone();
    let (published, first_publication) = mpsc::channel();
    BEFORE_RECEIPT_FLOCK.with(|slot| {
        slot.replace(Some(Box::new(move || {
            review_finished(&publication_root, &publication_lease).unwrap();
            let record = lease_record(&publication_root, &publication_lease).unwrap();
            published.send(record.unwrap()).unwrap();
        })));
    });
    assert_eq!(
        try_receipt(root, &lease, READY).unwrap(),
        ReceiptOutcome::AlreadyPublished
    );
    let recorded = first_publication.try_recv().expect("receipt seam ran");
    assert_eq!(receipt_count(root), 1);
    assert_eq!(lease_record(root, &lease).unwrap(), Some(recorded));
}

#[test]
fn bug2863_second_publication_adopts_the_first() {
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    publish(root, &lease);
    let recorded = lease_record(root, &lease).unwrap().unwrap();
    assert_eq!(
        review_finished_until(root, &lease, None, None).unwrap(),
        ReceiptOutcome::AlreadyPublished
    );
    assert_eq!(
        review_finished(root, &lease).unwrap_err().to_string(),
        "review ownership changed before completion receipt"
    );
    assert_eq!(lease_record(root, &lease).unwrap(), Some(recorded));
    assert_eq!(receipt_count(root), 1);
}

#[test]
fn bug2863_changed_lease_or_holder_is_refused() {
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    let mut changed = lease.clone();
    changed.active_pid = Some(std::process::id());
    write_lease(root, &changed);
    assert_eq!(
        review_finished_until(root, &lease, None, None)
            .unwrap_err()
            .to_string(),
        "review lease changed before completion receipt"
    );
    write_lease(root, &lease);
    changed.id = "replacement-review".into();
    set_holder(root, &changed);
    let replacement = lease_record(root, &lease).unwrap();
    assert_eq!(
        review_finished_until(root, &lease, None, None)
            .unwrap_err()
            .to_string(),
        "review ownership changed before completion receipt"
    );
    assert_eq!(lease_record(root, &lease).unwrap(), replacement);
    assert_eq!(receipt_count(root), 0);
}

#[test]
fn bug2863_contained_caller_neither_publishes_nor_adopts() {
    let (tmp, mut ambient, lease) = fixture();
    let root = tmp.path();
    for count in 0..=1 {
        ambient.set_key("AIDA_CONTAINED", "1");
        let error = try_receipt(root, &lease, READY).unwrap_err();
        assert!(error
            .to_string()
            .contains("a contained seat never writes the ownership records"));
        assert_eq!(receipt_count(root), count);
        if count == 0 {
            ambient.unset_key("AIDA_CONTAINED");
            publish(root, &lease);
        }
    }
}

#[test]
fn bug2863_timeout_inside_the_receipt_body_is_not_a_deferral() {
    let timeout = || std::io::Error::from(std::io::ErrorKind::TimedOut).into();
    assert!(classify_receipt(true, Err(timeout())).is_err());
    assert_eq!(
        classify_receipt(false, Err(timeout())).unwrap(),
        ReceiptOutcome::Deferred
    );
    let os_timeout = std::io::Error::from_raw_os_error(libc::ETIMEDOUT);
    assert!(classify_receipt(false, Err(os_timeout.into())).is_err());
}

#[test]
fn bug2863_old_callers_still_wait_for_the_lease_writer() {
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    let lock = hold_writer(root);
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        drop(lock);
    });
    let result = review_finished(root, &lease);
    release.join().unwrap();
    result.unwrap();
    assert_eq!(receipt_count(root), 1);
}

#[test]
fn bug2863_busy_ownership_defers_only_a_call_with_deadlines() {
    use crate::ownership::store::WaitExpired;
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    let lock = store(root).lock(Duration::ZERO).unwrap();
    let start = Instant::now();
    let outcome = try_receipt(root, &lease, Duration::from_millis(100));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "ownership wait exceeded deadline"
    );
    assert_eq!(outcome.unwrap(), ReceiptOutcome::Deferred);

    let error = review_finished(root, &lease).unwrap_err();
    assert!(error.is::<WaitExpired>(), "{error:#}");
    assert_eq!(error.to_string(), "locking ownership evidence for reading");
    drop(lock);

    let _writer = hold_writer(root);
    let now = Instant::now();
    let outcome = review_finished_until(
        root,
        &lease,
        Some(now + READY),
        Some(now + Duration::from_millis(100)),
    );
    assert!(
        start.elapsed() < Duration::from_secs(25),
        "lease wait exceeded deadline"
    );
    assert_eq!(outcome.unwrap(), ReceiptOutcome::Deferred);
}

#[test]
fn bug2863_later_ownership_locks_keep_the_deadline() {
    for shared in [false, true] {
        let (tmp, _ambient, lease) = fixture();
        let root = tmp.path();
        let ownership = store(root);
        let held = Rc::new(RefCell::new(None));
        let seam_lock = Rc::clone(&held);
        let seam_store = store(root);
        BEFORE_RECEIPT_FLOCK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let file = if shared {
                    let file = File::open(seam_store.dir().join(".lock")).unwrap();
                    fs2::FileExt::try_lock_shared(&file).unwrap();
                    file
                } else {
                    seam_store.lock(Duration::ZERO).unwrap()
                };
                seam_lock.replace(Some(file));
            })));
        });
        let start = Instant::now();
        let until = Some(start + Duration::from_secs(2));
        let outcome = review_finished_until(root, &lease, until, until);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(8),
            "shared={shared}: receipt took {elapsed:?}"
        );
        assert_eq!(outcome.unwrap(), ReceiptOutcome::Deferred);
        drop(held.take().expect("receipt seam held the ownership lock"));
        assert_eq!(receipt_count(root), 0);
        assert!(!ownership.dir().join(".pending.json").exists());
    }
}

#[test]
fn bug2863_published_batch_is_adopted_after_a_crash() {
    use crate::ownership::store::JournalEntry;
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    let store = store(root);
    let current = lease_record(root, &lease).unwrap().unwrap();
    let why = review_finished_reason(&lease).unwrap();
    let (mut receipt, note) = super::super::ops::release(Some(&current), &lease.id, &why).unwrap();
    receipt.generation = current.generation + 1;
    let entry = JournalEntry {
        at: Utc::now(),
        op: "review_finished".into(),
        key: receipt.key.clone(),
        from_generation: Some(current.generation),
        to_generation: receipt.generation,
        pid: std::process::id(),
        note,
    };
    let pending = store.dir().join(".pending.json");
    let batch = serde_json::json!({
        "records": [receipt],
        "journal": serde_json::to_string(&entry).unwrap() + "\n",
        "journal_offset": fs::metadata(store.journal_path()).unwrap().len(),
    });
    fs::write(&pending, batch.to_string()).unwrap();
    let _writer = hold_writer(root);
    assert_eq!(
        try_receipt(root, &lease, Duration::from_secs(2)).unwrap(),
        ReceiptOutcome::AlreadyPublished
    );
    assert!(!pending.exists());
    assert_eq!(store.peek_record(&receipt.key).unwrap(), Some(receipt));
    assert_eq!(receipt_count(root), 1);
}

pub(crate) fn hold_ownership(root: &Path) -> File {
    store(root).lock(Duration::ZERO).unwrap()
}

#[test]
fn bug2863_ended_read_stops_at_the_deadline_and_keeps_real_errors() {
    let (tmp, _ambient, lease) = fixture();
    let root = tmp.path();
    publish(root, &lease);
    let lock = hold_ownership(root);
    let start = Instant::now();
    let ended = review_lease_ended_until(root, &lease, Some(start + Duration::from_millis(50)));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "ownership wait exceeded deadline"
    );
    assert!(!ended.unwrap());
    drop(lock);
    assert!(review_lease_ended_until(root, &lease, None).unwrap());

    fs::write(store(root).dir().join(".pending.json"), "{").unwrap();
    assert!(review_lease_ended_until(root, &lease, None).is_err());
    assert!(!review_lease_ended(root, &lease));
}
