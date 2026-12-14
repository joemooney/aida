// The durable settling claim: a confirmed attempt's completion receipt runs
// with admission released, and every holder keeps the attempt active.
// trace:BUG-2863 | ai:claude
use super::*;
use std::time::{Duration, Instant};

fn token(store: &Store) -> String {
    pr1(store).token
}

pub(crate) fn fixture() -> (tempfile::TempDir, Store) {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), "github:github.com/owner/repo").unwrap();
    (temp, store)
}

pub(crate) fn dead_identity() -> Identity {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let dead = Identity::child(&child).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    dead
}

/// A Superseding PR-1 attempt whose processes are confirmed gone; `leased`
/// gives it a real reviewer lease and ownership record, so a receipt is owed.
pub(crate) fn confirmed_superseding(store: &Store, leased: bool) -> crate::SessionLease {
    let root = &store.root;
    forge::git(root, &["init"]).unwrap();
    let change = forge::Change {
        id: 1,
        head: format!("{:040x}", 1),
        base: "main".into(),
        author: "writer".into(),
        gitlab: false,
        overlap: Some(false),
        conflict: None,
        behind: Some(0),
        head_branch: None,
    };
    let Action::Dispatch(attempt) = select(store, &change, None, 1).unwrap() else {
        panic!("expected a dispatch");
    };
    let lease: crate::SessionLease = serde_json::from_value(serde_json::json!({
        "id": "abcdef123456", "scope": "PR-1", "slug": "pr-1", "owner": "reviewer",
        "worktree_path": root, "branch": "pr-1", "started_at": chrono::Utc::now(),
        "hostname": "fixture", "review_verb": true, "pr_head_sha": change.head,
    }))
    .unwrap();
    let snapshot = toml::to_string(&lease).unwrap();
    if leased {
        let path = crate::lease_path(root, &lease.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &snapshot).unwrap();
        crate::ownership::dual::enable_for_test();
        crate::ownership::dual::lease_written(root, &lease);
    }
    let dead = dead_identity();
    store
        .transaction("PR-1", |state| {
            let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
            a.phase = Phase::Superseding;
            a.supersede = Some(Supersede {
                by: format!("{:040x}", 2),
                requested_at: chrono::Utc::now(),
                term_at: None,
                kill_at: None,
                diagnostic: None,
            });
            a.identity = Some(dead);
            a.review_lease = leased.then(|| snapshot.clone());
            Ok(())
        })
        .unwrap();
    lease
}

fn pr1(store: &Store) -> Attempt {
    store.load().unwrap().entries["PR-1"].attempts[0].clone()
}

fn edit_pr1(store: &Store, edit: impl FnOnce(&mut Attempt)) {
    store
        .transaction("PR-1", |state| {
            edit(&mut state.entries.get_mut("PR-1").unwrap().attempts[0]);
            Ok(())
        })
        .unwrap();
}

fn hold_lease_lock(root: &Path) -> File {
    let dir = root.join(".aida/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let file = File::create(dir.join(crate::session::LEASE_WRITE_LOCK)).unwrap();
    file.lock_exclusive().unwrap();
    file
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_settled_clean(store: &Store, lease: &crate::SessionLease) {
    let a = pr1(store);
    assert_eq!(a.phase, Phase::Superseded);
    assert!(a.settling.is_none() && a.review_lease.is_none());
    assert_eq!(a.diagnostic, None);
    assert!(crate::ownership::reader::review_lease_ended(
        &store.root,
        lease
    ));
}

macro_rules! setup {
    ($temp:ident, $store:ident, $env:ident) => {
        let ($temp, $store) = fixture();
        let $env = crate::test_env::AmbientGuard::hermetic_with_seat(
            $temp.path(),
            "advisor",
            &["advisor"],
        );
    };
}

#[test]
fn bug2863_refused_receipt_persists_diagnostic_and_clears_claim() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    // A changed worker generation refuses the receipt.
    let mut replaced = lease.clone();
    replaced.active_pid = Some(std::process::id());
    let path = crate::lease_path(temp.path(), &lease.id);
    std::fs::write(path, toml::to_string(&replaced).unwrap()).unwrap();
    assert!(advance(&store, "PR-1", &token(&store)).unwrap().is_none());
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseded);
    assert!(a.settling.is_none() && a.review_lease.is_none());
    assert!(a.diagnostic.unwrap().contains("completion receipt refused"));
}

#[test]
fn bug2863_stalled_owner_past_90s_writes_nothing_and_is_reclaimed() {
    setup!(temp, store, _env);
    let root = temp.path();
    let lease = confirmed_superseding(&store, true);
    let token = token(&store);
    let stalled = |budget_ms| {
        let started = Instant::now();
        let cause = advance_within(&store, "PR-1", &token, Duration::from_millis(budget_ms));
        // The owner stops at its budget: no wait runs past it.
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(cause
            .unwrap()
            .unwrap()
            .contains("settling its completion receipt"));
        let held = pr1(&store);
        assert_eq!(held.phase, Phase::Superseding);
        assert!(held.review_lease.is_some() && held.diagnostic.is_none());
        assert!(!crate::ownership::reader::review_lease_ended(root, &lease));
        held.settling.unwrap()
    };
    let expire = || {
        edit_pr1(&store, |a| {
            a.settling.as_mut().unwrap().deadline =
                chrono::Utc::now() - chrono::Duration::seconds(1);
        })
    };
    // A stalled lease writer: a budget timeout, not a refusal.
    let writer = hold_lease_lock(root);
    assert_eq!(stalled(300).reclaims, 0);
    drop(writer);
    // A stalled ownership writer: the same budget bounds the ownership waits.
    let owner_lock = File::create(root.join(".aida/ownership/.lock")).unwrap();
    owner_lock.lock_exclusive().unwrap();
    expire();
    assert_eq!(stalled(300).reclaims, 1);
    drop(owner_lock);
    expire();
    assert!(advance(&store, "PR-1", &token).unwrap().is_none());
    assert_settled_clean(&store, &lease);
}

#[test]
fn bug2863_raw_waiter_acquires_admission_during_receipt() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    std::thread::scope(|scope| {
        // On panic the writer unlocks before the scope joins the worker.
        let writer = hold_lease_lock(temp.path());
        let worker = scope.spawn(|| settle_while_yielded(&store).unwrap());
        wait_for("settling claim persisted", || {
            pr1(&store).settling.is_some()
        });
        // The owner waits on the lease lock with admission released.
        drop(store.dir.lock("admission.lock").unwrap());
        drop(writer);
        worker.join().unwrap();
    });
    assert_settled_clean(&store, &lease);
}

#[test]
fn bug2863_live_claim_blocks_second_finisher() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    let token = token(&store);
    std::thread::scope(|scope| {
        let writer = hold_lease_lock(temp.path());
        let first = scope.spawn(|| advance(&store, "PR-1", &token).unwrap());
        wait_for("first claim", || pr1(&store).settling.is_some());
        let claim = pr1(&store).settling;
        let started = Instant::now();
        let cause = advance(&store, "PR-1", &token).unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "no receipt I/O");
        assert!(cause.contains("settling its completion receipt"));
        assert_eq!(pr1(&store).settling, claim);
        drop(writer);
        assert!(first.join().unwrap().is_none());
    });
    assert_settled_clean(&store, &lease);
    let journal = crate::ownership::store::OwnershipStore::for_project(temp.path())
        .unwrap()
        .unwrap()
        .journal();
    assert_eq!(
        journal.iter().filter(|e| e.op == "review_finished").count(),
        1
    );
}

#[test]
fn bug2863_stale_finisher_writes_nothing_after_reclaim() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    let token = token(&store);
    let reclaimed = uuid::Uuid::new_v4().to_string();
    std::thread::scope(|scope| {
        let writer = hold_lease_lock(temp.path());
        let first = scope.spawn(|| advance(&store, "PR-1", &token).unwrap());
        wait_for("first claim", || pr1(&store).settling.is_some());
        // Another worker reclaims meanwhile: a new nonce on the same binding.
        edit_pr1(&store, |a| {
            let claim = a.settling.as_mut().unwrap();
            claim.claim = reclaimed.clone();
            claim.reclaims = 1;
        });
        drop(writer);
        first.join().unwrap();
    });
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseding);
    assert_eq!(a.settling.unwrap().claim, reclaimed);
    assert!(a.review_lease.is_some() && a.diagnostic.is_none());
    // The same binding's receipt may be published twice.
    crate::ownership::reader::review_finished(temp.path(), &lease).unwrap();
    edit_pr1(&store, |a| {
        a.settling.as_mut().unwrap().deadline = chrono::Utc::now() - chrono::Duration::seconds(1);
    });
    assert!(advance(&store, "PR-1", &token).unwrap().is_none());
    assert_settled_clean(&store, &lease);
}

#[test]
fn bug2863_lease_replacement_retires_claim_atomically() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    let token = token(&store);
    let mut next = lease.clone();
    next.active_pid = Some(std::process::id());
    let next = toml::to_string(&next).unwrap();
    std::thread::scope(|scope| {
        let writer = hold_lease_lock(temp.path());
        let first = scope.spawn(|| advance(&store, "PR-1", &token).unwrap());
        wait_for("first claim", || pr1(&store).settling.is_some());
        edit_pr1(&store, |a| a.review_lease = Some(next.clone()));
        let replaced = pr1(&store);
        assert!(
            replaced.settling.is_none(),
            "the old binding's claim is retired"
        );
        drop(writer);
        first.join().unwrap();
    });
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseding);
    assert_eq!(a.review_lease.as_deref(), Some(next.as_str()));
    assert!(a.settling.is_none() && a.diagnostic.is_none());
}

#[test]
fn bug2863_dead_owner_claim_is_reclaimed_and_settled() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    edit_pr1(&store, |a| {
        let mut claim = Settling::new(a, 1).unwrap();
        claim.owner = dead_identity();
        a.settling = Some(claim);
    });
    assert!(advance(&store, "PR-1", &token(&store)).unwrap().is_none());
    assert_settled_clean(&store, &lease);
}

#[test]
fn bug2863_reclaim_cap_settles_with_recovery_diagnostic() {
    setup!(temp, store, _env);
    let lease = confirmed_superseding(&store, true);
    // A maximum-length earlier diagnostic: the result still validates.
    edit_pr1(&store, |a| {
        a.diagnostic = Some("d".repeat(DIAGNOSTIC_LIMIT));
        let mut claim = Settling::new(a, RECLAIM_CAP - 1).unwrap();
        claim.owner = dead_identity();
        a.settling = Some(claim);
    });
    assert!(advance(&store, "PR-1", &token(&store)).unwrap().is_none());
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseded);
    assert!(a.settling.is_none() && a.review_lease.is_none());
    let diagnostic = a.diagnostic.unwrap();
    assert!(diagnostic.starts_with("completion receipt unsettled after 3 claims"));
    assert!(diagnostic.len() <= DIAGNOSTIC_LIMIT);
    // No receipt I/O past the cap.
    assert!(!crate::ownership::reader::review_lease_ended(
        temp.path(),
        &lease
    ));
}

#[test]
fn bug2863_maximum_length_refusal_diagnostic_still_validates() {
    setup!(temp, store, _env);
    confirmed_superseding(&store, true);
    edit_pr1(&store, |a| {
        a.diagnostic = Some("d".repeat(DIAGNOSTIC_LIMIT));
        // A snapshot that no longer parses is refused with a long error.
        a.review_lease = Some(format!("not = [toml {}", "y".repeat(4096)));
        a.settling = Some(Settling::new(a, 0).unwrap());
    });
    let attempt = pr1(&store);
    assert!(settle_receipt(&store, "PR-1", &attempt, OWNER_BUDGET)
        .unwrap()
        .is_none());
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseded);
    let diagnostic = a.diagnostic.unwrap();
    assert!(diagnostic.starts_with("review completion receipt refused"));
    assert!(diagnostic.len() <= DIAGNOSTIC_LIMIT);
    validate_state(&store.load().unwrap(), &store.repository).unwrap();
}

#[test]
fn bug2863_quiescent_train_and_prune_hold_settling_attempt() {
    setup!(temp, store, _env);
    let root = temp.path();
    confirmed_superseding(&store, true);
    // A live claim, then a stray terminal phase write: the slot stays held.
    edit_pr1(&store, |a| {
        a.settling = Some(Settling::new(a, 0).unwrap());
        a.phase = Phase::Superseded;
    });
    let busy = admission_quiescent(root).unwrap_err();
    assert!(busy.is::<crate::admission_owner::AdmissionBusy>());
    assert!(busy
        .to_string()
        .contains("settling its completion receipt (owner PID"));
    assert!(select_train_members(root, &[1], false).is_err());
    assert_eq!(store.prune(&BTreeSet::new()).unwrap(), 0);
    let refused = store.release("PR-1").unwrap_err().to_string();
    assert!(refused.contains("settling its completion receipt"));
    mark_spawn_failed(&store, "PR-1", &token(&store)).unwrap();
    let a = pr1(&store);
    assert!(a.settling.is_some() && a.review_lease.is_some());
    assert_eq!(a.phase, Phase::Superseded);
}

/// Every path an unclaimed attempt takes keeps main's outcome.
#[test]
fn bug2863_unclaimed_paths_keep_main_behaviour() {
    setup!(temp, store, _env);
    let root = temp.path();
    confirmed_superseding(&store, false);
    let token = token(&store);
    let busy = admission_quiescent(root).unwrap_err().to_string();
    assert!(busy.contains("the review of PR-1 is being superseded (no live process recorded)"));
    assert!(advance(&store, "PR-1", &token).unwrap().is_none());
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseded);
    assert!(a.diagnostic.is_none() && a.review_lease.is_none());
    let state = std::fs::read_to_string(root.join(".aida/review-watch/state.json")).unwrap();
    assert!(!state.contains("settling"));
    admission_quiescent(root).unwrap();
    // A spawn failure and a dispatcher exit before its claim, as on main.
    for exit in [true, false] {
        edit_pr1(&store, |a| {
            a.phase = Phase::Superseding;
            a.identity = None;
        });
        if exit {
            mark_spawn_failed(&store, "PR-1", &token).unwrap();
        } else {
            mark_unclaimed_exit(&store, "PR-1", &token, "1").unwrap();
            let diagnostic = pr1(&store).diagnostic.unwrap();
            assert!(diagnostic.starts_with("dispatcher exited 1 before claiming"));
        }
        assert_eq!(pr1(&store).phase, Phase::Superseded);
    }
    assert_eq!(store.release("PR-1").unwrap(), 1);
}

/// ADR-76 receipt publication: a finisher that reaches the lease lock after
/// another published the SAME binding's receipt succeeds and writes nothing;
/// a changed binding is still refused. Must-fail: drop the already-completed
/// acceptance in `review_finished_until`. trace:BUG-2863 | ai:claude
#[test]
fn bug2863_second_finisher_accepts_published_receipt_for_same_binding() {
    setup!(temp, store, _env);
    let root = temp.path();
    let lease = confirmed_superseding(&store, true);
    let journal = || {
        crate::ownership::store::OwnershipStore::for_project(root)
            .unwrap()
            .unwrap()
            .journal()
            .iter()
            .filter(|e| e.op == "review_finished")
            .count()
    };
    crate::ownership::reader::review_finished(root, &lease).unwrap();
    assert!(crate::ownership::reader::review_lease_ended(root, &lease));
    crate::ownership::reader::review_finished(root, &lease).unwrap();
    assert_eq!(journal(), 1, "the second finisher writes nothing");
    let mut replaced = lease.clone();
    replaced.active_pid = Some(std::process::id());
    assert!(crate::ownership::reader::review_finished(root, &replaced).is_err());
    assert_eq!(journal(), 1);
}

/// ADR-76 durable claim validation: every persisted claim must bind its
/// attempt's exact lease, stay under the cap and name a real owner and nonce;
/// a write carrying a bad claim is refused and leaves state.json untouched.
/// Must-fail: drop the settling clause in `validate_state`.
/// trace:BUG-2863 | ai:claude
#[test]
fn bug2863_invalid_settling_claim_is_refused() {
    setup!(temp, store, _env);
    confirmed_superseding(&store, true);
    edit_pr1(&store, |a| a.settling = Some(Settling::new(a, 0).unwrap()));
    let valid = store.load().unwrap();
    assert!(valid.entries["PR-1"].attempts[0].settling.is_some());
    let bad: [fn(&mut Settling); 5] = [
        |s| s.lease = lease_hash("another snapshot"),
        |s| s.attempt = uuid::Uuid::new_v4().to_string(),
        |s| s.reclaims = RECLAIM_CAP,
        |s| s.owner.pid = 0,
        |s| s.claim = "not a nonce".into(),
    ];
    let path = temp.path().join(".aida/review-watch/state.json");
    let on_disk = std::fs::read(&path).unwrap();
    for (i, corrupt) in bad.into_iter().enumerate() {
        let mut state = valid.clone();
        corrupt(
            state.entries.get_mut("PR-1").unwrap().attempts[0]
                .settling
                .as_mut()
                .unwrap(),
        );
        assert!(
            validate_state(&state, &store.repository).is_err(),
            "case {i}"
        );
        // A persisted bad claim is refused on load.
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(store.load().is_err(), "case {i} loads");
        std::fs::write(&path, &on_disk).unwrap();
    }
    // A transaction that would persist an over-cap claim writes nothing.
    let refused = store.transaction("PR-1", |state| {
        let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
        a.settling.as_mut().unwrap().reclaims = RECLAIM_CAP;
        Ok(())
    });
    assert!(refused.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), on_disk);
}

// A2: no stderr under a Store lock, and same-binding receipt adoption.
// trace:BUG-2863 | ai:claude
thread_local! {
    pub(crate) static WRITES: std::cell::RefCell<Vec<Vec<u8>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Publish the receipt `lease` names, and wait until the zero-budget reader
/// sees it: a parallel test's fork can briefly inherit the writer's lock.
pub(crate) fn publish_receipt(root: &Path, lease: &crate::SessionLease) {
    crate::ownership::reader::review_finished(root, lease).unwrap();
    let store = crate::ownership::reader::host_store(root);
    wait_for("the published receipt", || {
        crate::ownership::reader::review_receipt_published(&store, lease)
    });
}

/// Queue teardown: publish the receipt `lease` owes, then reap its lease file.
pub(crate) fn publish_teardown_receipt(root: &Path, lease: &crate::SessionLease) {
    publish_receipt(root, lease);
    std::fs::remove_file(crate::lease_path(root, &lease.id)).unwrap();
}

/// S1 is written only once admission is free: the sink takes admission from
/// inside its write. Must-fail: drop `Deferred` from `transaction`.
#[test]
fn bug2863_release_output_waits_for_admission_release() {
    setup!(temp, store, _env);
    confirmed_superseding(&store, true);
    edit_pr1(&store, |a| {
        let mut claim = Settling::new(a, 0).unwrap();
        claim.owner = dead_identity();
        a.settling = Some(claim);
    });
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    let dir = Directory {
        handle: store.dir.handle.try_clone().unwrap(),
    };
    STDERR_SINK.set(Some(Box::new(move |line| {
        let free = dir.admission_lock("stderr sink").is_ok();
        sink.borrow_mut().push((line.to_string(), free));
    })));
    let released = store.release("PR-1");
    STDERR_SINK.set(None);
    assert_eq!(released.unwrap(), 1);
    let seen = seen.borrow();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0]
        .0
        .contains("completion receipt unsettled at release"));
    assert!(seen[0].1, "the line was written while admission was held");
}

/// A worker's first hold adopts the receipt teardown already published:
/// prompt, with no settling claim in any durable write.
/// Must-fail: drop the adoption from `advance_within`.
#[test]
fn bug2863_watcher_adopts_receipt_without_claim() {
    setup!(temp, store, _env);
    let root = temp.path();
    let lease = confirmed_superseding(&store, true);
    publish_teardown_receipt(root, &lease);
    let _held = hold_lease_lock(root);
    WRITES.with_borrow_mut(Vec::clear);
    let started = Instant::now();
    let held = advance_within(&store, "PR-1", &token(&store), Duration::from_secs(5)).unwrap();
    assert!(held.is_none() && started.elapsed() < Duration::from_secs(3));
    let writes = WRITES.take();
    assert!(!writes.is_empty(), "the adoption is written");
    assert!(
        writes
            .iter()
            .all(|w| !String::from_utf8_lossy(w).contains("settling")),
        "a settling claim was persisted"
    );
    let a = pr1(&store);
    assert_eq!(a.phase, Phase::Superseded);
    assert!(a.settling.is_none() && a.review_lease.is_none() && a.diagnostic.is_none());
}

/// Q3: the adoption reader fails closed and never waits or replays: a busy
/// ownership lock or a pending recovery batch reads as unpublished.
/// Must-fail: drop the pending-batch refusal in `review_receipt_published`.
#[test]
fn bug2863_receipt_reader_fails_closed_while_busy_or_recovery_pending() {
    setup!(temp, store, _env);
    let root = temp.path();
    let lease = confirmed_superseding(&store, true);
    publish_receipt(root, &lease);
    let ownership = crate::ownership::reader::host_store(root);
    let published = || crate::ownership::reader::review_receipt_published(&ownership, &lease);
    let pending = ownership.dir().join(".pending.json");
    std::fs::write(&pending, b"{}").unwrap();
    assert!(
        !published(),
        "a pending recovery batch reads as unpublished"
    );
    assert!(pending.exists(), "the reader never replays recovery");
    std::fs::remove_file(&pending).unwrap();
    let lock = File::open(ownership.dir().join(".lock")).unwrap();
    lock.lock_exclusive().unwrap();
    let started = Instant::now();
    assert!(!published(), "a busy ownership lock reads as unpublished");
    assert!(started.elapsed() < Duration::from_millis(500));
    drop(lock);
    wait_for("the lock to be free", published);
}
