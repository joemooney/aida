// trace:TASK-1945 trace:TASK-1993 | ai:codex
use super::*;
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier};

// trace:TASK-3809 | ai:codex
#[test]
fn task3809_retained_description_does_not_extend_transaction_ownership() {
    let (_temp, store) = fixture();
    let lock = store.dir.lock("admission.lock").unwrap();
    // dup and fork share the open file description. Keeping a duplicate alive
    // deterministically exercises the child-before-exec case without forking
    // the multithreaded test harness.
    let retained = lock.0.try_clone().unwrap();
    let contender = store.dir.file("admission.lock", true).unwrap();
    assert_eq!(
        contender.try_lock_exclusive().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(lock);
    contender.try_lock_exclusive().unwrap();
    // An old child's eventual close must not release the new owner's lock.
    drop(retained);
    let third = store.dir.file("admission.lock", true).unwrap();
    assert_eq!(
        third.try_lock_exclusive().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    FileExt::unlock(&contender).unwrap();
    third.try_lock_exclusive().unwrap();
}

// trace:TASK-3809 | ai:codex
#[test]
fn task3809_failed_transaction_releases_retained_lock() {
    let (_temp, store) = fixture();
    let retained = std::cell::RefCell::new(None);
    let result: Result<()> = store.transaction("PR-1", |_| anyhow::bail!("transaction refused"));
    assert!(result.is_err());
    let result: Result<()> = (|| {
        let lock = store.dir.lock("admission.lock")?;
        *retained.borrow_mut() = Some(lock.0.try_clone()?);
        anyhow::bail!("operation refused")
    })();
    assert!(result.is_err());
    let _recovered = store.dir.lock("admission.lock").unwrap();
    assert!(retained.borrow().is_some());
}

// trace:TASK-3809 | ai:codex
#[test]
fn task3809_runtime_lock_is_close_on_exec() {
    use std::os::fd::AsRawFd;
    let (_temp, store) = fixture();
    let lock = store.dir.lock("admission.lock").unwrap();
    let flags = unsafe { libc::fcntl(lock.0.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
}

// trace:BUG-2746 | ai:codex
#[test]
fn bug2757_bug2746_train_admission_during_reviewer_launch() {
    let (temp, store) = fixture();
    let attempt = dispatch(select(&store, &change(2, 2, false), None, 2).unwrap());
    execute_reservation(
        &store,
        "PR-2",
        &attempt.token,
        |_| Ok(()),
        |_| {
            // trace:BUG-3110 | ai:codex
            let mut reviewer = Command::new("cat").stdin(Stdio::piped()).spawn()?;
            // The unrelated train reserves while the review child is still running.
            let train_dir = Directory::open(&temp.path().join(".aida/auto-train"))?;
            let _tick = train_dir.admission_lock("auto-train supervising worker")?;
            let _train = crate::admission_owner::cooperative_train(temp.path(), false)?;
            let _members = train_members(temp.path(), &[1])?;
            assert!(train_members(temp.path(), &[2]).is_err());
            assert!(reviewer.try_wait()?.is_none());
            assert!(reviewer.wait()?.success());
            Ok(())
        },
    )
    .unwrap();
}

// trace:BUG-2746 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn bug2746_admission_fd_absent_after_exec() {
    let (temp, store) = fixture();
    let _lock = store
        .dir
        .admission_lock("review-watch updating PR-2")
        .unwrap();
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"
                [ -f "$1" ] && [ -d /proc/self/fd ] || exit 2
                for fd in /proc/self/fd/*; do
                    if [ "$fd" -ef "$1" ]; then exit 1; fi
                done
            "#,
            "probe",
        ])
        .arg(temp.path().join(".aida/review-watch/admission.lock"))
        .status()
        .unwrap();
    assert!(status.success());
}

fn fixture() -> (tempfile::TempDir, Store) {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), "github:github.com/owner/repo").unwrap();
    (temp, store)
}
fn change(id: u64, head: u64, overlap: bool) -> forge::Change {
    forge::Change {
        id,
        head: format!("{head:040x}"),
        base: "main".into(),
        author: "writer".into(),
        gitlab: false,
        overlap: Some(overlap),
        conflict: None,
        behind: Some(u64::from(overlap)),
        head_branch: None,
        title: None,
    }
}
fn dispatch(action: Action) -> Attempt {
    match action {
        Action::Dispatch(attempt) => attempt,
        other => panic!("expected dispatch: {other:?}"),
    }
}

// trace:TASK-HOME-2091 trace:BUG-2806 | ai:codex
#[cfg(target_os = "linux")]
mod reviewer_marker_admission {
    use super::*;
    use crate::gate::review_marker::{self, Marker};

    fn assert_skip(store: &Store, change: &forge::Change) -> String {
        let (Action::Skip(reason), _) =
            select_with_coverage(store, change, None, 2, || None).unwrap()
        else {
            panic!("expected reviewer marker to block dispatch");
        };
        assert!(reason.contains("live reviewer"), "{reason}");
        assert!(reason.contains(&change.key()), "{reason}");
        assert!(reason.contains(&change.head), "{reason}");
        assert_eq!(
            probe_unneeded_with_coverage(store, change, || None).unwrap(),
            Some(reason.clone())
        );
        reason
    }

    #[test]
    fn foreign_live_holder_blocks_only_its_head() {
        const FIXTURE_ROOT: &str = "AIDA_TASK_2091_MARKER_FIXTURE";
        let c = change(2091, 1, false);
        let environment = aida_core::exec_context::Environment::capture();
        if let Some(root) = environment.get(FIXTURE_ROOT) {
            let store = Store::open(Path::new(root), "github:github.com/owner/repo").unwrap();
            let reason = assert_skip(&store, &c);
            assert!(
                reason.starts_with("live reviewer already holds"),
                "{reason}"
            );
            let different = change(c.id, 2, false);
            assert_eq!(
                dispatch(select(&store, &different, None, 2).unwrap()).head,
                different.head
            );
            return;
        }

        let (temp, _) = fixture();
        let marker = Marker::for_this_process(c.id, Some(&c.head), None, "manual reviewer");
        review_marker::write(temp.path(), &marker).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let output = Command::new(crate::aida_bin::current_executable_path().unwrap())
            .args([
                "--exact",
                &format!("{module}::foreign_live_holder_blocks_only_its_head"),
            ])
            .env(FIXTURE_ROOT, temp.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn drain_phase_three_marker_owned_by_caller_allows_dispatch() {
        let (temp, store) = fixture();
        let c = change(2091, 1, false);
        let _guard = review_marker::hold(
            temp.path(),
            Marker::for_this_process(c.id, Some(&c.head), None, "the drain's reviewer phase"),
        )
        .unwrap();
        assert!(probe_unneeded_with_coverage(&store, &c, || None)
            .unwrap()
            .is_none());
        assert_eq!(dispatch(select(&store, &c, None, 2).unwrap()).head, c.head);
    }

    #[test]
    fn reaped_holder_allows_dispatch() {
        let (temp, store) = fixture();
        let c = change(2091, 1, false);
        let mut child = Command::new("/bin/true").spawn().unwrap();
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "deputy reviewer");
        marker.pid = child.id();
        marker.pid_start = aida_core::liveness::process_start_identity(child.id());
        review_marker::write(temp.path(), &marker).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(dispatch(select(&store, &c, None, 2).unwrap()).head, c.head);
    }

    // A matching live claim swapped for a FIFO right after admission's marker
    // read must still block, promptly: a second open would hang on the FIFO.
    // trace:BUG-2822 | ai:claude
    #[test]
    fn bug_2822_marker_replaced_by_fifo_mid_admission_blocks_promptly() {
        const CHILD: &str = "AIDA_BUG_2822_ADMISSION_FIFO_CHILD";
        if aida_core::exec_context::Environment::capture()
            .get(CHILD)
            .is_none()
        {
            let module = module_path!().split_once("::").unwrap().1;
            let test =
                format!("{module}::bug_2822_marker_replaced_by_fifo_mid_admission_blocks_promptly");
            return review_marker::tests::run_test_child_with_deadline(
                &test,
                CHILD,
                std::time::Duration::from_secs(30),
            );
        }
        use std::os::unix::fs::FileTypeExt;
        fn swap_in_fifo(root: &Path, pr: u64) {
            let path = review_marker::marker_path(root, pr);
            std::fs::remove_file(&path).unwrap();
            let fifo = std::ffi::CString::new(path.into_os_string().into_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        }
        let (temp, store) = fixture();
        let c = change(2822, 1, false);
        let mut claim = Marker::for_this_process(c.id, Some(&c.head), None, "claimed reviewer");
        (claim.pid, claim.pid_start) = (0, None);
        review_marker::write(temp.path(), &claim).unwrap();
        AFTER_MARKER_SNAPSHOT.set(Some(swap_in_fifo));
        let reason = reviewer_marker_block(&store, &c).expect("live claim must block");
        assert!(AFTER_MARKER_SNAPSHOT.take().is_none(), "seam must have run");
        let path = review_marker::marker_path(temp.path(), c.id);
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(
            reason.starts_with("live reviewer already holds"),
            "{reason}"
        );
        // The FIFO now in place is refused, not waited on, and still blocks.
        let reason = reviewer_marker_block(&store, &c).expect("FIFO must block");
        assert!(
            reason.starts_with("cannot rule out a live reviewer"),
            "{reason}"
        );
    }

    #[test]
    fn unreadable_marker_and_missing_holder_identity_block_dispatch() {
        let (temp, store) = fixture();
        let c = change(2091, 1, false);
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "manual reviewer");
        marker.pid_start = None;
        let path = review_marker::write(temp.path(), &marker).unwrap();
        assert!(assert_skip(&store, &c).contains("holder liveness could not be verified"));
        std::fs::write(path, [0xff]).unwrap();
        assert!(assert_skip(&store, &c).contains("cannot rule out"));
    }

    // BUG-2913: a store whose root has the origin review-watch pins, and a
    // queue-work reviewer pickup of `c` at the head the forge reports.
    fn pinned_fixture() -> (tempfile::TempDir, Store) {
        let (temp, store) = fixture();
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "https://github.com/owner/repo"],
        ] {
            assert!(Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap()
                .success());
        }
        (temp, store)
    }
    fn pickup(
        root: &Path,
        c: &forge::Change,
        watch: Option<&str>,
    ) -> std::result::Result<Option<review_marker::MarkerGuard>, String> {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_TEST_PR_HEAD_SHA", Some(c.head.as_str())),
            (WATCH_HEAD, watch),
            ("AIDA_REVIEW_VERDICT_FILE", None),
        ]);
        let target = Some((crate::session_start::ReviewForge::GitHub, c.id));
        crate::queue_cmd::reviewer_pickup_claim(root, target, "reviewer", false)
            .unwrap()
            .map_err(|refusal| refusal.line)
    }

    // The refusal describes the claim that was judged, never a replacement
    // read afterwards. trace:BUG-3078 | ai:claude
    #[test]
    fn bug_3078_s1b_same_head_reports_only_checked_holder() {
        let (temp, _) = pinned_fixture();
        let c = change(7, 1, false);
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "first");
        marker.pid = 0;
        marker.by = "checked-holder".into();
        review_marker::write(temp.path(), &marker).unwrap();
        AFTER_MARKER_SNAPSHOT.set(Some(|root, pr| {
            let mut replacement = review_marker::read(root, pr).unwrap();
            replacement.by = "replacement".into();
            replacement.started_at = 1;
            review_marker::write(root, &replacement).unwrap();
        }));
        let line = pickup(temp.path(), &c, None).unwrap_err();
        assert!(!line.contains("replacement"), "{line}");
        assert!(line.contains("checked-holder"), "{line}");
        assert!(line.contains("expires in 120m"), "{line}");
        assert!(!line.contains("expires in 0m"), "{line}");
    }

    #[test]
    fn bug_3078_r2_changed_head_refuses_without_naming_replacement() {
        fn replace(root: &Path, pr: u64) {
            let mut marker = review_marker::read(root, pr).unwrap();
            marker.head_sha = "different".into();
            marker.by = "replacement".into();
            review_marker::write(root, &marker).unwrap();
        }
        let (temp, _) = pinned_fixture();
        let c = change(7, 1, false);
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "first");
        marker.pid = 0;
        review_marker::write(temp.path(), &marker).unwrap();
        AFTER_MARKER_SNAPSHOT.set(Some(replace));
        let line = pickup(temp.path(), &c, None).unwrap_err();
        // BUG-3078 slice 1b: the claim that blocked is the one described.
        assert!(line.contains("first started reviewing"), "{line}");
        assert!(!line.contains("replacement"), "{line}");
    }

    #[test]
    fn bug_3078_r2_invalid_start_time_refuses_without_age() {
        let (temp, _) = pinned_fixture();
        let c = change(7, 1, false);
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "holder");
        marker.pid = 0;
        let started_at = marker.started_at;
        marker.started_at = 0;
        review_marker::write(temp.path(), &marker).unwrap();
        let line = pickup(temp.path(), &c, None).unwrap_err();
        assert!(line.contains("a claim that could not be read"), "{line}");
        assert!(!line.contains("started reviewing"), "{line}");
        marker.started_at = started_at;
        AFTER_MARKER_SNAPSHOT.set(Some(|root, pr| {
            let mut marker = review_marker::read(root, pr).unwrap();
            marker.started_at = 0;
            review_marker::write(root, &marker).unwrap();
        }));
        review_marker::write(temp.path(), &marker).unwrap();
        let line = pickup(temp.path(), &c, None).unwrap_err();
        // BUG-3078 slice 1b: the valid claim that blocked is described, not
        // the zero-time one written after it was judged.
        assert!(line.contains("holder started reviewing"), "{line}");
        assert!(line.contains("expires in 120m"), "{line}");
    }

    #[test]
    fn bug_3078_r2_unreadable_claim_is_generic() {
        let (temp, _) = pinned_fixture();
        let c = change(7, 1, false);
        let marker = Marker::for_this_process(c.id, Some(&c.head), None, "holder");
        let path = review_marker::write(temp.path(), &marker).unwrap();
        std::fs::write(path, [0xff]).unwrap();
        let line = pickup(temp.path(), &c, None).unwrap_err();
        assert!(line.contains("a claim that could not be read"), "{line}");
    }

    // trace:BUG-3110 | ai:codex
    #[test]
    fn bug_3078_r2_last_minute_rounds_up() {
        let mut marker = Marker::for_this_process(7, None, None, "holder");
        marker.started_at -= marker.ttl_secs - 59;
        let description = marker.describe();
        assert!(description.contains("expires in 1m)"), "{description}");
    }

    // trace:BUG-3110 | ai:codex
    #[test]
    fn bug_3078_r2_process_timing_and_new_start() {
        let (temp, _) = pinned_fixture();
        let c = change(7, 1, false);
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "holder");
        marker.pid = child.id();
        marker.pid_start = aida_core::liveness::process_start_identity(child.id());
        marker.started_at -= 90 * 60;
        review_marker::write(temp.path(), &marker).unwrap();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let minutes = (marker.started_at + marker.ttl_secs - now).div_ceil(60);
        let assert_expiry = |line: &str| {
            assert!(
                [minutes, minutes - 1]
                    .iter()
                    .any(|left| line.contains(&format!("expires in {left}m)"))),
                "{line}"
            );
        };
        let gate = review_marker::merge_gate(temp.path(), c.id, || Some(c.head.clone()));
        let result = pickup(temp.path(), &c, None);
        assert!(child.wait().unwrap().success());
        assert_eq!(gate, review_marker::MergeGate::UnderReview(marker.clone()));
        let merge = review_marker::refusal_message(&marker);
        assert_expiry(&merge);
        assert!(!merge.contains("new start"), "{merge}");
        let line = result.unwrap_err();
        assert_expiry(&line);
        assert!(
            line.contains("a new start waits until that process ends"),
            "{line}"
        );
    }

    #[test]
    fn bug_3078_r2_running_reservation_names_reviewer() {
        let (temp, store) = pinned_fixture();
        let c = change(7, 1, false);
        let attempt = dispatch(select(&store, &c, Some("codex".into()), 2).unwrap());
        store
            .transition("PR-7", &attempt.token, Phase::Running)
            .unwrap();
        store.record_worker("PR-7", &attempt.token, None).unwrap();
        let reviewer = Identity::current().unwrap();
        let pid = reviewer.pid;
        store
            .record_reviewer("PR-7", &c.head, Some(reviewer))
            .unwrap();
        let line = pickup(temp.path(), &c, None).unwrap_err();
        for expected in ["codex", &format!("pid {pid}"), "since an unknown time"] {
            assert!(line.contains(expected), "{line}");
        }
    }

    #[test]
    fn bug_3078_r2_empty_watch_head_is_manual() {
        let (temp, store) = pinned_fixture();
        let c = change(7, 1, false);
        dispatch(select(&store, &c, None, 2).unwrap());
        let line = pickup(temp.path(), &c, Some("")).unwrap_err();
        assert!(line.contains("since an unknown time"), "{line}");
        assert!(line.contains("aida review watch status"), "{line}");
    }

    #[test]
    fn bug_3078_r2_unicode_pickup_line() {
        assert_eq!(
            pickup_refusal_line("PR-7", "12345678éx", "marker"),
            "PR-7 at 12345678é: a review is already running (marker); not launching"
        );
    }

    // AC1, deputy first: the pickup claim keeps review-watch from dispatching.
    // trace:BUG-2913 | ai:claude
    #[test]
    fn bug_2913_deputy_pickup_claim_blocks_review_watch_dispatch() {
        const FIXTURE_ROOT: &str = "AIDA_BUG_2913_CLAIM_FIXTURE";
        let c = change(2913, 1, false);
        if let Some(root) = aida_core::exec_context::Environment::capture().get(FIXTURE_ROOT) {
            let store = Store::open(Path::new(root), "github:github.com/owner/repo").unwrap();
            assert!(assert_skip(&store, &c).starts_with("live reviewer already holds"));
            return;
        }
        let (temp, _store) = pinned_fixture();
        let _claim = pickup(temp.path(), &c, None)
            .unwrap()
            .expect("a reviewer pickup claims");
        let module = module_path!().split_once("::").unwrap().1;
        let output = Command::new(crate::aida_bin::current_executable_path().unwrap())
            .args([
                "--exact",
                &format!("{module}::bug_2913_deputy_pickup_claim_blocks_review_watch_dispatch"),
            ])
            .env(FIXTURE_ROOT, temp.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // AC1 watch first, AC3: an active reservation refuses a deputy pickup
    // with one line naming it. Only a watch child still exits 0.
    // trace:BUG-2913 | ai:claude
    #[test]
    fn bug_2913_review_watch_reservation_refuses_deputy_pickup() {
        let (temp, store) = pinned_fixture();
        let c = change(2913, 1, false);
        dispatch(select(&store, &c, None, 2).unwrap());
        let hand = pickup(temp.path(), &c, None).unwrap_err();
        assert!(hand.contains("review-watch reservation PR-2913"));
        assert!(hand.contains("since an unknown time"));
        assert!(hand.contains("until the attempt ends"));
        assert!(hand.contains("aida review watch status"));
        // BUG-3078: the inherited head alone, with no running attempt of the
        // watch for it, is a start by hand. trace:BUG-3078 | ai:claude
        assert_eq!(pickup(temp.path(), &c, Some(&c.head)).unwrap_err(), hand);
        assert!(review_marker::read(temp.path(), c.id).is_none());
        assert_eq!(
            pickup_refusal_line("PR-7", &c.head, "pid 42"),
            "PR-7 at 000000000: a review is already running (pid 42); not launching"
        );
        assert_eq!(
            pickup_refusal_line("PR-2913", &c.head, "review-watch reservation PR-2913"),
            "PR-2913 at 000000000: a review is already running (review-watch reservation PR-2913); not launching"
        );
    }

    // AC2: the review-watch child of the reservation is admitted, and a
    // claim at another head is not blocked by it.
    // trace:BUG-2913 | ai:claude
    #[test]
    fn bug_2913_watch_child_and_other_head_are_admitted() {
        let (temp, store) = pinned_fixture();
        let c = change(2913, 0xabc, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        execute_reservation(
            &store,
            "PR-2913",
            &attempt.token,
            |_| Ok(()),
            |_| {
                store.record_worker("PR-2913", &attempt.token, None)?;
                let other = change(2913, 2, false);
                drop(
                    pickup(temp.path(), &other, None)
                        .unwrap()
                        .expect("another head is free"),
                );
                // Only the exact head admits the child; a case variant fails closed.
                let upper = c.head.to_uppercase();
                assert_ne!(upper, c.head);
                assert!(pickup(temp.path(), &c, Some(&upper)).is_err());
                let guard = pickup(temp.path(), &c, Some(&c.head))
                    .unwrap()
                    .expect("own child admitted");
                assert!(
                    review_marker::read(temp.path(), c.id).is_some_and(|m| m.head_sha == c.head)
                );
                drop(guard);
                Ok(())
            },
        )
        .unwrap();
    }

    // AC4: the claim's marker goes when the launcher's guard drops, and a
    // marker whose holder process is dead does not block the next pickup.
    // trace:BUG-2913 | ai:claude
    #[test]
    fn bug_2913_claim_released_on_exit_and_dead_holder_does_not_block() {
        let (temp, _store) = pinned_fixture();
        let c = change(2913, 1, false);
        drop(
            pickup(temp.path(), &c, None)
                .unwrap()
                .expect("first pickup claims"),
        );
        assert!(review_marker::read(temp.path(), c.id).is_none());
        let mut child = Command::new("/bin/true").spawn().unwrap();
        let mut marker = Marker::for_this_process(c.id, Some(&c.head), None, "deputy reviewer");
        marker.pid = child.id();
        marker.pid_start = aida_core::liveness::process_start_identity(child.id());
        review_marker::write(temp.path(), &marker).unwrap();
        assert!(child.wait().unwrap().success());
        let _claim = pickup(temp.path(), &c, None)
            .unwrap()
            .expect("dead holder does not block");
        assert_eq!(
            review_marker::read(temp.path(), c.id).unwrap().pid,
            std::process::id()
        );
    }
}

fn complete(store: &Store, c: &forge::Change, attempt: &Attempt) {
    execute_reservation(store, &c.key(), &attempt.token, |_| Ok(()), |_| Ok(())).unwrap();
}
fn verdict_json(head: &str, verdict: &str) -> serde_json::Value {
    serde_json::json!({"reviewed_sha": head, "recorded_by": "reviewer seat", "verdict": verdict})
}
fn write_verdict(path: &Path, value: &serde_json::Value) {
    std::fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

// trace:BUG-2472 | ai:codex
#[test]
fn bug2472_train_changes_never_reach_review_admission_and_report_once() {
    let (_temp, store) = fixture();
    let mut train = change(3521, 1, false);
    train.head_branch = Some(format!("{}20261106-1", crate::pr_train::BRANCH_PREFIX));
    // Train exclusion must not need overlap probes or depend on the title.
    train.overlap = None;
    let mut gitlab_train = train.clone();
    gitlab_train.gitlab = true;
    let mut ordinary = change(3522, 2, false);
    ordinary.head_branch = Some("fix/train-handling".into());
    let mut reported = BTreeSet::new();
    for head in [1, 2] {
        train.head = format!("{head:040x}");
        let selected = reviewable_changes(
            vec![train.clone(), gitlab_train.clone(), ordinary.clone()],
            &mut reported,
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, ordinary.id);
    }
    assert_eq!(reported, BTreeSet::from([train.key(), gitlab_train.key()]));
    assert!(store.load().unwrap().entries.is_empty());
    // Ordinary work still reserves capacity, while the train leaves no attempt.
    dispatch(select(&store, &ordinary, None, 2).unwrap());
    assert!(!store.load().unwrap().entries.contains_key(&train.key()));
}

// trace:TASK-1993.ac9ef854 | ai:claude
#[test]
fn task1993_pending_ci_dispatches_with_receipt_before_work() {
    let (_temp, store) = fixture();
    let value = serde_json::json!({"number": 1, "state": "OPEN", "isDraft": false,
        "headRefOid": "1".repeat(40), "baseRefName": "main", "author": {"login": "writer"},
        "statusCheckRollup": [{"status": "IN_PROGRESS"}]});
    let mut c = forge::parse_change(&value, false).unwrap().unwrap();
    // Base evidence is independent of pending CI; discovery supplies it.
    c.overlap = Some(false);
    let attempt = dispatch(select(&store, &c, Some("claude".into()), 2).unwrap());
    let worked = Cell::new(false);
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| Ok(()),
        |_| {
            let state = store.load()?;
            let receipt = &state.entries[&c.key()].attempts[0];
            assert_eq!(receipt.phase, Phase::Running);
            assert_eq!(receipt.identity.as_ref(), Some(&Identity::current()?));
            worked.set(true);
            Ok(())
        },
    )
    .unwrap();
    assert!(worked.get());
    assert_eq!(
        store.load().unwrap().entries[&c.key()].attempts[0].phase,
        Phase::Completed
    );
    assert_eq!(
        queue_args(&c.key(), Some("claude")),
        [
            "queue",
            "work",
            "PR-1",
            "--role",
            "reviewer",
            "--no-human",
            "--fresh",
            "--vendor",
            "claude"
        ]
    );
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_restart_and_duplicate_child_cannot_repeat_a_head() {
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    let reopened = Store::open(temp.path(), &store.repository).unwrap();
    assert!(matches!(
        select(&reopened, &c, None, 2).unwrap(),
        Action::Skip(_)
    ));
    complete(&store, &c, &attempt);
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| panic!("duplicate preflight"),
        |_| panic!("duplicate work"),
    )
    .unwrap_err();
    assert!(matches!(
        select(&reopened, &c, None, 2).unwrap(),
        Action::Skip(_)
    ));
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_failed_preflight_reconciles_without_starting_review() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| anyhow::bail!("head moved"),
        |_| panic!("moving head must never start work"),
    )
    .unwrap_err();
    let next = change(1, 2, false);
    let retried = dispatch(select(&store, &next, None, 2).unwrap());
    assert_ne!(retried.token, attempt.token);
    assert_eq!(store.load().unwrap().entries[&c.key()].attempts.len(), 1);
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| panic!("old ticket"),
        |_| panic!("old ticket"),
    )
    .unwrap_err();
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_lost_completion_waits_while_live_and_frees_on_proven_exit() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    // The dispatcher claimed its receipt and has not recorded an outcome.
    store
        .transition(&c.key(), &attempt.token, Phase::Running)
        .unwrap();
    // While its exact process lives, a new head waits.
    assert!(matches!(
        select(&store, &change(1, 2, false), None, 2).unwrap(),
        Action::Skip(_)
    ));
    // A reused PID with another start identity is proof the dispatcher is
    // gone: it can no longer complete, and the slot is freed terminally.
    store
        .transaction(&c.key(), |state| {
            state.entries.get_mut(&c.key()).unwrap().attempts[0]
                .identity
                .as_mut()
                .unwrap()
                .start = "linux-starttime:0".into();
            Ok(())
        })
        .unwrap();
    assert!(store
        .transition(&c.key(), &attempt.token, Phase::Completed)
        .is_err());
    dispatch(select(&store, &change(1, 2, false), None, 2).unwrap());
    let state = store.load().unwrap();
    assert!(
        state.entries[&c.key()]
            .attempts
            .iter()
            .all(|a| a.head != c.head),
        "terminal attempt replaced by the new head"
    );
}

// trace:TASK-1993.ac1e5827 | ai:claude
#[test]
fn task1993_new_head_waits_without_signalling_then_obeys_two_round_cap() {
    let (temp, store) = fixture();
    let verdicts = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir(&verdicts).unwrap();
    let mut rounds = Vec::new();
    // Each watcher review lands an ordinary request-changes verdict.
    let review = |c: &forge::Change, a: &Attempt, rounds: &mut Vec<serde_json::Value>| {
        execute_reservation(
            &store,
            &c.key(),
            &a.token,
            |_| Ok(()),
            |_| {
                let mut current = verdict_json(&c.head, "request-changes");
                current["rounds"] = serde_json::Value::Array(rounds.clone());
                write_verdict(&verdicts.join("PR-1.json"), &current);
                rounds.push(verdict_json(&c.head, "request-changes"));
                Ok(())
            },
        )
        .unwrap();
    };
    let first = change(1, 1, false);
    let a = dispatch(select(&store, &first, None, 2).unwrap());
    let second = change(1, 2, false);
    assert!(matches!(
        select(&store, &second, None, 2).unwrap(),
        Action::Skip(_)
    ));
    review(&first, &a, &mut rounds);
    let b = dispatch(select(&store, &second, None, 2).unwrap());
    review(&second, &b, &mut rounds);
    let Action::Skip(reason) = select(&store, &change(1, 3, false), None, 2).unwrap() else {
        panic!("third round dispatched")
    };
    assert!(reason.contains("2-round"));
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_global_capacity_includes_ambiguous_reservations_and_configuration() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let a = dispatch(select(&store, &c, None, 1).unwrap());
    assert!(matches!(
        select(&store, &change(2, 2, false), None, 1).unwrap(),
        Action::Skip(_)
    ));
    complete(&store, &c, &a);
    dispatch(select(&store, &change(2, 2, false), None, 2).unwrap());
    dispatch(select(&store, &change(3, 3, false), None, 2).unwrap());
    assert!(matches!(
        select(&store, &change(4, 4, false), None, 2).unwrap(),
        Action::Skip(_)
    ));
}

// trace:BUG-2496 | ai:codex
#[test]
fn bug2496_changed_capacity_applies_with_active_reviews() {
    let (temp, store) = fixture();
    for id in 1..=2 {
        let c = change(id, id, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        store
            .transition(&c.key(), &attempt.token, Phase::Running)
            .unwrap();
    }
    let restarted = Store::open(temp.path(), &store.repository).unwrap();
    let third = change(3, 3, false);
    let attempt = dispatch(select(&restarted, &third, None, 4).unwrap());
    restarted
        .transition(&third.key(), &attempt.token, Phase::Running)
        .unwrap();
    assert_eq!(restarted.load().unwrap().max_concurrent, 4);

    let Action::Skip(reason) = select(&restarted, &change(4, 4, false), None, 2).unwrap() else {
        panic!("lowered cap admitted a fourth review");
    };
    assert!(reason.contains("global reviewer capacity (2)"), "{reason}");
    let state = restarted.load().unwrap();
    assert_eq!(state.max_concurrent, 2);
    assert_eq!(
        state
            .entries
            .values()
            .flat_map(|e| &e.attempts)
            .filter(|a| active(a))
            .count(),
        3
    );
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_concurrent_watchers_admit_only_one_change_head() {
    let (temp, store) = fixture();
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let path = temp.path().to_path_buf();
        let repository = store.repository.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let other = Store::open(&path, &repository).unwrap();
            barrier.wait();
            match select(&other, &change(1, 1, false), None, 2) {
                Ok(Action::Dispatch(_)) => 1,
                Ok(Action::Skip(_)) => 0,
                Err(error)
                    if error.chain().any(|e| {
                        e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
                    }) =>
                {
                    0
                }
                result => panic!("unexpected concurrent admission: {result:?}"),
            }
        }));
    }
    barrier.wait();
    assert_eq!(
        handles.into_iter().map(|h| h.join().unwrap()).sum::<u8>(),
        1
    );
    assert_eq!(store.load().unwrap().entries["PR-1"].attempts.len(), 1);
}

// trace:TASK-1993.acb96f0d | ai:claude
#[test]
fn task1993_stale_notice_retry_is_idempotent_and_preserves_reader_state() {
    let (temp, store) = fixture();
    let c = change(1, 1, true);
    let Action::Notify(notice) = select(&store, &c, None, 2).unwrap() else {
        panic!("missing notice")
    };
    assert!(store.load().unwrap().entries[&c.key()].attempts.is_empty());
    let mailbox = aida_core::mailbox::local_mailbox_dir(temp.path());
    std::fs::create_dir(&mailbox).unwrap();
    let shared_directory_mode = 0o775;
    std::fs::set_permissions(
        &mailbox,
        std::fs::Permissions::from_mode(shared_directory_mode),
    )
    .unwrap();
    deliver(temp.path(), &notice).unwrap();
    let path = aida_core::mailbox::local_mailbox_dir(temp.path())
        .join(format!("{}.json", notice.message.id));
    let mut archived = notice.message.clone();
    archived.archived = true;
    std::fs::write(&path, serde_json::to_vec(&archived).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
    // Simulate a crash after delivery but before persisting sent=true.
    let Action::Notify(retried) = select(&store, &c, None, 2).unwrap() else {
        panic!("pending delivery lost")
    };
    deliver(temp.path(), &retried).unwrap();
    let kept: aida_core::mailbox::Message =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(kept.archived);
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
    store
        .transaction(&c.key(), |state| {
            state
                .entries
                .get_mut(&c.key())
                .unwrap()
                .notices
                .get_mut(&c.head)
                .unwrap()
                .sent = true;
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        select(&store, &c, None, 2).unwrap(),
        Action::Skip(_)
    ));
}

// trace:TASK-1993.acb96f0d | ai:claude
#[test]
fn task1993_notification_payload_drift_refuses_delivery() {
    let (_temp, store) = fixture();
    let c = change(1, 1, true);
    select(&store, &c, None, 2).unwrap();
    store
        .transaction(&c.key(), |state| {
            state
                .entries
                .get_mut(&c.key())
                .unwrap()
                .notices
                .get_mut(&c.head)
                .unwrap()
                .message
                .from = "advisor".into();
            Ok(())
        })
        .unwrap();
    assert!(select(&store, &c, None, 2).is_err());
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_missing_corrupt_and_unsafe_state_refuse_reinitialization() {
    use std::os::unix::fs::symlink;
    let (_temp, store) = fixture();
    select(&store, &change(1, 1, false), None, 2).unwrap();
    let path = store.dir.path().join(STATE);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(store.load().is_err());
    std::fs::write(&path, b"{\"version\":999}").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.load().is_err());
    std::fs::remove_file(&path).unwrap();
    let outside = store.dir.path().join("outside");
    std::fs::write(&outside, &bytes).unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(store.load().is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::hard_link(&outside, &path).unwrap();
    assert!(store.load().is_err());
    std::fs::remove_file(&outside).unwrap();
    assert!(
        store.load().is_ok(),
        "the surviving singly linked regular state is valid"
    );
}

// trace:TASK-1993.ac4fdc2a | ai:claude
#[test]
fn task1993_strict_discovery_handles_gitlab_and_refuses_unknown_evidence() {
    let mut row = serde_json::json!({"iid": 4, "state": "opened", "draft": false,
        "sha": "a".repeat(40), "target_branch": "release/2", "author": {"username": "writer"}});
    let parsed = forge::parse_change(&row, true).unwrap().unwrap();
    assert_eq!(parsed.key(), "MR-4");
    // The change's own target branch is the base evidence (not origin/HEAD).
    assert_eq!(parsed.base, "release/2");
    for bad in [serde_json::Value::Null, "".into(), "--upload-pack=x".into()] {
        let mut unknown = row.clone();
        unknown["target_branch"] = bad;
        assert!(
            forge::parse_change(&unknown, true).is_err(),
            "unknown base must refuse"
        );
    }
    row["draft"] = true.into();
    assert!(forge::parse_change(&row, true).unwrap().is_none());
    row["draft"] = false.into();
    row["sha"] = "--help".into();
    assert!(forge::parse_change(&row, true).is_err());
    row.as_object_mut().unwrap().remove("draft");
    assert!(forge::parse_change(&row, true).is_err());
}

// Spawn the production child boundary in another test process, then hold its
// queue-work executable at a barrier while inspecting its persisted receipt.
// trace:TASK-1993 | ai:codex
fn process_dispatch_barrier(
    root: &Path,
    repo: &forge::Repository,
    change: &forge::Change,
    at_barrier: impl FnOnce(),
) {
    let store = Store::open(root, &repo.identity).unwrap();
    let attempt = dispatch(select(&store, change, Some("claude".into()), 2).unwrap());
    let ticket = root.join(".aida/task1993-process-ticket");
    std::fs::write(&ticket, format!("{}:{}", change.key(), attempt.token)).unwrap();
    let program = root.parent().unwrap().join("bin/queue-fixture");
    crate::test_exec::write_executable(
        &program,
        r#"#!/usr/bin/python3
import json, os, pathlib, sys, time
root = pathlib.Path.cwd()
state = json.loads((root / '.aida/review-watch/state.json').read_text())
key = sys.argv[3]
attempt = state['entries'][key]['attempts'][0]
assert attempt['phase'] == 'running'
assert attempt['identity']['pid'] == os.getppid()
assert attempt['identity']['start'] and attempt['identity']['boot']
assert sys.argv[1:] == ['queue', 'work', key, '--role', 'reviewer', '--no-human', '--fresh', '--vendor', 'claude']
for name in os.environ:
    assert not name.startswith(('AIDA_FROM_PR_', 'AIDA_AGENT_GATE_'))
    assert not name.startswith('AIDA_REVIEW_') or name in ['AIDA_REVIEW_WATCH_HEAD', 'AIDA_REVIEW_ROUND']
for name in ['GH_REPO', 'GLAB_REPO', 'GITLAB_REPO', 'GIT_DIR', 'GIT_WORK_TREE', 'GIT_COMMON_DIR', 'GIT_INDEX_FILE', 'GIT_NAMESPACE', 'GIT_CONFIG_COUNT', 'AIDA_GRADED_REVIEW_CONTEXT']:
    assert name not in os.environ, name
assert os.environ['AIDA_REVIEW_WATCH_HEAD'] == attempt['head']
assert os.environ['AIDA_REVIEW_ROUND'] == '1'
assert os.environ['GH_HOST'] in ['github.com', 'gitlab.example.test']
assert os.environ.get('AIDA_SESSION_GRANT')
# The dispatcher records this child before relying on it.
# trace:TASK-1993 | ai:claude
deadline = time.monotonic() + 10
while True:
    attempt = json.loads((root / '.aida/review-watch/state.json').read_text())['entries'][key]['attempts'][0]
    if 'worker' in attempt:
        break
    assert attempt.get('spawning'), attempt
    assert time.monotonic() < deadline, 'worker identity never recorded'
    time.sleep(0.01)
assert attempt['worker']['pid'] == os.getpid() and attempt['worker']['start']
(root / 'queue-ready').write_text(str(os.getppid()))
deadline = time.monotonic() + 15
while not (root / 'queue-release').exists():
    assert time.monotonic() < deadline, 'process barrier timed out'
    time.sleep(0.01)
"#,
    );
    let mut command = Command::new(crate::aida_bin::current_executable_path().unwrap());
    command.current_dir(root).args([
        "--exact", "--nocapture", "--test-threads=1",
        "review_watch::tests::task1993_live_discovery_probes_both_forges_and_refuses_moving_or_unknown_heads",
    ]);
    for name in [
        "AIDA_REVIEW_VERDICT_FILE",
        "AIDA_REVIEW_ROUND",
        "AIDA_AGENT_GATE_NAME",
        "AIDA_AGENT_GATE_ROLE",
        "AIDA_FROM_PR_REVIEW",
        "AIDA_FROM_PR_NUMBER",
        "AIDA_FROM_PR_HEAD_SHA",
        "AIDA_GRADED_REVIEW_CONTEXT",
        "GH_REPO",
        "GLAB_REPO",
        "GITLAB_REPO",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
    ] {
        command.env(name, "unrelated-parent-context");
    }
    let mut child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !root.join("queue-ready").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("dispatcher exited before barrier: {status}");
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("queue barrier was never reached");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let state = store.load().unwrap();
    let receipt = &state.entries[&change.key()].attempts[0];
    assert_eq!(receipt.phase, Phase::Running);
    assert_eq!(receipt.identity.as_ref().unwrap().pid, child.id());
    assert!(matches!(
        select(&store, change, None, 2).unwrap(),
        Action::Skip(_)
    ));
    at_barrier();
    std::fs::write(root.join("queue-release"), "continue").unwrap();
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("dispatcher did not complete");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(child.wait().unwrap().success());
    assert_eq!(
        store.load().unwrap().entries[&change.key()].attempts[0].phase,
        Phase::Completed
    );
    std::fs::remove_file(ticket).unwrap();
}

// Exercise the production discovery/probe argv against fake forge CLIs and
// real local Git refs, rather than returning a preclassified overlap boolean.
// trace:TASK-1993.ac4fdc2a | ai:claude
// trace:TASK-1993.ac9ef854 | ai:claude
// trace:TASK-1993.acb96f0d | ai:claude
// trace:TASK-1993.acab7994 | ai:claude
#[test]
fn task1993_live_discovery_probes_both_forges_and_refuses_moving_or_unknown_heads() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if let Some((cwd, ticket)) = std::env::current_dir().ok().and_then(|cwd| {
        std::fs::read_to_string(cwd.join(".aida/task1993-process-ticket"))
            .ok()
            .map(|ticket| (cwd, ticket))
    }) {
        let repo = forge::Repository::load(&cwd).unwrap();
        child_with_program(
            &cwd,
            &repo,
            &ticket,
            &cwd.parent().unwrap().join("bin/queue-fixture"),
        )
        .unwrap();
        return;
    }
    // The isolated child may inherit another fixture's deleted cwd from
    // the parent harness, even under --test-threads=1. Its parent's unique
    // TMPDIR lives until this child exits; restore there between forge cases.
    // trace:STORY-2325 trace:BUG-1994 | ai:codex
    let cwd = std::env::temp_dir();
    std::env::set_current_dir(&cwd).unwrap();
    for gitlab in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let hub = temp.path().join("hub.git");
        let bin = temp.path().join("bin");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&bin).unwrap();
        let git_run = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("/usr/bin/git")
                .args(crate::test_git::git_command().get_args())
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().into()
        };
        git_run(
            temp.path(),
            &["init", "-q", "--bare", hub.to_str().unwrap()],
        );
        git_run(&root, &["init", "-q", "-b", "main"]);
        git_run(&root, &["config", "user.name", "fixture"]);
        git_run(&root, &["config", "user.email", "fixture@test"]);
        std::fs::write(root.join("own.rs"), "initial").unwrap();
        git_run(&root, &["add", "."]);
        git_run(&root, &["commit", "-q", "-m", "initial"]);
        git_run(&root, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(root.join("own.rs"), "feature").unwrap();
        git_run(&root, &["commit", "-qam", "feature"]);
        let head = git_run(&root, &["rev-parse", "HEAD"]);
        git_run(&root, &["checkout", "-q", "main"]);
        std::fs::write(root.join("other.rs"), "main advance").unwrap();
        git_run(&root, &["add", "."]);
        git_run(&root, &["commit", "-q", "-m", "unrelated main advance"]);
        git_run(&root, &["remote", "add", "origin", hub.to_str().unwrap()]);
        git_run(
            &root,
            &[
                "push",
                "-q",
                "origin",
                "main",
                "feature:refs/pull/1/head",
                "feature:refs/merge-requests/1/head",
            ],
        );
        git_run(
            &root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        let origin = if gitlab {
            "https://gitlab.example.test/group/sub/repo.git"
        } else {
            "https://github.com/owner/repo.git"
        };
        let row = if gitlab {
            serde_json::json!({"iid":1,"state":"opened","draft":false,"sha":head,"source_branch":"feature","target_branch":"main","author":{"username":"writer"}})
        } else {
            serde_json::json!({"number":1,"state":"OPEN","isDraft":false,"headRefOid":head,"headRefName":"feature","baseRefName":"main","author":{"login":"writer"},"statusCheckRollup":[{"status":"IN_PROGRESS"}]})
        };
        let list = temp.path().join("list.json");
        let view = temp.path().join("view.json");
        std::fs::write(&list, serde_json::to_vec(&vec![&row]).unwrap()).unwrap();
        std::fs::write(&view, serde_json::to_vec(&row).unwrap()).unwrap();
        let q = |p: &Path| crate::sh_single_quote(&p.to_string_lossy());
        // Every Git argv is logged so the credential test can inspect it; an
        // origin-url file overrides the reported origin. trace:TASK-1993 | ai:claude
        crate::test_exec::write_executable(&bin.join("git"), &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{tmp}/argv.log'\nif [ \"$1 $2 $3\" = 'remote get-url origin' ]; then if [ -f '{tmp}/origin-url' ]; then cat '{tmp}/origin-url'; else printf '%s\\n' '{origin}'; fi; exit 0; fi\nif [ \"$1\" = fetch ]; then shift 5; exec /usr/bin/git -c maintenance.auto=false -c gc.auto=0 fetch --no-write-fetch-head --no-tags -- '{hub}' \"$@\"; fi\nif [ -f '{tmp}/bad-count' ] && [ \"$1\" = rev-list ]; then echo not-a-count; exit 0; fi\nexec /usr/bin/git -c maintenance.auto=false -c gc.auto=0 \"$@\"\n", hub = q(&hub), tmp = q(temp.path())));
        let script = if gitlab {
            format!("#!/bin/sh\n[ \"$GITLAB_HOST\" = gitlab.example.test ] || exit 81\n[ \"$1 $2 $3\" = 'api -X GET' ] || exit 82\ncase \"$4\" in projects/group%2Fsub%2Frepo/merge_requests) cat '{}' ;; projects/group%2Fsub%2Frepo/merge_requests/1) cat '{}' ;; *) exit 83 ;; esac\n", q(&list), q(&view))
        } else {
            format!("#!/bin/sh\n[ \"$GH_HOST\" = github.com ] || exit 81\n[ \"$1\" = pr ] || exit 82\ncase \"$2\" in list) cat '{}' ;; view) cat '{}' ;; update-branch) printf '%s\\n' \"$*\" >> '{}' ; echo 'merge conflict between base and head' >&2 ; exit 1 ;; *) exit 83 ;; esac\n", q(&list), q(&view), q(&temp.path().join("gh-update.log")))
        };
        crate::test_exec::write_executable(&bin.join(if gitlab { "glab" } else { "gh" }), &script);
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let mut env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
            &root,
            "advisor",
            &["reviewer"],
            &[
                ("PATH", Some(path.as_str())),
                ("HOME", Some(temp.path().to_str().unwrap())),
                ("AIDA_HOME", Some(temp.path().to_str().unwrap())),
                ("GH_REPO", Some("wrong/repo")),
                ("GLAB_REPO", Some("wrong/repo")),
                ("AIDA_BIN", None),
                ("AIDA_AGENT_CMD", None),
            ],
        );
        // HOME is pinned by the same held environment guard. Reissue this
        // fixture's parent in that final home before testing the real runner.
        let parent = crate::gate::seat_authority::test_support::mint_grant_for(
            &root,
            crate::test_env::HERMETIC_TEST_USER,
            "advisor",
            &["reviewer"],
        );
        env.set_key(crate::gate::seat_authority::GRANT_ENV, &parent); // trace:TASK-1993 | ai:claude
        let repo = forge::Repository::load(&root).unwrap();
        let mut changes = repo.discover(&root).unwrap();
        assert_eq!(changes.len(), 1);
        assert!(changes[0].overlap.is_none());
        repo.probe(&root, &mut changes[0]).unwrap();
        assert_eq!(
            changes[0].overlap,
            Some(false),
            "a stale non-overlapping head remains reviewable"
        );
        // Base evidence is the change's own target branch: the same head
        // overlaps a release branch that touched its file.
        // trace:TASK-1993 | ai:claude
        // Forge-independent checks run once, in the GitHub pass.
        if !gitlab {
            git_run(&root, &["checkout", "-q", "-b", "release", "main~1"]);
            std::fs::write(root.join("own.rs"), "release fix").unwrap();
            git_run(&root, &["commit", "-qam", "release fix"]);
            git_run(&root, &["push", "-q", "origin", "release"]);
            git_run(&root, &["checkout", "-q", "main"]);
            changes[0].base = "release".into();
            repo.probe(&root, &mut changes[0]).unwrap();
            assert_eq!(
                changes[0].overlap,
                Some(true),
                "probe ignored the change's base branch"
            );
            // The release branch rewrote the file the head also rewrote: the
            // probe reports that the base no longer merges cleanly, the
            // evidence `[review] stale_base = "refuse-on-conflict"` refuses
            // on. It is judged only for an overlapping head.
            // trace:STORY-2821 | ai:claude
            assert_eq!(changes[0].conflict, Some(true));
            changes[0].base = "main".into();
            repo.probe(&root, &mut changes[0]).unwrap();
            assert_eq!(changes[0].overlap, Some(false));
            assert_eq!(changes[0].conflict, None);
        }
        // A credentialed origin never reaches git argv (BUG-2181): the probe
        // fetches by remote name through the credential gate.
        // trace:TASK-1993 | ai:claude
        if !gitlab {
            let secret = "SECRET-TOKEN-1993";
            std::fs::write(
                temp.path().join("origin-url"),
                format!("https://oauth2:{secret}@github.com/owner/repo.git\n"),
            )
            .unwrap();
            let credentialed = forge::Repository::load(&root).unwrap();
            assert_eq!(credentialed.identity, repo.identity);
            std::fs::write(temp.path().join("argv.log"), "").unwrap();
            let mut probed = changes[0].clone();
            credentialed.probe(&root, &mut probed).unwrap();
            let argv = std::fs::read_to_string(temp.path().join("argv.log")).unwrap();
            assert!(
                argv.contains("fetch --no-write-fetch-head --no-tags -- origin"),
                "{argv}"
            );
            assert!(
                !argv.contains(secret),
                "credential leaked into git argv: {argv}"
            );
            std::fs::remove_file(temp.path().join("origin-url")).unwrap();
        }
        assert_eq!(repo.change(&root, 1).unwrap().head, head);
        // The reviewer launch boundary: outside a watch launch it is inert;
        // inside one it revalidates head and reservation before any review.
        // trace:TASK-1993 | ai:claude
        if !gitlab {
            assert!(reviewer_launch_prompt(&root, 1, "P").unwrap().is_none());
            env.set_key(WATCH_HEAD, &head);
            let refused = reviewer_launch_prompt(&root, 1, "P").unwrap_err();
            assert!(
                format!("{refused:#}").contains("missing watcher reservation"),
                "{refused:#}"
            );
            env.set_key(WATCH_HEAD, "f".repeat(40));
            let refused = reviewer_launch_prompt(&root, 1, "P").unwrap_err();
            assert!(
                format!("{refused:#}").contains("head changed"),
                "{refused:#}"
            );
            env.unset_key(WATCH_HEAD);
        }
        // Pause after selection, before the production reservation child runs.
        // trace:BUG-2650 | ai:codex
        let store = Store::open(&root, &repo.identity).unwrap();
        let key = changes[0].key();
        let selected = dispatch(select(&store, &changes[0], None, 2).unwrap());
        use clap::Parser;
        #[derive(Parser)]
        struct WatchCli {
            #[command(flatten)]
            args: ReviewWatchArgs,
        }
        let control = |argv: &[&str]| {
            let args =
                WatchCli::try_parse_from(std::iter::once("watch").chain(argv.iter().copied()))?;
            super::run_with_program(&args.args, &root, None)
        };
        assert!(control(&["pause", "--reason", "too long", "--for", "86401"]).is_err());
        assert!(control(&["pause", "--reason", "   "]).is_err());
        env.set_key(crate::gate::seat_authority::GRANT_ENV, "invalid-grant");
        let error = control(&["pause", "--reason", "cutover fixture"]).unwrap_err();
        assert!(error.to_string().contains("requires an advisor grant"));
        assert!(store.dir.read("pause.json").unwrap().is_none());
        // A VALID grant for a non-advisor seat is refused through the real
        // control path, for pause and for resume, and writes nothing. The
        // grant is asserted Valid first, so the refusal can only come from the
        // `grant.seat == "advisor"` guard in review_watch_pause::actor: delete
        // that guard and these pause/resume calls succeed, failing this test.
        // trace:BUG-2650 | ai:claude
        let seat_grants: Vec<(&str, String)> = ["implementer", "reviewer"]
            .into_iter()
            .map(|seat| {
                let grant = crate::gate::seat_authority::test_support::mint_grant_for(
                    &root,
                    crate::test_env::HERMETIC_TEST_USER,
                    seat,
                    &[],
                );
                (seat, grant)
            })
            .collect();
        let refuse_as =
            |env: &mut crate::test_env::AmbientGuard, seat: &str, grant: &str, argv: &[&str]| {
                env.set_key(crate::gate::seat_authority::GRANT_ENV, grant);
                assert!(
                    matches!(
                        crate::gate::seat_authority::grant_check(&root),
                        crate::gate::seat_authority::GrantCheck::Valid(ref g) if g.seat == seat
                    ),
                    "fixture {seat} grant must validate so only the seat guard can refuse"
                );
                let error = format!("{:#}", control(argv).unwrap_err());
                assert!(
                    error.contains("requires an advisor grant"),
                    "{seat} {argv:?}: {error}"
                );
            };
        for (seat, grant) in &seat_grants {
            refuse_as(
                &mut env,
                seat,
                grant,
                &["pause", "--reason", "seat fixture"],
            );
            assert!(
                store.dir.read("pause.json").unwrap().is_none(),
                "{seat} pause wrote a record"
            );
        }
        env.set_key(crate::gate::seat_authority::GRANT_ENV, &parent);
        control(&["pause", "--reason", "cutover fixture"]).unwrap();
        let paused_journal = store.dir.read("pause.json").unwrap().unwrap();
        for (seat, grant) in &seat_grants {
            refuse_as(&mut env, seat, grant, &["resume"]);
            assert_eq!(
                store.dir.read("pause.json").unwrap().unwrap(),
                paused_journal,
                "{seat} resume changed the pause record"
            );
        }
        assert!(
            pause::check_launch(&store).is_err(),
            "pause must still hold"
        );
        env.set_key(crate::gate::seat_authority::GRANT_ENV, &parent);
        control(&["status"]).unwrap();
        let marker = root.join("unexpected-queue-spawn");
        let forbidden = bin.join("forbidden-queue");
        crate::test_exec::write_executable(
            &forbidden,
            "#!/bin/sh\ntouch unexpected-queue-spawn\nexit 5\n",
        );
        child_with_program(
            &root,
            &repo,
            &format!("{key}:{}", selected.token),
            &forbidden,
        )
        .unwrap();
        assert!(!marker.exists());
        let state = store.load().unwrap();
        let attempt = &state.entries[&key].attempts[0];
        assert_eq!(attempt.phase, Phase::Failed);
        assert!(!attempt.spawning);
        control(&["resume"]).unwrap();

        process_dispatch_barrier(&root, &repo, &changes[0], || {
            // Pause while a real queue child is running. The barrier must
            // still release it normally and retain its completion receipt.
            control(&[
                "pause",
                "--reason",
                "already running fixture",
                "--for",
                "60",
            ])
            .unwrap();

            env.set_key(WATCH_HEAD, &head);
            let prompt = reviewer_launch_prompt(&root, 1, "/aida-review --pr 1")
                .unwrap()
                .expect("a reserved watch launch gets the watch prompt");
            assert!(prompt.starts_with("/aida-review --pr 1"));
            assert!(prompt.contains("do not run Cargo"));
            assert!(prompt.contains("Never merge or update the branch"));
            env.unset_key(WATCH_HEAD);
        });
        control(&["resume"]).unwrap();
        std::fs::write(temp.path().join("bad-count"), "").unwrap();
        assert!(
            repo.probe(&root, &mut changes[0]).is_err(),
            "unknown count must never become zero behind"
        );
        std::fs::remove_file(temp.path().join("bad-count")).unwrap();
        changes[0].head = "f".repeat(40);
        assert!(
            repo.probe(&root, &mut changes[0]).is_err(),
            "moving head must not dispatch"
        );
        changes[0].head = head;
        // Renames must include their source in the overlap set.
        git_run(&root, &["checkout", "-q", "feature"]);
        git_run(&root, &["mv", "own.rs", "renamed.rs"]);
        git_run(&root, &["commit", "-qm", "rename feature path"]);
        let renamed_head = git_run(&root, &["rev-parse", "HEAD"]);
        git_run(
            &root,
            &[
                "push",
                "-q",
                "origin",
                "feature:refs/pull/1/head",
                "feature:refs/merge-requests/1/head",
            ],
        );
        git_run(&root, &["checkout", "-q", "main"]);
        let mut renamed_row = row.clone();
        renamed_row[if gitlab { "sha" } else { "headRefOid" }] = renamed_head.clone().into();
        std::fs::write(&list, serde_json::to_vec(&vec![&renamed_row]).unwrap()).unwrap();
        std::fs::write(&view, serde_json::to_vec(&renamed_row).unwrap()).unwrap();
        changes[0].head = renamed_head.clone();
        // A real queue-work process refusing (here a held reviewer lease) is
        // an observed exit: recorded terminally with the reason from its log.
        // trace:TASK-1993 | ai:claude
        {
            let store = Store::open(&root, &repo.identity).unwrap();
            let attempt = dispatch(select(&store, &changes[0], None, 2).unwrap());
            let key = changes[0].key();
            let logs = Directory::open(&store.dir.path().join("logs")).unwrap();
            logs.file(&format!("{key}-{}.log", attempt.token), true)
                .unwrap();
            let refusing = temp.path().join("bin/queue-refusing");
            crate::test_exec::write_executable(
                &refusing,
                r#"#!/bin/sh
for log in .aida/review-watch/logs/*.log; do echo "reviewer lease is already held by session 01a15dfa" >> "$log"; done
exit 3
"#,
            );
            let error =
                child_with_program(&root, &repo, &format!("{key}:{}", attempt.token), &refusing)
                    .unwrap_err();
            assert!(
                format!("{error:#}").contains("lease is already held"),
                "{error:#}"
            );
            let recorded = &store.load().unwrap().entries[&key].attempts[0];
            assert_eq!(recorded.phase, Phase::Failed);
            assert!(recorded
                .diagnostic
                .as_deref()
                .unwrap()
                .contains("lease is already held"));
            assert!(store
                .load()
                .unwrap()
                .entries
                .values()
                .flat_map(|e| &e.attempts)
                .all(|a| !active(a)));
        }
        std::fs::write(root.join("own.rs"), "overlapping main advance").unwrap();
        git_run(&root, &["commit", "-qam", "overlapping main advance"]);
        git_run(&root, &["push", "-q", "origin", "main"]);
        repo.probe(&root, &mut changes[0]).unwrap();
        assert_eq!(changes[0].overlap, Some(true));
        env.set_key(WATCH_HEAD, &renamed_head);
        assert!(
            reviewer_launch_prompt(&root, 1, "P").is_err(),
            "an overlap appearing before the vendor launch refuses the review"
        );
        env.unset_key(WATCH_HEAD);
        let args = ReviewWatchArgs {
            control: None,
            once: true,
            interval: 1,
            max_concurrent: Some(2),
            vendor: None,
            release: None,
            launch_reservation: None,
        };
        // The watcher resolves its real cwd through sanitized Git, not the
        // test-only ambient root used by authority helpers.
        std::env::set_current_dir(&root).unwrap();
        super::run(&args).unwrap();
        super::run(&args).unwrap();
        std::env::set_current_dir(&cwd).unwrap();
        let messages = aida_core::mailbox::read_local_messages(&root).unwrap();
        // The first pass notifies the author; the second, finding no live
        // session on the branch, runs the real `gh pr update-branch`, and the
        // conflict it reports routes the change to the advisor.
        // trace:BUG-2426 | ai:claude
        assert_eq!(
            messages.len(),
            2,
            "a stale-head notice, then one advisor routing: {messages:?}"
        );
        assert!(messages.iter().all(|m| m.from == "review-watch"));
        // GitLab has no update the watcher may run: the refusal is not
        // transient, so the second pass routes it without a retry.
        let routed = if gitlab {
            "MR-1 behind `main` with overlap; the watcher could not update it"
        } else {
            "PR-1 behind `main` with overlap; update-branch conflicts"
        };
        assert!(
            messages.iter().any(
                |m| m.to == aida_core::mailbox::Recipient::Agent("advisor".into())
                    && m.subject.as_deref() == Some(routed)
            ),
            "{messages:?}"
        );
        if !gitlab {
            let update_log = std::fs::read_to_string(temp.path().join("gh-update.log")).unwrap();
            assert_eq!(
                update_log.trim(),
                "pr update-branch 1 --repo github.com/owner/repo"
            );
        }
        let skipped = skipped_changes(&root);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(
            skipped[0].2.contains("routed to the advisor"),
            "{skipped:?}"
        );
        assert!(
            git_run(
                &root,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/aida/review-watch/"
                ]
            )
            .is_empty(),
            "private probe refs must be cleaned"
        );
    }
}

// trace:TASK-1993.ac4fdc2a | ai:claude
#[test]
fn task1993_review_subcommand_parser_enforces_bounded_settings() {
    use clap::Parser;
    let parsed = crate::review_cmd::ReviewArgs::try_parse_from([
        "review", "watch", "--once", "--vendor", "claude",
    ])
    .unwrap();
    let Some(crate::ReviewCommand::Watch(args)) = parsed.cmd else {
        panic!("watch was not routed through the review registry")
    };
    assert!(args.once);
    assert_eq!(args.max_concurrent, None);
    assert_eq!(args.vendor.as_deref(), Some("claude"));
    assert!(crate::review_cmd::ReviewArgs::try_parse_from([
        "review",
        "watch",
        "--max-concurrent",
        "9"
    ])
    .is_err());
    assert!(
        crate::review_cmd::ReviewArgs::try_parse_from(["review", "watch", "--interval", "0"])
            .is_err()
    );
}

// trace:TASK-1993 | ai:codex
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_existing_and_mixed_review_rounds_share_the_cap() {
    let (temp, store) = fixture();
    let path = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir(&path).unwrap();
    let record = |head: u64| serde_json::json!({"reviewed_sha": format!("{head:040x}"), "recorded_by":"manual-reviewer", "verdict":"request-changes"});
    let write = |value: serde_json::Value| {
        let file = path.join("PR-1.json");
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    write(record(1));
    assert!(matches!(
        select(&store, &change(1, 1, false), None, 2).unwrap(),
        Action::Skip(_)
    ));
    let second = dispatch(select(&store, &change(1, 2, false), None, 2).unwrap());
    store
        .transition("PR-1", &second.token, Phase::Running)
        .unwrap();
    assert_eq!(store.round_for("PR-1", &second).unwrap(), 2);
    // A manual/drain second round lands before queue/vendor launch.
    let mut two = record(3);
    two["rounds"] = serde_json::json!([record(1)]);
    write(two);
    assert!(store.round_for("PR-1", &second).is_err());
    store
        .transition("PR-1", &second.token, Phase::Failed)
        .unwrap();
    let Action::Skip(reason) = select(&store, &change(1, 4, false), None, 2).unwrap() else {
        panic!("third review dispatched");
    };
    assert!(reason.contains("2-round"));
    // A fresh watcher also sees both historical rounds.
    let reopened = Store::open(temp.path(), &store.repository).unwrap();
    assert!(matches!(
        select(&reopened, &change(1, 5, false), None, 2).unwrap(),
        Action::Skip(_)
    ));
    let mut prior = record(7);
    prior["rounds"] = serde_json::json!([record(6)]);
    let file = path.join("PR-2.json");
    std::fs::write(&file, serde_json::to_vec(&prior).unwrap()).unwrap();
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        select(&reopened, &change(2, 8, false), None, 2).unwrap(),
        Action::Skip(_)
    ));
    assert!(!reopened.load().unwrap().entries.contains_key("PR-2"));
}

// trace:TASK-1993 | ai:codex
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_history_deduplicates_archives_and_refuses_unsafe_evidence() {
    let (temp, store) = fixture();
    let verdicts = temp.path().join(".aida/review-verdicts");
    let archive = verdicts.join("PR-1");
    std::fs::create_dir_all(&archive).unwrap();
    let body = serde_json::to_vec(&serde_json::json!({"reviewed_sha":"a".repeat(40), "recorded_by":"reviewer", "verdict":"approved"})).unwrap();
    for file in [
        verdicts.join("PR-1.json"),
        archive.join(format!("{}.json", "a".repeat(40))),
    ] {
        std::fs::write(&file, &body).unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_eq!(store.history("PR-1").unwrap().keys.len(), 1);
    std::fs::remove_file(verdicts.join("PR-1.json")).unwrap();
    assert_eq!(store.history("PR-1").unwrap().keys.len(), 1);
    std::fs::rename(&archive, verdicts.join("kept")).unwrap();
    std::os::unix::fs::symlink(verdicts.join("kept"), &archive).unwrap();
    assert!(store.history("PR-1").is_err());
}

// trace:TASK-1993 | ai:codex
// trace:TASK-1993.acb96f0d | ai:claude
#[test]
fn task1993_file_directory_collisions_are_stale_overlap() {
    let paths = |names: &[&str]| names.iter().map(|s| s.to_string()).collect();
    assert!(forge::paths_overlap(
        &paths(&["config"]),
        &paths(&["config/settings"])
    ));
    assert!(forge::paths_overlap(
        &paths(&["config/settings"]),
        &paths(&["config"])
    ));
    assert!(!forge::paths_overlap(
        &paths(&["config"]),
        &paths(&["config-backup/settings"])
    ));
}

// trace:TASK-1993 | ai:codex
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_canonical_history_permissions_and_reset_preserve_consumed_rounds() {
    let (temp, store) = fixture();
    // Directory search bits model the canonical layout, not executable fixtures.
    let shared_directory_mode = 0o775;
    std::fs::set_permissions(
        temp.path().join(".aida"),
        std::fs::Permissions::from_mode(shared_directory_mode),
    )
    .unwrap();
    let store = Store::open(temp.path(), &store.repository).unwrap();
    let verdicts = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir(&verdicts).unwrap();
    std::fs::set_permissions(
        &verdicts,
        std::fs::Permissions::from_mode(shared_directory_mode),
    )
    .unwrap();
    let path = verdicts.join("PR-1.json");
    let body = |head: u64| {
        serde_json::json!({"reviewed_sha": format!("{head:040x}"),
        "recorded_by":"manual-reviewer", "verdict":"request-changes"})
        .to_string()
    };
    for mode in [0o644, 0o664] {
        crate::gate::review_verdict::write_verdict_atomic(&path, &body(1)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(store.history("PR-1").unwrap().keys.len(), 1);
    }
    // Current-only legacy evidence has no archive. Production admission must
    // persist it before the ordinary queue-work reset deletes this file.
    let second = change(1, 2, false);
    let attempt = dispatch(select(&store, &second, None, 2).unwrap());
    assert_eq!(store.retained("PR-1").unwrap().len(), 1);
    crate::queue_cmd::clear_standalone_reviewer_verdict(&path);
    assert!(!path.exists());
    execute_reservation(
        &store,
        "PR-1",
        &attempt.token,
        |a| {
            assert_eq!(store.round_for("PR-1", a)?, 2);
            Ok(())
        },
        |_| {
            crate::gate::review_verdict::write_verdict_atomic(&path, &body(2))?;
            Ok(())
        },
    )
    .unwrap();
    let reopened = Store::open(temp.path(), &store.repository).unwrap();
    let Action::Skip(reason) = select(&reopened, &change(1, 3, false), None, 2).unwrap() else {
        panic!("third head bypassed the historical two-round cap after verdict reset")
    };
    assert!(reason.contains("2-round"));
    // Canonical history accepts ordinary writer modes; runtime state stays private.
    std::fs::set_permissions(
        store.dir.path().join(STATE),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(store.load().is_err());
}

// trace:TASK-1993 | ai:codex
// trace:TASK-1993.ac4fdc2a | ai:claude
#[test]
fn task1993_initial_root_ignores_ambient_git_routing() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let requested = temp.path().join("requested");
    let other = temp.path().join("other");
    for root in [&requested, &other] {
        std::fs::create_dir(root).unwrap();
        assert!(Command::new("/usr/bin/git")
            .args(crate::test_git::git_command().get_args())
            .args(["init", "-q"])
            .arg(root)
            .status()
            .unwrap()
            .success());
    }
    let mut env =
        crate::test_env::EnvVarsGuard::snapshot(&["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"]);
    env.set_key("GIT_DIR", other.join(".git"));
    env.set_key("GIT_WORK_TREE", &other);
    env.set_key("GIT_COMMON_DIR", other.join(".git"));
    assert_eq!(
        forge::main_root(&requested).unwrap(),
        requested.canonicalize().unwrap()
    );
    assert_ne!(
        forge::main_root(&requested).unwrap(),
        other.canonicalize().unwrap()
    );
}

// Queue work's deterministic refusals (STORY-281 stale-overlap bail, TASK-480
// intermediate-only gate, a reviewer lease already held, the launch-boundary
// revalidation) get one setup retry, then retain a terminal diagnostic while
// freeing capacity. A later head can still dispatch.
// trace:BUG-2450 | ai:codex
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn bug2450_observed_setup_refusals_retry_without_consuming_a_review() {
    for (id, refusal) in [
        (
            1,
            "refusing review: PR-1 is behind main and overlaps changed files (STORY-281)",
        ),
        (
            2,
            "refusing review: PR-2 contains only intermediate commits (TASK-480)",
        ),
        (
            3,
            "reviewer lease for PR-3 is already held by session 01a15dfa",
        ),
        (
            4,
            "review-watch head changed before reviewer launch; no review started",
        ),
        // trace:BUG-2498 | ai:codex
        (
            5,
            "branch `pr-5` is held by worktree /worktrees/aida-pr-5 before pickup setup",
        ),
    ] {
        let (_temp, store) = fixture();
        let c = change(id, 1, false);
        let attempt = dispatch(select(&store, &c, None, 1).unwrap());
        let error = execute_reservation(
            &store,
            &c.key(),
            &attempt.token,
            |_| Ok(()),
            |_| anyhow::bail!("queue work exited exit status: 1: {refusal}"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(refusal));
        let recorded = &store.load().unwrap().entries[&c.key()].attempts[0];
        assert_eq!(recorded.phase, Phase::Failed);
        assert!(recorded.diagnostic.as_deref().unwrap().contains(refusal));
        let retried = dispatch(select(&store, &c, None, 1).unwrap());
        assert_ne!(retried.token, attempt.token);
        execute_reservation(
            &store,
            &c.key(),
            &retried.token,
            |_| Ok(()),
            |_| anyhow::bail!("persistent setup refusal: {refusal}"),
        )
        .unwrap_err();
        // Re-read durable state on every tick: no unlimited relaunch loop.
        for _ in 0..10 {
            assert!(
                matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason)
                if reason.contains("persistent setup refusal") && reason.contains("--release"))
            );
        }
        // The single global slot is free again for another change...
        let other = dispatch(select(&store, &change(id + 10, 1, false), None, 1).unwrap());
        complete(&store, &change(id + 10, 1, false), &other);
        // ...and a later head of the refused change dispatches.
        dispatch(select(&store, &change(id, 2, false), None, 1).unwrap());
    }
}

// A released old checkout must not leave the current head parked after its
// first setup refusal. The ordinary single retry can start its reviewer.
// trace:BUG-2498 | ai:codex
pub(crate) fn bug2498_review_worktree_release_allows_one_watch_setup_retry(
    head: &str,
    mut pickup: impl FnMut() -> Result<()>,
    release: impl FnOnce(),
) {
    let (_temp, store) = fixture();
    let mut c = change(2457, 1, false);
    c.head = head.to_string();
    let first = dispatch(select(&store, &c, None, 1).unwrap());
    execute_reservation(&store, &c.key(), &first.token, |_| Ok(()), |_| pickup()).unwrap_err();
    release();
    let retry = dispatch(select(&store, &c, None, 1).unwrap());
    assert!(retry.setup_retry);
    assert_ne!(first.token, retry.token);
    execute_reservation(&store, &c.key(), &retry.token, |_| Ok(()), |_| pickup()).unwrap();
    assert_eq!(
        store.load().unwrap().entries[&c.key()]
            .attempts
            .last()
            .unwrap()
            .phase,
        Phase::Completed
    );
    assert!(matches!(
        select(&store, &c, None, 1).unwrap(),
        Action::Skip(_)
    ));
}

// A refused receipt is tried again for 90 s before the slot is freed.
// trace:BUG-2863 | ai:codex
fn bug2863_refused_until_the_limit(store: &Store, key: &str, token: &str) {
    for _ in 0..2 {
        let held = advance(store, key, token).unwrap().unwrap();
        assert!(held.contains("completion receipt refused"), "{held}");
    }
    let move_first_error = |seconds| {
        store
            .transaction(key, |state| {
                let a = attempt_mut(state, key, token).unwrap();
                let first = &mut a.settle.as_mut().unwrap().first_error_at;
                *first = first.map(|at| at + chrono::Duration::seconds(seconds));
                Ok(())
            })
            .unwrap();
    };
    // The clock went back by an hour: the 90 s start again, they are not over.
    move_first_error(3600);
    assert!(advance(store, key, token).unwrap().is_some());
    move_first_error(-90);
    assert!(advance(store, key, token).unwrap().is_none());
}

// Exercise the production supersede transition, with a bound pre-spawn lease.
// trace:BUG-2498 | ai:codex
pub(crate) fn bug2498_confirm_superseded(root: &Path, lease: &crate::SessionLease) {
    let (_temp, mut store) = fixture();
    store.root = root.to_path_buf();
    let mut c = change(2457, 1, false);
    c.head = lease.pr_head_sha.clone().unwrap();
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    // Capture a real retained child before reaping; an invented PID is
    // correctly Unknown under the process-identity admission policy.
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let dead = Identity::child(&child).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!dead.alive());
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
            a.phase = Phase::Running;
            a.identity = Some(Identity::current()?);
            a.spawning = true;
            a.worker = Some(Identity::current()?);
            Ok(())
        })
        .unwrap();
    store.record_reviewer(&c.key(), &c.head, None).unwrap();
    assert_eq!(
        store.load().unwrap().entries[&c.key()].attempts[0].review_lease,
        Some(toml::to_string(lease).unwrap())
    );
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
            a.phase = Phase::Superseding;
            a.supersede = Some(Supersede {
                by: "f".repeat(40),
                requested_at: chrono::Utc::now(),
                term_at: None,
                kill_at: None,
                diagnostic: None,
            });
            a.identity = Some(Identity::current()?);
            a.worker = Some(dead.clone());
            a.reviewer = Some(dead.clone());
            a.spawning = true;
            a.reviewer_spawning = true;
            Ok(())
        })
        .unwrap();
    let live = store.load().unwrap().entries[&c.key()].attempts[0].clone();
    assert!(confirm(&live).is_err());
    assert!(!crate::ownership::reader::review_lease_ended(root, lease));
    store
        .transaction(&c.key(), |state| {
            attempt_mut(state, &c.key(), &attempt.token)
                .unwrap()
                .identity = Some(dead.clone());
            Ok(())
        })
        .unwrap();
    // A changed worker generation cannot borrow the stopped attempt's proof.
    let lease_path = crate::lease_path(root, &lease.id);
    let original = std::fs::read(&lease_path).unwrap();
    let mut replacement = lease.clone();
    replacement.active_pid = Some(std::process::id());
    std::fs::write(&lease_path, toml::to_string(&replacement).unwrap()).unwrap();
    let stopped = store.load().unwrap().entries[&c.key()].attempts[0].clone();
    bug2863_refused_until_the_limit(&store, &c.key(), &attempt.token);
    let terminal = store.load().unwrap().entries[&c.key()].attempts[0].clone();
    assert_eq!(terminal.phase, Phase::Superseded);
    assert!(!active(&terminal));
    assert!(terminal.review_lease.is_none());
    assert!(terminal
        .diagnostic
        .as_deref()
        .unwrap()
        .contains("completion receipt refused"));
    assert!(!crate::ownership::reader::review_lease_ended(
        root,
        &replacement
    ));
    assert!(!crate::ownership::reader::review_lease_ended(root, lease));
    // Corrupt persisted snapshots also release capacity after process exit,
    // without manufacturing completion evidence for the retained checkout.
    // trace:BUG-2498 | ai:codex
    store
        .transaction(&c.key(), |state| {
            let mut malformed = stopped.clone();
            malformed.review_lease = Some("invalid lease snapshot".into());
            *attempt_mut(state, &c.key(), &attempt.token).unwrap() = malformed;
            Ok(())
        })
        .unwrap();
    bug2863_refused_until_the_limit(&store, &c.key(), &attempt.token);
    let terminal = store.load().unwrap().entries[&c.key()].attempts[0].clone();
    assert_eq!(terminal.phase, Phase::Superseded);
    assert!(!active(&terminal));
    assert!(terminal.review_lease.is_none());
    assert!(terminal
        .diagnostic
        .as_deref()
        .unwrap()
        .contains("completion receipt refused"));
    assert!(!crate::ownership::reader::review_lease_ended(
        root,
        &replacement
    ));
    assert!(!crate::ownership::reader::review_lease_ended(root, lease));
    // A lost dispatcher must also publish the captured completion receipt.
    // trace:TASK-3777 | ai:codex
    store
        .transaction(&c.key(), |state| {
            let mut lost = stopped.clone();
            lost.phase = Phase::Running;
            lost.dispatcher = lost.identity.clone();
            lost.spawning = false;
            lost.reviewer_spawning = false;
            *attempt_mut(state, &c.key(), &attempt.token).unwrap() = lost;
            Ok(())
        })
        .unwrap();
    std::fs::write(&lease_path, original).unwrap();
    let mut state = store.load().unwrap();
    store.reconcile_lost_dispatchers(&mut state);
    assert_eq!(state.entries[&c.key()].attempts[0].phase, Phase::Exited);
    assert!(crate::ownership::reader::review_lease_ended(root, lease));
    // The supersession path can consume the same valid receipt idempotently.
    store
        .transaction(&c.key(), |state| {
            *attempt_mut(state, &c.key(), &attempt.token).unwrap() = stopped;
            Ok(())
        })
        .unwrap();
    assert!(advance(&store, &c.key(), &attempt.token).unwrap().is_none());
    assert_eq!(
        store.load().unwrap().entries[&c.key()].attempts[0].phase,
        Phase::Superseded
    );
    assert!(crate::ownership::reader::review_lease_ended(root, lease));
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_state_stays_bounded_far_past_one_thousand_changes() {
    let (_temp, store) = fixture();
    // One live review holds the only slot; 1500 skipped changes
    // persist nothing.
    let live = change(1, 1, false);
    dispatch(select(&store, &live, None, 1).unwrap());
    for id in 2..=1500 {
        assert!(matches!(
            select(&store, &change(id, id, false), None, 1).unwrap(),
            Action::Skip(_)
        ));
    }
    assert_eq!(store.load().unwrap().entries.len(), 1);
    let open: BTreeSet<String> = ["PR-1".to_string()].into();
    assert_eq!(store.prune(&open).unwrap(), 0);
    // Reviewed changes that close are pruned; the live attempt survives even
    // when its change leaves the open set. One transaction seeds 1199
    // completed receipts so the test measures pruning, not fsync throughput.
    let (_temp, store) = fixture();
    let live = dispatch(select(&store, &change(1, 1, false), None, 2).unwrap());
    store
        .transition("PR-1", &live.token, Phase::Running)
        .unwrap();
    let me = Identity::current().unwrap();
    store
        .transaction("PR-1", |state| {
            for id in 2..=1200u64 {
                state.entries.insert(
                    format!("PR-{id}"),
                    Entry {
                        attempts: vec![Attempt {
                            review_lease: None,
                            admission_hub: None,
                            head: format!("{id:040x}"),
                            token: uuid::Uuid::new_v4().to_string(),
                            vendor: None,
                            phase: Phase::Completed,
                            identity: Some(me.clone()),
                            diagnostic: None,
                            dispatcher: None,
                            spawning: false,
                            worker: None,
                            reviewer_spawning: false,
                            setup_retry: false,
                            pickup: PickupRetry::default(),
                            retryable_fetch: false,
                            fetch_failures: 0,
                            no_verdict_attempts: 0,
                            no_verdict_retry_at: None,
                            reviewer: None,
                            pgid: None,
                            supersede: None,
                            settle: None,
                        }],
                        ..Default::default()
                    },
                );
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(store.load().unwrap().entries.len(), 1200);
    assert_eq!(
        store.prune(&BTreeSet::from(["PR-7".to_string()])).unwrap(),
        1198
    );
    assert_eq!(store.prune(&BTreeSet::new()).unwrap(), 1);
    let state = store.load().unwrap();
    assert_eq!(state.entries.keys().collect::<Vec<_>>(), ["PR-1"]);
    dispatch(select(&store, &change(5000, 1, false), None, 2).unwrap());
}

// The round is the ordinary one (TASK-1291): only verdicts that block done
// (the durable findings blocks) consume it, so an approval followed by main
// merges gets a round-1 full-sweep re-review, and two blocking rounds cap.
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_approved_head_merged_with_main_is_rereviewed_at_round_one() {
    let (temp, store) = fixture();
    let verdicts = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir(&verdicts).unwrap();
    let path = verdicts.join("PR-1.json");
    let head = |n: u64| format!("{n:040x}");
    write_verdict(&path, &verdict_json(&head(1), "approved"));
    let mut history = vec![verdict_json(&head(1), "approved")];
    for n in [2, 3] {
        let c = change(1, n, false);
        let a = dispatch(select(&store, &c, None, 2).unwrap());
        execute_reservation(
            &store,
            "PR-1",
            &a.token,
            |a| {
                assert_eq!(store.round_for("PR-1", a)?, 1, "approval consumed a round");
                Ok(())
            },
            |_| {
                let mut current = verdict_json(&c.head, "approved");
                current["rounds"] = serde_json::Value::Array(history.clone());
                write_verdict(&path, &current);
                Ok(())
            },
        )
        .unwrap();
        history.push(verdict_json(&c.head, "approved"));
    }
    assert_eq!(
        crate::queue_cmd::reviewer_prompt_for_round(1, 1).contains("ROUND 1 FULL-SWEEP"),
        true
    );
    // Blocking reviews advance the round and cap at two.
    for (n, expected) in [(4, 1), (5, 2)] {
        let c = change(1, n, false);
        let a = dispatch(select(&store, &c, None, 2).unwrap());
        execute_reservation(
            &store,
            "PR-1",
            &a.token,
            |a| {
                assert_eq!(store.round_for("PR-1", a)?, expected);
                Ok(())
            },
            |_| {
                let mut current = verdict_json(&c.head, "request-changes");
                current["rounds"] = serde_json::Value::Array(history.clone());
                write_verdict(&path, &current);
                Ok(())
            },
        )
        .unwrap();
        history.push(verdict_json(&c.head, "request-changes"));
    }
    let Action::Skip(reason) = select(&store, &change(1, 6, false), None, 2).unwrap() else {
        panic!("third blocking round dispatched");
    };
    assert!(reason.contains("2-round"));
}

// trace:TASK-1993.ac4fdc2a | ai:claude
#[test]
fn task1993_continuous_mode_continues_past_change_errors_and_stops_on_corrupt_state() {
    let (_temp, store) = fixture();
    let c = change(1, 1, true);
    select(&store, &c, None, 2).unwrap();
    store
        .transaction(&c.key(), |state| {
            let notice = state.entries.get_mut(&c.key()).unwrap();
            notice.notices.get_mut(&c.head).unwrap().message.from = "advisor".into();
            Ok(())
        })
        .unwrap();
    let drift = select(&store, &c, None, 2).unwrap_err();
    assert!(
        !stops_watcher(&drift),
        "one change's drift stopped the daemon"
    );
    // Other changes still dispatch.
    dispatch(select(&store, &change(2, 2, false), None, 2).unwrap());
    let path = store.dir.path().join(STATE);
    std::fs::write(&path, b"{\"version\":999}").unwrap();
    let corrupt = select(&store, &change(3, 3, false), None, 2).unwrap_err();
    assert!(
        stops_watcher(&corrupt),
        "corrupt state must stop the watcher"
    );
}

// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_capacity_refusal_names_holders_and_recovery() {
    let (_temp, store) = fixture();
    let a = dispatch(select(&store, &change(1, 1, false), None, 1).unwrap());
    let Action::Skip(reason) = select(&store, &change(2, 2, false), None, 1).unwrap() else {
        panic!("capacity exceeded");
    };
    for needle in [
        "PR-1 at",
        &a.token,
        "Reserved",
        "aida session leases --all",
        "review-watch/logs",
    ] {
        assert!(reason.contains(needle), "{needle} missing from {reason}");
    }
}

// S1 has no process signalling, merge, branch update or Cargo execution; the
// reviewer it launches is told the same.
// trace:TASK-1993.acab7994 | ai:claude
#[test]
fn task1993_watcher_never_signals_merges_or_runs_cargo() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    // Readiness and the commit CI reader too: the report names update and
    // ship commands for the advisor but never runs one. trace:TASK-1945 | ai:claude
    for file in [
        "review_watch.rs",
        "review_watch_forge.rs",
        "review_watch_ready.rs",
        "review_watch_notice.rs",
        "forge_commit_ci.rs",
        // The one sanctioned branch write: `gh pr update-branch` for a stale
        // head whose author is gone. Every other token stays forbidden there.
        // trace:BUG-2426 | ai:claude
        "review_watch_update.rs",
    ] {
        let text = std::fs::read_to_string(src.join(file)).unwrap();
        for forbidden in [
            "libc::kill",
            ".kill()",
            "killpg",
            "nix::sys::signal",
            "\"merge\"",
            "\"update-branch\"",
            "\"push\"",
            "\"rebase\"",
            "--override",
            "merge_change",
            "\"cargo\"",
            "\"ship\"",
            // trace:TASK-1993 | ai:claude
            "PR_SET_PDEATHSIG",
            "SIGTERM",
            "prctl",
            "pre_exec",
        ] {
            if file == "review_watch_update.rs" && forbidden == "\"update-branch\"" {
                continue;
            }
            assert!(!text.contains(forbidden), "{file} contains {forbidden}");
        }
    }
    for policy in ["do not run Cargo", "Never merge or update the branch"] {
        assert!(REVIEWER_POLICY.contains(policy));
    }
    assert!(!queue_args("PR-1", Some("claude"))
        .iter()
        .any(|a| a.contains("merge")));
}

// A dispatcher can exit before claiming its receipt: its grant refused
// (validate_child_delegation runs before the reservation branch), the store
// unusable (Store::open), or the claim timing out under lock contention. Any
// watcher, including one restarted after the spawning parent is gone, sees
// the recorded dispatcher is gone and frees the slot for local preclaim retry.
// trace:BUG-2518 | ai:codex
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_dispatcher_lost_before_claim_frees_its_reservation() {
    for trigger in [
        "error: the session grant expired; a reviewer seat cannot be delegated",
        "Error: unsafe review-watch directory .aida/review-watch",
        "Error: review-watch lock busy: PR-1.lock",
    ] {
        let (temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 1).unwrap());
        // This recovery is local and proves no claim or descendant ever started.
        assert!(attempt.admission_hub.is_none());
        assert!(attempt.unclaimed_before_spawn());
        // A real dispatcher process, identified while alive, then gone.
        let mut dispatcher = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let identity = Identity::of(dispatcher.id()).unwrap();
        assert!(identity.alive());
        store
            .transaction("PR-1", |state| {
                state.entries.get_mut("PR-1").unwrap().attempts[0].dispatcher =
                    Some(identity.clone());
                Ok(())
            })
            .unwrap();
        let logs = Directory::open(&store.dir.path().join("logs")).unwrap();
        let mut log = logs
            .file(&format!("PR-1-{}.log", attempt.token), true)
            .unwrap();
        writeln!(log, "{trigger}").unwrap();
        // While it lives the reservation holds the only slot.
        assert!(matches!(
            select(&store, &change(2, 2, false), None, 1).unwrap(),
            Action::Skip(_)
        ));
        dispatcher.kill().unwrap();
        dispatcher.wait().unwrap();
        assert!(!identity.alive());
        // A fresh watcher (no parent bookkeeping) reconciles and dispatches.
        let restarted = Store::open(temp.path(), &store.repository).unwrap();
        dispatch(select(&restarted, &change(2, 2, false), None, 1).unwrap());
        let recorded = &restarted.load().unwrap().entries["PR-1"].attempts[0];
        assert_eq!(recorded.phase, Phase::Failed);
        assert!(!active(recorded));
        assert!(
            recorded.diagnostic.as_deref().unwrap().contains(trigger),
            "{recorded:?}"
        );
        let diagnostic = recorded.diagnostic.clone();
        let Action::Skip(reason) = select(&restarted, &c, None, 1).unwrap() else {
            panic!("the other PR should hold the only slot");
        };
        assert!(reason.contains("global reviewer capacity"), "{reason}");
        assert_eq!(
            restarted.load().unwrap().entries["PR-1"].attempts[0].diagnostic,
            diagnostic
        );
        restarted.release("PR-2").unwrap();
        let retry = dispatch(select(&restarted, &c, None, 1).unwrap());
        assert_ne!(retry.token, attempt.token);
        assert_eq!(retry.head, attempt.head);
        let state = restarted.load().unwrap();
        let attempts = &state.entries["PR-1"].attempts;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].token, retry.token);
        assert!(active(&attempts[0]));
        let Action::Skip(reason) = select(&restarted, &change(2, 2, false), None, 1).unwrap()
        else {
            panic!("the readmitted head should hold the only slot");
        };
        assert!(reason.contains("global reviewer capacity"), "{reason}");
        assert!(log_tail(&restarted, &format!("PR-1-{}.log", attempt.token))
            .unwrap()
            .contains(trigger));
    }
    // The parent's own reaping records an observed early exit directly.
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    assert!(attempt.admission_hub.is_none());
    assert!(attempt.unclaimed_before_spawn());
    let logs = Directory::open(&store.dir.path().join("logs")).unwrap();
    let log_name = format!("PR-1-{}.log", attempt.token);
    let mut log = logs.file(&log_name, true).unwrap();
    writeln!(log, "grant refused before claim").unwrap();
    mark_unclaimed_exit(&store, "PR-1", &attempt.token, "exit status: 1").unwrap();
    let state = store.load().unwrap();
    let recorded = &state.entries["PR-1"].attempts[0];
    assert_eq!(recorded.phase, Phase::Failed);
    assert!(!active(recorded));
    let diagnostic = recorded.diagnostic.clone();
    assert!(diagnostic.as_deref().unwrap().contains("exit status: 1"));
    assert!(diagnostic
        .as_deref()
        .unwrap()
        .contains("grant refused before claim"));
    dispatch(select(&store, &change(2, 2, false), None, 1).unwrap());
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].diagnostic,
        diagnostic
    );
    store.release("PR-2").unwrap();
    let retry = dispatch(select(&store, &c, None, 1).unwrap());
    assert_ne!(retry.token, attempt.token);
    assert_eq!(retry.head, attempt.head);
    let state = store.load().unwrap();
    let attempts = &state.entries["PR-1"].attempts;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].token, retry.token);
    assert!(active(&attempts[0]));
    let Action::Skip(reason) = select(&store, &change(2, 2, false), None, 1).unwrap() else {
        panic!("the readmitted head should hold the only slot");
    };
    assert!(reason.contains("global reviewer capacity"), "{reason}");
    assert!(log_tail(&store, &log_name)
        .unwrap()
        .contains("grant refused before claim"));
}

// The triggers above really do leave the reservation unclaimed.
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_unclaimed_triggers_never_start_work() {
    let (temp, store) = fixture();
    let attempt = dispatch(select(&store, &change(1, 1, false), None, 2).unwrap());
    {
        let _held = store.dir.lock("PR-1.lock").unwrap();
        let other = Store::open(temp.path(), &store.repository).unwrap();
        assert!(execute_reservation(
            &other,
            "PR-1",
            &attempt.token,
            |_| panic!("preflight"),
            |_| panic!("work")
        )
        .is_err());
    }
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Reserved
    );
    // An unsafe watcher directory (here a symlink) makes Store::open refuse.
    let dir = temp.path().join(".aida/review-watch");
    let moved = temp.path().join("moved-review-watch");
    std::fs::rename(&dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dir).unwrap();
    assert!(Store::open(temp.path(), &store.repository).is_err());
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(&moved, &dir).unwrap();
}

// Rounds survive pruning: a draft toggle or close/reopen cannot reset the
// two-round cap, even for legacy current-only verdicts that queue work clears.
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_pruning_keeps_consumed_rounds() {
    let (temp, store) = fixture();
    let verdicts = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir(&verdicts).unwrap();
    let path = verdicts.join("PR-1.json");
    write_verdict(
        &path,
        &verdict_json(&format!("{:040x}", 1), "request-changes"),
    );
    let second = change(1, 2, false);
    let a = dispatch(select(&store, &second, None, 2).unwrap());
    crate::queue_cmd::clear_standalone_reviewer_verdict(&path);
    execute_reservation(
        &store,
        "PR-1",
        &a.token,
        |_| Ok(()),
        |_| {
            write_verdict(&path, &verdict_json(&second.head, "request-changes"));
            Ok(())
        },
    )
    .unwrap();
    // A later pass observes the second blocking verdict...
    assert!(matches!(
        select(&store, &second, None, 2).unwrap(),
        Action::Skip(_)
    ));
    // ...then queue work's reset clears it and the change leaves the open set.
    crate::queue_cmd::clear_standalone_reviewer_verdict(&path);
    store.prune(&BTreeSet::new()).unwrap();
    assert!(!store.load().unwrap().entries.contains_key("PR-1"));
    let Action::Skip(reason) = select(&store, &change(1, 3, false), None, 2).unwrap() else {
        panic!("a pruned change dispatched a third blocking round");
    };
    assert!(reason.contains("2-round"), "{reason}");
}

// The watch revalidation runs before the destructive verdict reset.
// trace:TASK-1993.ac9ef854 | ai:claude
#[test]
fn task1993_launch_revalidation_precedes_verdict_reset() {
    let source = include_str!("../queue_cmd/work.rs");
    let check = source
        .find("crate::review_watch::reviewer_launch_context(&project_root, *pr)?;")
        .expect("watch revalidation in handle_queue_work");
    let clear = source
        .find("clear_standalone_reviewer_verdict(verdict_path);")
        .expect("verdict reset in handle_queue_work");
    assert!(
        check < clear,
        "the verdict is cleared before the watch launch is revalidated"
    );
}

// A terminal receipt waits through lock contention like the claim does; one
// whose lock stays busy past the deadline leaves the attempt Running, and the
// next pass frees it once the dispatcher's exact process is gone.
// trace:TASK-1993.ac55aab8 | ai:claude
#[test]
fn task1993_terminal_receipt_lock_timeout_is_recovered_next_pass() {
    let hold = |store: &Store, millis: u64| {
        let lock = store.dir.lock("PR-1.lock").unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(millis));
            drop(lock);
        })
    };
    // Brief contention: the completion still lands.
    let (_temp, store) = fixture();
    let a = dispatch(select(&store, &change(1, 1, false), None, 1).unwrap());
    let mut holder = None;
    execute_reservation(
        &store,
        "PR-1",
        &a.token,
        |_| Ok(()),
        |_| {
            holder = Some(hold(&store, 400));
            Ok(())
        },
    )
    .unwrap();
    holder.unwrap().join().unwrap();
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Completed
    );
    // Contention past the deadline: the receipt is lost, the attempt stays
    // Running, and the slot is still held while the dispatcher lives.
    let (_temp, store) = fixture();
    let a = dispatch(select(&store, &change(1, 1, false), None, 1).unwrap());
    let mut holder = None;
    let lost = execute_reservation(
        &store,
        "PR-1",
        &a.token,
        |_| Ok(()),
        |_| {
            holder = Some(hold(&store, 2500));
            Ok(())
        },
    );
    assert!(lost.is_err(), "the completion should have timed out");
    holder.unwrap().join().unwrap();
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Running
    );
    assert!(matches!(
        select(&store, &change(2, 2, false), None, 1).unwrap(),
        Action::Skip(_)
    ));
    // The dispatcher then exits (here: its receipt names a process now gone).
    let mut gone = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let identity = Identity::of(gone.id()).unwrap();
    gone.kill().unwrap();
    gone.wait().unwrap();
    store
        .transaction("PR-1", |state| {
            state.entries.get_mut("PR-1").unwrap().attempts[0].identity = Some(identity.clone());
            Ok(())
        })
        .unwrap();
    dispatch(select(&store, &change(2, 2, false), None, 1).unwrap());
    let recorded = &store.load().unwrap().entries["PR-1"].attempts[0];
    assert_eq!(recorded.phase, Phase::Exited);
    assert!(
        recorded
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("after claiming"),
        "{recorded:?}"
    );
}

// Notices name the change's base. A pending notice recorded with the earlier
// default-branch wording keeps it (same ID, idempotent retry), and a sent one
// is never re-sent, so the wording change re-sends nothing.
// trace:TASK-1993.acb96f0d | ai:claude
#[test]
fn task1993_stale_notice_names_the_base_without_resending_old_notices() {
    let (_temp, store) = fixture();
    let mut c = change(1, 1, true);
    c.base = "release/2".into();
    let Action::Notify(notice) = select(&store, &c, None, 2).unwrap() else {
        panic!("missing notice");
    };
    assert!(
        notice.message.body.contains("`release/2`"),
        "{}",
        notice.message.body
    );
    assert!(!notice.message.body.contains("default branch"));
    // A notice pending from before the wording change is re-delivered as is.
    let old = change(2, 2, true);
    // Recorded before recipients were mapped: addressed to the forge login.
    // trace:TASK-1955 | ai:claude (TASK-1-410)
    let legacy = stale_message_for(&store.repository, "PR-2", &old, None, &old.author);
    assert_eq!(
        legacy.id,
        stale_message(&store.repository, "PR-2", &old, "advisor").id
    );
    for sent in [false, true] {
        store
            .transaction("PR-2", |state| {
                state
                    .entries
                    .entry("PR-2".into())
                    .or_default()
                    .notices
                    .insert(
                        old.head.clone(),
                        Notice {
                            message: legacy.clone(),
                            sent,
                        },
                    );
                Ok(())
            })
            .unwrap();
        match select(&store, &old, None, 2).unwrap() {
            Action::Notify(retry) if !sent => {
                assert_eq!(retry.message.body, legacy.body);
                assert_eq!(retry.message.id, legacy.id);
            }
            Action::Skip(reason) if sent => assert!(reason.contains("already notified")),
            other => panic!("unexpected action for sent={sent}: {other:?}"),
        }
    }
}

// The review is carried by the reviewer process queue work launches, which
// can outlive both queue work and the dispatcher. Real processes model the
// tree: the slot is held while the reviewer lives and freed once it exits,
// and a reviewer never recorded keeps the slot held, named as ambiguous.
// trace:TASK-1993.ac55aab8 | ai:claude
// trace:TASK-1993.ac1e5827 | ai:claude
#[cfg(unix)]
#[test]
fn task1993_orphaned_reviewer_keeps_its_slot_until_it_exits() {
    let temp = tempfile::tempdir().unwrap();
    let pid_of = |name: &str| -> u32 {
        let path = temp.path().join(name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            assert!(std::time::Instant::now() < deadline, "{name} never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let gone = |identity: &Identity| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while identity.alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "process {} did not exit",
                identity.pid
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let kill = |pid: u32| {
        assert!(Command::new("/bin/kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap()
            .success());
    };
    // dispatcher -> queue work -> reviewer, as real processes.
    let tree = temp.path().join("dispatcher");
    crate::test_exec::write_executable(
        &tree,
        &format!(
            "#!/bin/sh\nsh -c 'sleep 60 & echo $! > {dir}/reviewer; wait' & echo $! > {dir}/queue; wait\n",
            dir = temp.path().display()
        ),
    );
    // Read by sh, not executed: a child another test forks may still hold the
    // new file open for writing ("Text file busy"). trace:BUG-3078 | ai:claude
    let mut dispatcher = Command::new("/bin/sh").arg(&tree).spawn().unwrap();
    let dispatcher_id = Identity::of(dispatcher.id()).unwrap();
    let queue_id = Identity::of(pid_of("queue")).unwrap();
    let reviewer_id = Identity::of(pid_of("reviewer")).unwrap();
    let running = |store: &Store, reviewer: Option<Identity>| {
        let a = dispatch(select(store, &change(1, 1, false), None, 1).unwrap());
        store
            .transaction("PR-1", |state| {
                let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
                a.phase = Phase::Running;
                a.identity = Some(dispatcher_id.clone());
                a.spawning = true;
                a.worker = Some(queue_id.clone());
                a.reviewer_spawning = true;
                a.reviewer = reviewer.clone();
                Ok(())
            })
            .unwrap();
        a
    };
    let (_store_temp, store) = fixture();
    running(&store, Some(reviewer_id.clone()));
    // The dispatcher and queue work die; the reviewer is orphaned but alive.
    dispatcher.kill().unwrap();
    dispatcher.wait().unwrap();
    kill(queue_id.pid);
    gone(&dispatcher_id);
    gone(&queue_id);
    assert!(reviewer_id.alive());
    assert!(matches!(
        select(&store, &change(2, 2, false), None, 1).unwrap(),
        Action::Skip(_)
    ));
    assert!(matches!(
        select(&store, &change(1, 2, false), None, 1).unwrap(),
        Action::Skip(_)
    ));
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Running
    );
    // The reviewer exits: only now is the slot freed.
    kill(reviewer_id.pid);
    gone(&reviewer_id);
    dispatch(select(&store, &change(2, 2, false), None, 1).unwrap());
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Exited
    );
    // A reviewer marked spawning but never recorded stays held as ambiguous.
    let (_store_temp, store) = fixture();
    let a = running(&store, None);
    let Action::Skip(reason) = select(&store, &change(2, 2, false), None, 1).unwrap() else {
        panic!("an unrecorded reviewer freed its slot");
    };
    assert!(
        reason.contains(&a.token) && reason.contains("never recorded"),
        "{reason}"
    );
    assert!(
        reason.contains("no `queue work PR-1` or reviewer process for it remains"),
        "{reason}"
    );
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Running
    );
}

// Queue work records the reviewer it launches through the production spawn
// helper; outside a watch launch the helper is the ordinary blocking run.
// trace:TASK-1993.ac55aab8 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task1993_queue_work_records_the_reviewer_it_launches() {
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    dispatch(select(&store, &c, None, 2).unwrap());
    store
        .transaction("PR-1", |state| {
            let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
            a.phase = Phase::Running;
            a.identity = Some(Identity::current()?);
            a.spawning = true;
            Ok(())
        })
        .unwrap();
    LAUNCH.with(|l| *l.borrow_mut() = None);
    let exit = || Command::new("/bin/true");
    assert!(reviewer_status(&mut exit()).unwrap().success());
    assert!(store.load().unwrap().entries["PR-1"].attempts[0]
        .reviewer
        .is_none());
    LAUNCH.with(|l| {
        *l.borrow_mut() = Some((
            temp.path().to_path_buf(),
            store.repository.clone(),
            "PR-1".into(),
            c.head.clone(),
        ))
    });
    // Delay capture until the immediately-exiting reviewer is an unreaped
    // zombie, exercising startup refusal receipts rather than avoiding them.
    // trace:TASK-3365 | ai:codex
    let pid_file = temp.path().join("reviewer-pid");
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo $$ > \"$1\"; exit 0", "reviewer"])
        .arg(&pid_file);
    let status = reviewer_status_on_spawn(&mut cmd, |_| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let zombie = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| {
                    let pid = pid.trim().parse::<u32>().ok()?;
                    std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
                })
                .is_some_and(|stat| {
                    stat[stat.rfind(')').unwrap() + 1..]
                        .split_whitespace()
                        .next()
                        == Some("Z")
                });
            if zombie {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "reviewer did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    LAUNCH.with(|l| *l.borrow_mut() = None);
    assert!(status.unwrap().success());
    let attempt = &store.load().unwrap().entries["PR-1"].attempts[0];
    assert!(attempt.reviewer_spawning);
    let reviewer = attempt
        .reviewer
        .as_ref()
        .expect("reviewer identity recorded");
    assert_ne!(reviewer.pid, std::process::id());
    assert_eq!(
        attempt.worker.as_ref(),
        Some(&Identity::current().unwrap()),
        "queue work recorded itself"
    );
}

/// TASK-2064: a change keeps a notice only for its current head, so a run
/// of stale heads can no longer grow to the 256-notice cap.
// trace:TASK-1955 | ai:claude (TASK-2064)
#[test]
fn notices_are_kept_for_the_current_head_only() {
    let (_temp, store) = fixture();
    assert!(matches!(
        select(&store, &change(1, 1, true), None, 2).unwrap(),
        Action::Notify(_)
    ));
    assert!(matches!(
        select(&store, &change(1, 2, true), None, 2).unwrap(),
        Action::Notify(_)
    ));
    let state = store.load().unwrap();
    let heads: Vec<_> = state.entries["PR-1"].notices.keys().cloned().collect();
    assert_eq!(heads, vec![change(1, 2, true).head]);
}

/// PR-2789 note (b): strict history retains up to the configured round cap.
// trace:TASK-1955 | ai:claude (TASK-2064)
#[test]
fn retained_rounds_are_capped_on_write() {
    let (_temp, store) = fixture();
    let keys = (1..=20u64).map(|n| {
        crate::gate::review_verdict::RecordingKey(
            Some(format!("{n:040x}")),
            "reviewer seat".to_string(),
            "request-changes".to_string(),
            Vec::new(),
            true,
        )
    });
    store.retain("PR-1", keys, false).unwrap();
    assert_eq!(store.retained("PR-1").unwrap().len(), DEFAULT_MAX_ROUNDS);
}

/// TASK-2064: dispatcher logs no recorded attempt names are pruned.
// trace:TASK-1955 | ai:claude (TASK-2064)
#[test]
fn prune_removes_logs_no_attempt_names() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    let logs = Directory::open(&store.dir.path().join("logs")).unwrap();
    logs.file(&format!("PR-1-{}.log", attempt.token), true)
        .unwrap();
    logs.file("PR-9-00000000-0000-4000-8000-000000000000.log", true)
        .unwrap();
    store.prune(&BTreeSet::from(["PR-1".to_string()])).unwrap();
    let names: Vec<String> = std::fs::read_dir(logs.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![format!("PR-1-{}.log", attempt.token)]);
}

/// TASK-1-412: `--release` frees an exited head for a retry, and refuses
/// while a recorded process for the change is alive.
// trace:TASK-1955 | ai:claude (TASK-1-412)
#[test]
fn release_retries_an_exited_head_and_refuses_a_live_one() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    store
        .transaction("PR-1", |state| {
            let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
            a.phase = Phase::Exited;
            a.dispatcher = Some(Identity::current()?);
            Ok(())
        })
        .unwrap();
    let Action::Skip(reason) = select(&store, &c, None, 2).unwrap() else {
        panic!("an exited head is not relaunched")
    };
    assert!(
        reason.contains("aida review watch --release PR-1"),
        "{reason}"
    );
    assert!(
        store.release("PR-1").is_err(),
        "a live recorded process refuses the release"
    );
    store
        .transaction("PR-1", |state| {
            state.entries.get_mut("PR-1").unwrap().attempts[0].dispatcher = None;
            Ok(())
        })
        .unwrap();
    record_skip(&store, &c, Some(&reason)).unwrap();
    assert_eq!(skipped_changes(&store.root).len(), 1);
    assert_eq!(store.release("PR-1").unwrap().0, 1);
    assert!(skipped_changes(&store.root).is_empty());
    let again = dispatch(select(&store, &c, None, 2).unwrap());
    assert_ne!(again.token, attempt.token);
}

/// TASK-1-415: the reviewer launch reuses the launch queue work already
/// revalidated in this process; no forge or repository is consulted again.
// trace:TASK-1955 | ai:claude (TASK-1-415)
#[test]
fn second_launch_context_reuses_the_first_revalidation() {
    let temp = tempfile::tempdir().unwrap();
    let head = format!("{:040x}", 5);
    let _env = crate::test_env::EnvVarsGuard::apply(&[(WATCH_HEAD, Some(head.as_str()))]);
    LAUNCH.with(|launch| {
        *launch.borrow_mut() = Some((
            temp.path().to_path_buf(),
            "github:github.com/owner/repo".into(),
            "PR-5".into(),
            head.clone(),
        ))
    });
    // The temp dir is no repository: a fresh revalidation would fail.
    assert!(reviewer_launch_context(temp.path(), 5).unwrap());
    assert!(reviewer_launch_context(temp.path(), 6).is_err());
    LAUNCH.with(|launch| *launch.borrow_mut() = None);
}

/// TASK-1-413: probe refs whose prober is gone are swept; a live prober's
/// refs are kept.
// trace:TASK-1955 | ai:claude (TASK-1-413)
#[test]
fn leaked_probe_refs_are_swept_and_live_ones_kept() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "s",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    let me = std::process::id();
    let uuid = "0b7c6a52-1f3e-4c1d-9a7e-5d2f8c3b4a10";
    // A legacy pid-less UUID whose first group is all digits, equal to a
    // live pid: it must not read as that pid's probe (TASK-2121).
    let legacy_digits = format!("{me:08}-1f3e-4c1d-9a7e-5d2f8c3b4a10");
    let now = chrono::Utc::now().timestamp();
    let old = |name: &str| {
        git(&["update-ref", name, &head]);
        let path = root.join(git(&["rev-parse", "--git-path", name]));
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
    };
    let live_old = format!("refs/aida/review-watch/{me}-{uuid}/base");
    old(&live_old);
    old(&format!("refs/aida/review-watch/4000000001-{uuid}/base"));
    old("refs/aida/review-watch/0b7c6a52-1f3e-4c1d-9a7e-5d2f8c3b4a10/head");
    old(&format!("refs/aida/review-watch/{legacy_digits}/head"));
    old(&format!(
        "refs/aida/review-watch/4000000001-t{}-{uuid}/base",
        now - 3600
    ));
    // Fresh refs are kept whatever their pid says: a legacy one by its loose
    // ref mtime, a timestamped one from another pid namespace by its name.
    let fresh_legacy = "refs/aida/review-watch/1c2d3e4f-1f3e-4c1d-9a7e-5d2f8c3b4a10/head";
    let fresh_foreign = format!("refs/aida/review-watch/4000000001-t{now}-{uuid}/base");
    git(&["update-ref", fresh_legacy, &head]);
    git(&["update-ref", &fresh_foreign, &head]);

    assert_eq!(forge::sweep_probe_refs(root), 4);
    let mut left: Vec<String> = git(&[
        "for-each-ref",
        "--format=%(refname)",
        "refs/aida/review-watch/",
    ])
    .lines()
    .map(String::from)
    .collect();
    left.sort();
    let mut want = vec![live_old, fresh_legacy.to_string(), fresh_foreign];
    want.sort();
    assert_eq!(left, want);
}

/// TASK-2121: probe-name parsing never reads a legacy UUID's digit group as
/// a pid, and the current name carries its creation time.
// trace:TASK-1955 | ai:claude (TASK-2121)
#[test]
fn probe_ref_names_parse_pid_and_creation_time_only_from_their_own_shapes() {
    use forge::{parse_probe_name, ProbeName};
    let uuid = "0b7c6a52-1f3e-4c1d-9a7e-5d2f8c3b4a10";
    assert_eq!(
        parse_probe_name(&format!("42-t1700000000-{uuid}")),
        ProbeName {
            pid: Some(42),
            created: Some(1_700_000_000)
        }
    );
    assert_eq!(
        parse_probe_name(&format!("42-{uuid}")),
        ProbeName {
            pid: Some(42),
            created: None
        }
    );
    for legacy in [uuid, "12345678-1f3e-4c1d-9a7e-5d2f8c3b4a10", "42-live", "x"] {
        assert_eq!(
            parse_probe_name(legacy),
            ProbeName {
                pid: None,
                created: None
            },
            "{legacy}"
        );
    }
}

/// TASK-2176 (2): a probe ref dated in the future is not "young" forever; past
/// the pid check it is swept like any old timestamped ref.
// trace:TASK-1955 | ai:claude (TASK-2176)
#[test]
fn a_future_dated_probe_ref_is_not_kept_forever() {
    use forge::{probe_ref_in_use, ProbeName};
    let now = 1_800_000_000;
    let named = |created| ProbeName {
        pid: Some(1),
        created: Some(created),
    };
    let alive = |_| true;
    assert!(
        probe_ref_in_use(&named(now - 5), now, None, alive),
        "young ref kept"
    );
    assert!(
        probe_ref_in_use(&named(now), now, None, alive),
        "a ref made now is kept"
    );
    assert!(
        !probe_ref_in_use(&named(now - 3_600), now, None, alive),
        "old ref swept"
    );
    assert!(
        !probe_ref_in_use(&named(now + 86_400), now, None, alive),
        "a future-dated ref is swept"
    );
    // A future loose-ref mtime on a pid-less legacy ref is swept too.
    let legacy = ProbeName {
        pid: None,
        created: None,
    };
    assert!(!probe_ref_in_use(&legacy, now, Some(now + 86_400), alive));
    assert!(probe_ref_in_use(&legacy, now, Some(now - 1), alive));
}

/// TASK-1-410 / TASK-2109: a stale-head notice goes to the AIDA identity the
/// author's forge login names, in its stored spelling, and a pending notice
/// survives a roster change before it is sent.
// trace:TASK-1955 | ai:claude (TASK-2109)
#[test]
fn stale_notice_maps_the_forge_login_and_survives_a_roster_change() {
    let (temp, store) = fixture();
    let registry = temp.path().join(".aida-store").join("registry");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::write(
        registry.join("team.toml"),
        "[members]\nJoe = [\"advisor\"]\n",
    )
    .unwrap();
    let mut c = change(1, 1, true);
    c.author = "joe".into();
    let Action::Notify(notice) = select(&store, &c, None, 2).unwrap() else {
        panic!("missing notice")
    };
    assert_eq!(
        notice.message.to,
        aida_core::mailbox::Recipient::Agent("Joe".into())
    );

    // The roster drops Joe before the notice is sent: the pending notice is
    // still delivered as recorded, not refused as drifted.
    std::fs::remove_file(registry.join("team.toml")).unwrap();
    let Action::Notify(retry) = select(&store, &c, None, 2).unwrap() else {
        panic!("pending notice lost after a roster change")
    };
    assert_eq!(retry.message.id, notice.message.id);
    assert_eq!(retry.message.to, notice.message.to);

    // An unmapped login goes to the advisor.
    let mut stranger = change(2, 2, true);
    stranger.author = "octocat".into();
    let Action::Notify(n) = select(&store, &stranger, None, 2).unwrap() else {
        panic!("missing notice")
    };
    assert_eq!(
        n.message.to,
        aida_core::mailbox::Recipient::Agent("advisor".into())
    );
}

/// TASK-2118: a forge login registered only as an alias of an identity is
/// mailed at that identity's stored spelling, not at the alias.
// trace:TASK-1955 | ai:claude (TASK-2118)
#[test]
fn stale_notice_resolves_an_aliased_forge_login_to_its_canonical_identity() {
    let (temp, store) = fixture();
    let registry = temp.path().join(".aida-store").join("registry");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::write(
        registry.join("team.toml"),
        "[members]\nJoe = [\"advisor\"]\n",
    )
    .unwrap();
    std::fs::write(
        registry.join("aliases.toml"),
        "[aliases]\njoemooney = \"joe\"\n",
    )
    .unwrap();
    let mut c = change(1, 1, true);
    c.author = "joemooney".into();
    let Action::Notify(notice) = select(&store, &c, None, 2).unwrap() else {
        panic!("missing notice")
    };
    assert_eq!(
        notice.message.to,
        aida_core::mailbox::Recipient::Agent("Joe".into())
    );
}

// trace:BUG-2450 | ai:codex
#[test]
fn bug2450_a_started_or_ambiguous_reviewer_never_retries_the_same_head() {
    for recorded in [false, true] {
        let (_temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 1).unwrap());
        execute_reservation(
            &store,
            &c.key(),
            &attempt.token,
            |_| Ok(()),
            |_| {
                store.transaction(&c.key(), |state| {
                    let a = &mut state.entries.get_mut(&c.key()).unwrap().attempts[0];
                    a.reviewer_spawning = true;
                    if recorded {
                        a.reviewer = Some(Identity::current()?);
                    }
                    Ok(())
                })?;
                anyhow::bail!("reviewer exited without verdict")
            },
        )
        .unwrap_err();
        assert_eq!(
            store.load().unwrap().entries[&c.key()].attempts[0].phase,
            Phase::Exited
        );
        assert!(matches!(
            select(&store, &c, None, 1).unwrap(),
            Action::Skip(_)
        ));
    }
}

// trace:TASK-3112 | ai:codex
#[test]
fn task3112_repeated_preflight_and_spawn_failures_do_not_consume_setup_retry() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    for _ in 0..3 {
        let attempt = dispatch(select(&store, &c, None, 1).unwrap());
        assert!(!attempt.setup_retry);
        execute_reservation(
            &store,
            &c.key(),
            &attempt.token,
            |_| anyhow::bail!("temporary forge probe failure"),
            |_| panic!("preflight failed"),
        )
        .unwrap_err();
    }
    for _ in 0..3 {
        let attempt = dispatch(select(&store, &c, None, 1).unwrap());
        assert!(!attempt.setup_retry);
        mark_spawn_failed(&store, &c.key(), &attempt.token).unwrap();
    }
    assert!(!dispatch(select(&store, &c, None, 1).unwrap()).setup_retry);
}

// trace:TASK-3112 | ai:codex
#[test]
fn task3112_transient_preflight_preserves_pending_setup_retry() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let first = dispatch(select(&store, &c, None, 1).unwrap());
    execute_reservation(
        &store,
        &c.key(),
        &first.token,
        |_| Ok(()),
        |_| anyhow::bail!("first setup exit"),
    )
    .unwrap_err();
    for _ in 0..3 {
        let attempt = dispatch(select(&store, &c, None, 1).unwrap());
        assert!(attempt.setup_retry);
        execute_reservation(
            &store,
            &c.key(),
            &attempt.token,
            |_| anyhow::bail!("transient preflight"),
            |_| panic!("preflight failed"),
        )
        .unwrap_err();
    }
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    assert!(attempt.setup_retry);
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| Ok(()),
        |_| anyhow::bail!("second setup exit"),
    )
    .unwrap_err();
    assert!(
        matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason) if reason.contains("second setup exit"))
    );
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_review_fetch_retries_with_bounded_backoff() {
    let calls = std::cell::Cell::new(0);
    let pauses = std::cell::Cell::new(0);
    forge::retry_fetch(
        || {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                return Err(forge::FetchUnavailable("timeout".into()).into());
            }
            Ok(())
        },
        || pauses.set(pauses.get() + 1),
    )
    .unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(pauses.get(), 2);
    let error = forge::retry_fetch(|| Err(forge::FetchUnavailable("DNS".into()).into()), || {})
        .unwrap_err();
    assert!(error.downcast_ref::<forge::FetchUnavailable>().is_some());
    let calls = Cell::new(0);
    let error = forge::retry_fetch(
        || {
            calls.set(calls.get() + 1);
            anyhow::bail!("origin identity changed")
        },
        || panic!("trust refusal must not retry"),
    )
    .unwrap_err();
    assert_eq!(calls.get(), 1);
    assert!(error.downcast_ref::<forge::FetchUnavailable>().is_none());
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_review_exhausted_fetch_is_capped_per_head() {
    let (_temp, store) = fixture();
    let c = change(42, 1, false);
    for iteration in 0..3 {
        let attempt = dispatch(select(&store, &c, Some("claude".into()), 2).unwrap());
        if iteration > 0 {
            assert!(
                attempt.setup_retry,
                "a fetch failure must preserve a previously spent setup retry"
            );
        }
        store
            .transaction(&c.key(), |state| {
                let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
                // Even a reservation that inherited the ordinary setup retry
                // remains retryable when this was only an unavailable fetch.
                a.setup_retry = true;
                Ok(())
            })
            .unwrap();
        let result = execute_reservation(
            &store,
            &c.key(),
            &attempt.token,
            |_| Ok(()),
            |_| {
                store.transaction(&c.key(), |state| {
                    attempt_mut(state, &c.key(), &attempt.token)
                        .unwrap()
                        .retryable_fetch = true;
                    Ok(())
                })?;
                anyhow::bail!("fetch unavailable before reviewer spawn")
            },
        );
        assert!(result.is_err());
        let state = store.load().unwrap();
        let a = &state.entries[&c.key()].attempts[0];
        assert_eq!(a.phase, Phase::Failed);
        assert!(a.diagnostic.is_some(), "retain the failed read diagnostic");
        assert!(!active(a));
        assert_eq!(store.history(&c.key()).unwrap().blocking(), 0);
    }
    assert!(
        matches!(select(&store, &c, None, 2).unwrap(), Action::Skip(why) if why.contains("three dispatches"))
    );
    let next = change(42, 2, false);
    let attempt = dispatch(select(&store, &next, None, 2).unwrap());
    assert_eq!(
        attempt.fetch_failures, 0,
        "a new head starts a new bounded retry cycle"
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-418.ac8cff0f | ai:codex
#[test]
fn story2492_early_admission_error_frees_the_local_reservation() {
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    let mut attempt = dispatch(select(&store, &c, None, 2).unwrap());
    std::fs::write(
        temp.path().join(".aida/review-publisher.json"),
        "invalid publisher JSON",
    )
    .unwrap();
    assert!(reserve_dispatch(temp.path(), &store, "PR-1", &mut attempt).is_err());
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Failed
    );
    dispatch(select(&store, &c, None, 2).unwrap());
}

// trace:BUG-2471 | ai:codex
#[test]
fn bug2471_pickup_refusal_does_not_abort_this_tick_or_the_next() {
    let (_temp, store) = fixture();
    let refused = change(1, 1, false);
    let other = change(2, 2, false);
    let mut admitted = Vec::new();
    watch_changes(&store, vec![refused.clone(), other.clone()], |c| {
        let attempt = dispatch(select(&store, &c, None, 1)?);
        execute_reservation(
            &store,
            &c.key(),
            &attempt.token,
            |_| Ok(()),
            |_| {
                if c.id == refused.id {
                    anyhow::bail!("branch pr-1 is held by worktree");
                }
                admitted.push(c.key());
                Ok(())
            },
        )
    })
    .unwrap();
    assert_eq!(admitted, [other.key()]);
    let state = store.load().unwrap();
    let entry = &state.entries[&refused.key()];
    assert_eq!(entry.attempts[0].phase, Phase::Failed);
    assert!(entry.attempts[0]
        .diagnostic
        .as_deref()
        .unwrap()
        .contains("held by worktree"));
    assert!(entry
        .skipped
        .as_ref()
        .unwrap()
        .line
        .contains("held by worktree"));
    assert_eq!(
        state.entries[&other.key()].attempts[0].phase,
        Phase::Completed
    );

    // The next discovery tick can still admit new work.
    let later = change(3, 3, false);
    watch_changes(&store, vec![later.clone()], |c| {
        let attempt = dispatch(select(&store, &c, None, 1)?);
        complete(&store, &c, &attempt);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        store.load().unwrap().entries[&later.key()].attempts[0].phase,
        Phase::Completed
    );
}

// trace:BUG-2471 | ai:codex
#[test]
fn bug2471_busy_diagnostic_write_does_not_stop_the_pass() {
    let (_temp, store) = fixture();
    let mut held = Some(store.dir.lock("PR-1.lock").unwrap());
    let mut visited = Vec::new();
    watch_changes(
        &store,
        vec![change(1, 1, false), change(2, 2, false)],
        |c| {
            visited.push(c.key());
            if c.id == 1 {
                // Keep the change lock held throughout record_skip's retry
                // deadline, without a timing-dependent helper thread.
                anyhow::bail!("branch pr-1 is held by worktree");
            }
            drop(held.take());
            let attempt = dispatch(select(&store, &c, None, 1)?);
            complete(&store, &c, &attempt);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(visited, ["PR-1", "PR-2"]);
    let state = store.load().unwrap();
    assert!(!state.entries.contains_key("PR-1"));
    assert_eq!(state.entries["PR-2"].attempts[0].phase, Phase::Completed);
}

// trace:BUG-2471 | ai:codex
#[test]
fn bug2471_busy_error_precedes_global_state_context() {
    let (_temp, store) = fixture();
    let mut visited = Vec::new();
    watch_changes(
        &store,
        vec![change(1, 1, false), change(2, 2, false)],
        |c| {
            visited.push(c.key());
            if c.id == 1 {
                return Err(anyhow::Error::new(std::io::Error::from(
                    std::io::ErrorKind::WouldBlock,
                ))
                .context(GlobalState));
            }
            let attempt = dispatch(select(&store, &c, None, 1)?);
            complete(&store, &c, &attempt);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(visited, ["PR-1", "PR-2"]);
    assert_eq!(
        store.load().unwrap().entries["PR-2"].attempts[0].phase,
        Phase::Completed
    );
}

// trace:BUG-2471 | ai:codex
#[test]
fn bug2471_unusable_state_during_diagnostic_write_stops_the_pass() {
    let (_temp, store) = fixture();
    store.dir.write(STATE, b"invalid state").unwrap();
    let mut visited = Vec::new();
    let error = watch_changes(
        &store,
        vec![change(1, 1, false), change(2, 2, false)],
        |c| {
            visited.push(c.key());
            anyhow::bail!("branch pr-1 is held by worktree");
        },
    )
    .unwrap_err();
    assert!(stops_watcher(&error));
    assert!(format!("{error:#}").contains("invalid review-watch state"));
    assert_eq!(visited, ["PR-1"]);
}

// trace:BUG-2471 | ai:codex
#[test]
fn bug2471_unusable_state_stops_before_admitting_another_change() {
    let (_temp, store) = fixture();
    std::fs::write(store.dir.path().join(STATE), b"invalid state").unwrap();
    let mut visited = Vec::new();
    let error = watch_changes(
        &store,
        vec![change(1, 1, false), change(2, 2, false)],
        |c| {
            visited.push(c.key());
            select(&store, &c, None, 1).map(|_| ())
        },
    )
    .unwrap_err();
    assert!(stops_watcher(&error));
    assert_eq!(visited, ["PR-1"]);
}

// trace:TASK-3365 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_3365_fast_exiting_worker_is_recorded_and_releases_capacity() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| Ok(()),
        |_| {
            store.record_worker(&c.key(), &attempt.token, None)?;
            let mut child = Command::new("/bin/true").spawn()?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id()))?;
                if stat[stat.rfind(')').unwrap() + 1..]
                    .split_whitespace()
                    .next()
                    == Some("Z")
                {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "worker did not exit");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let identity = Identity::child(&child)?;
            store.record_worker(&c.key(), &attempt.token, Some(identity.clone()))?;
            child.wait()?;
            assert!(!identity.alive());
            assert!(store.load()?.entries[&c.key()].attempts[0].worker.is_some());
            Ok(())
        },
    )
    .unwrap();
    let state = store.load().unwrap();
    let recorded = &state.entries[&c.key()].attempts[0];
    assert_eq!(recorded.phase, Phase::Completed);
    assert!(!recorded.unrecorded_descendant());
    assert!(!active(recorded));
    dispatch(select(&store, &change(2, 2, false), None, 1).unwrap());
}

// trace:TASK-3472 | ai:codex
#[test]
fn review_watch_configurable_concurrency() {
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        watch: ReviewWatchArgs,
    }
    let temp = tempfile::tempdir().unwrap();
    let absent = Cli::try_parse_from(["watch"]).unwrap().watch;
    assert_eq!(absent.max_concurrent, None);
    assert_eq!(
        resolve_max_concurrent(temp.path(), absent.max_concurrent).unwrap(),
        2
    );
    std::fs::create_dir(temp.path().join(".aida")).unwrap();
    let path = temp.path().join(".aida/config.toml");
    std::fs::write(&path, "[review_watch]\nmax_concurrent = 4\n").unwrap();
    assert_eq!(
        resolve_max_concurrent(temp.path(), absent.max_concurrent).unwrap(),
        4
    );
    let explicit = Cli::try_parse_from(["watch", "--max-concurrent", "4"])
        .unwrap()
        .watch;
    assert_eq!(explicit.max_concurrent, Some(4));
    assert_eq!(resolve_max_concurrent(temp.path(), Some(8)).unwrap(), 8);
    assert!(Cli::try_parse_from(["watch", "--max-concurrent", "9"]).is_err());
    assert!(Cli::try_parse_from(["watch", "--max-concurrent", "0"]).is_err());
    for invalid in ["0", "9", "\"4\""] {
        std::fs::write(
            &path,
            format!("[review_watch]\nmax_concurrent = {invalid}\n"),
        )
        .unwrap();
        assert!(resolve_max_concurrent(temp.path(), None).is_err());
    }
    let (_temp, store) = fixture();
    for max in [1, 2, 4, 8] {
        let mut state = store.load().unwrap();
        state.max_concurrent = max;
        validate_state(&state, &state.repository).unwrap();
        state.max_concurrent = 9;
        assert!(validate_state(&state, &state.repository).is_err());
    }
}

// trace:TASK-3472 | ai:codex
#[test]
fn review_watch_four_reviews_share_persisted_capacity() {
    let (_temp, store) = fixture();
    for id in 1..=4 {
        dispatch(select(&store, &change(id, id, false), None, 4).unwrap());
    }
    let state = store.load().unwrap();
    assert_eq!(state.max_concurrent, 4);
    validate_state(&state, &state.repository).unwrap();
    assert!(matches!(
        select(&store, &change(5, 5, false), None, 4).unwrap(),
        Action::Skip(reason) if reason.contains("global reviewer capacity (4)")
    ));
}

// trace:BUG-2518 | ai:codex
#[test]
fn bug2518_no_verdict_backoff_cap_and_new_head() {
    bug_3143_retry(&change(1, 1, false).head, || Ok(()));
}

// trace:BUG-3143 | ai:codex
pub(crate) fn bug_3143_retry(head: &str, pickup: impl FnOnce() -> Result<()>) {
    let mut pickup = Some(pickup);
    for phase in [Phase::Exited, Phase::Completed] {
        let (_temp, store) = fixture();
        let mut c = change(2457, 1, false);
        c.head = head.to_string();
        let key = &c.key();
        // trace:BUG-3143 | ai:claude
        let left = store.root.join(".aida/review-left");
        std::fs::create_dir_all(&left).unwrap();
        let short = head.get(..12).unwrap_or(head);
        let copy = format!("{key}-{short}-draft-one.json");
        for name in [copy.as_str(), "PR-2457-ffffffffffff-draft-two.json"] {
            std::fs::write(left.join(name), "{}").unwrap();
        }
        // The third reviewer hands in, and nobody collects or copies it.
        let branch = crate::session_start::ReviewForge::GitHub.local_branch_for(2457);
        let checkout = crate::queue_cmd::default_review_checkouts(&store.root, &branch);
        let [checkout, _] = checkout.unwrap();
        let last = checkout.join(".aida/review-verdicts");
        let mut attempt = dispatch(select(&store, &c, None, 2).unwrap());
        let (dead, input, exited) = bug2703_review_process();
        drop(input);
        assert!(exited.join().unwrap().success());
        for count in 1..=3 {
            if count == 3 {
                std::fs::create_dir_all(last.join("draft-three")).unwrap();
                std::fs::write(last.join("draft-three/draft.json"), "{}").unwrap();
            }
            store
                .transaction(key, |state| {
                    let a = attempt_mut(state, key, &attempt.token).unwrap();
                    a.phase = phase.clone();
                    a.identity = Some(dead.clone());
                    a.diagnostic = Some("reviewer ended without recording".into());
                    Ok(())
                })
                .unwrap();
            let Action::Skip(reason) = select(&store, &c, None, 2).unwrap() else {
                panic!("retry must be delayed or capped");
            };
            if count == 3 {
                assert!(reason.contains("three review attempts"), "{reason}");
                assert!(
                    reason.contains("findings nobody recorded, unproven"),
                    "{reason}"
                );
                assert!(
                    reason.contains(&copy) && !reason.contains("draft-two"),
                    "{reason}"
                );
                std::fs::remove_dir_all(&checkout).unwrap();
                assert!(reason.contains(last.to_str().unwrap()), "{reason}");
                let blockers = service::retry_blockers(&store.root, &store.dir).unwrap();
                assert_eq!(blockers.len(), 1);
                assert!(blockers[0].contains("PR-2457:") && blockers[0].contains("reviewer ended"));
                assert!(no_verdict_blocker(
                    Some(&store.dir),
                    key,
                    &store.load().unwrap().entries[key].attempts[0]
                )
                .is_some());
                break;
            }
            assert!(reason.contains("retry after"), "{reason}");
            assert!(probe_unneeded_with_coverage(&store, &c, || None)
                .unwrap()
                .is_none());
            store
                .transaction(key, |state| {
                    attempt_mut(state, key, &attempt.token)
                        .unwrap()
                        .no_verdict_retry_at =
                        Some(chrono::Utc::now() - chrono::Duration::seconds(1));
                    Ok(())
                })
                .unwrap();
            let reopened = Store::open(&store.root, &store.load().unwrap().repository).unwrap();
            attempt = dispatch(select(&reopened, &c, None, 2).unwrap());
            if let Some(pickup) = pickup.take() {
                assert_eq!(attempt.pickup.pickup_retries, 0);
                execute_reservation(&reopened, key, &attempt.token, |_| Ok(()), |_| pickup())
                    .unwrap();
            }
            assert_eq!(attempt.no_verdict_attempts, count + 1);
        }
        let fresh = dispatch(select(&store, &change(2457, 2, false), None, 2).unwrap());
        assert_eq!(fresh.no_verdict_attempts, 0);
    }
}

// trace:BUG-2518 | ai:codex
#[test]
fn bug2518_retry_preserves_capacity_and_verdict_gates() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    store
        .transaction("PR-1", |state| {
            let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
            a.phase = Phase::Exited;
            a.no_verdict_retry_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
            a.reviewer_spawning = true;
            Ok(())
        })
        .unwrap();
    assert!(
        matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason)
        if reason.contains("unfinished review processes"))
    );
    store
        .transaction("PR-1", |state| {
            attempt_mut(state, "PR-1", &attempt.token)
                .unwrap()
                .reviewer_spawning = false;
            Ok(())
        })
        .unwrap();
    let other = change(2, 2, false);
    let held = dispatch(select(&store, &other, None, 1).unwrap());
    for _ in 0..3 {
        assert!(
            matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason)
            if reason.contains("global reviewer capacity"))
        );
        assert_eq!(
            store.load().unwrap().entries["PR-1"].attempts[0].no_verdict_attempts,
            1
        );
    }
    store
        .transaction("PR-2", |state| {
            attempt_mut(state, "PR-2", &held.token).unwrap().phase = Phase::Failed;
            Ok(())
        })
        .unwrap();
    let retried = dispatch(select(&store, &c, None, 1).unwrap());
    assert_eq!(retried.no_verdict_attempts, 2);
    let verdicts = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
    write_verdict(
        &verdicts.path().join("PR-1.json"),
        &verdict_json(&c.head, "approved"),
    );
    store
        .transaction("PR-1", |state| {
            attempt_mut(state, "PR-1", &retried.token).unwrap().phase = Phase::Exited;
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        select(&store, &c, None, 1).unwrap(),
        Action::Skip(_)
    ));
    assert!(probe_unneeded_with_coverage(&store, &c, || None)
        .unwrap()
        .is_some());
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].no_verdict_attempts,
        2
    );
}

// trace:STORY-2705 | ai:codex
#[test]
fn story2705_parked_merge_head_is_unreserved_then_admitted_once_after_lease_ends() {
    let (temp, store) = fixture();
    let old = change(1, 1, false);
    let verdicts = temp.path().join(".aida/review-verdicts");
    std::fs::create_dir_all(&verdicts).unwrap();
    write_verdict(
        &verdicts.join("PR-1.json"),
        &verdict_json(&old.head, "request-changes"),
    );
    let merge_head = change(1, 2, false);
    let reason = "deferred: implementer lane live (host-two, lease-one)";
    for _ in 0..2 {
        record_skip(&store, &merge_head, Some(reason)).unwrap();
        let state = store.load().unwrap();
        let entry = &state.entries["PR-1"];
        assert!(entry.attempts.is_empty());
        assert_eq!(entry.skipped.as_ref().unwrap().line, reason);
        assert_eq!(skipped_changes(temp.path()).len(), 1);
    }
    // No live lease remains: the ordinary admission path reviews this exact
    // head once, even if its only commit since the refusal was a merge.
    record_skip(&store, &merge_head, None).unwrap();
    assert!(skipped_changes(temp.path()).is_empty());
    let attempt = dispatch(select(&store, &merge_head, None, 2).unwrap());
    assert_eq!(attempt.head, merge_head.head);
    assert!(matches!(
        select(&store, &merge_head, None, 2).unwrap(),
        Action::Skip(_)
    ));
    assert_eq!(store.load().unwrap().entries["PR-1"].attempts.len(), 1);
}

// trace:BUG-2518 | ai:codex
#[test]
fn bug2518_local_preclaim_exits_preserve_started_attempt_budget() {
    for recover in [false, true] {
        let (_temp, store) = fixture();
        let c = change(1, 1, false);
        let mut attempt = dispatch(select(&store, &c, None, 2).unwrap());
        for started in 1..=3 {
            // Complete an actual claimed review without publishing a verdict.
            complete(&store, &c, &attempt);
            // The fixture claimed in this test process; model its reaped exit.
            store
                .transaction("PR-1", |state| {
                    let mut dead = Identity::current()?;
                    dead.boot = "previous-boot".into();
                    attempt_mut(state, "PR-1", &attempt.token).unwrap().identity = Some(dead);
                    Ok(())
                })
                .unwrap();
            let Action::Skip(reason) = select(&store, &c, None, 2).unwrap() else {
                panic!("started attempt must back off or exhaust");
            };
            if started == 3 {
                assert!(reason.contains("three review attempts"), "{reason}");
                assert_eq!(
                    service::retry_blockers(&store.root, &store.dir)
                        .unwrap()
                        .len(),
                    1
                );
                break;
            }
            assert!(reason.contains("retry after"), "{reason}");
            store
                .transaction("PR-1", |state| {
                    attempt_mut(state, "PR-1", &attempt.token)
                        .unwrap()
                        .no_verdict_retry_at =
                        Some(chrono::Utc::now() - chrono::Duration::seconds(1));
                    Ok(())
                })
                .unwrap();
            for _ in 0..4 {
                attempt = dispatch(select(&store, &c, None, 2).unwrap());
                assert_eq!(attempt.no_verdict_attempts, started + 1);
                assert!(attempt.admission_hub.is_none());
                if recover {
                    store
                        .transaction("PR-1", |state| {
                            let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
                            let mut dead = Identity::current()?;
                            dead.boot = "previous-boot".into();
                            a.dispatcher = Some(dead);
                            store.reconcile_lost_dispatchers(state);
                            Ok(())
                        })
                        .unwrap();
                } else {
                    mark_unclaimed_exit(&store, "PR-1", &attempt.token, "grant refused").unwrap();
                }
                let saved = store.load().unwrap().entries["PR-1"].attempts[0].clone();
                assert_eq!(saved.phase, Phase::Failed);
                assert_eq!(saved.no_verdict_attempts, started + 1);
                assert!(service::retry_blockers(&store.root, &store.dir)
                    .unwrap()
                    .is_empty());
            }
            attempt = dispatch(select(&store, &c, None, 2).unwrap());
            assert_eq!(attempt.no_verdict_attempts, started + 1);
        }
    }
}

// trace:BUG-2518 | ai:codex
#[test]
fn bug2518_local_recovery_retains_live_and_ambiguous_process_gates() {
    for mode in 0..5 {
        let (_temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        store
            .transaction("PR-1", |state| {
                let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
                let mut dead = Identity::current()?;
                dead.boot = "previous-boot".into();
                a.dispatcher = Some(dead);
                match mode {
                    0 => a.dispatcher = Some(Identity::current()?),
                    1 => a.spawning = true,
                    2 => a.reviewer_spawning = true,
                    3 => a.worker = Some(Identity::current()?),
                    _ => a.reviewer = Some(Identity::current()?),
                }
                store.reconcile_lost_dispatchers(state);
                Ok(())
            })
            .unwrap();
        let phase = store.load().unwrap().entries["PR-1"].attempts[0]
            .phase
            .clone();
        assert_eq!(
            phase,
            if mode == 0 {
                Phase::Reserved
            } else {
                Phase::Exited
            }
        );
        if mode != 0 {
            assert!(matches!(
                select(&store, &c, None, 2).unwrap(),
                Action::Skip(_)
            ));
        }
    }
}

// A reaped dispatcher alone cannot prove that an unrecorded descendant never
// started. Exercise the direct exit path as well as PID-based recovery above.
// trace:BUG-2518 | ai:codex
#[test]
fn bug2518_local_reaped_exit_retains_ambiguous_descendant_gates() {
    for mode in 0..4 {
        let (_temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        store
            .transaction("PR-1", |state| {
                let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
                assert!(a.admission_hub.is_none());
                match mode {
                    0 => a.spawning = true,
                    1 => a.reviewer_spawning = true,
                    2 => a.worker = Some(Identity::current()?),
                    _ => a.reviewer = Some(Identity::current()?),
                }
                Ok(())
            })
            .unwrap();
        mark_unclaimed_exit(&store, "PR-1", &attempt.token, "grant refused").unwrap();
        assert_eq!(
            store.load().unwrap().entries["PR-1"].attempts[0].phase,
            Phase::Exited
        );
        assert!(matches!(
            select(&store, &c, None, 2).unwrap(),
            Action::Skip(_)
        ));
    }
}

// trace:BUG-2521 | ai:codex
#[test]
fn bug2521_waiting_backoff_cap_and_new_head() {
    for phase in [Phase::Exited, Phase::Completed] {
        let (_temp, store) = fixture();
        let c = change(1, 1, false);
        let mut attempt = dispatch(select(&store, &c, None, 2).unwrap());
        let verdicts = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
        write_verdict(
            &verdicts.path().join("PR-1.json"),
            &verdict_json(&c.head, "WAITING"),
        );
        let (dead, input, exited) = bug2703_review_process();
        drop(input);
        assert!(exited.join().unwrap().success());
        for count in 1..=3 {
            store
                .transaction("PR-1", |state| {
                    let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
                    a.phase = phase.clone();
                    a.identity = Some(dead.clone());
                    a.diagnostic = Some("reviewer ended without recording".into());
                    Ok(())
                })
                .unwrap();
            let Action::Skip(reason) = select(&store, &c, None, 2).unwrap() else {
                panic!("retry must be delayed or capped");
            };
            if count == 3 {
                assert!(reason.contains("three review attempts"), "{reason}");
                let blockers = service::retry_blockers(&store.root, &store.dir).unwrap();
                assert_eq!(blockers.len(), 1);
                assert!(blockers[0].contains("PR-1:") && blockers[0].contains("reviewer ended"));
                assert!(no_verdict_blocker(
                    Some(&store.dir),
                    "PR-1",
                    &store.load().unwrap().entries["PR-1"].attempts[0]
                )
                .is_some());
                break;
            }
            assert!(reason.contains("retry after"), "{reason}");
            let deadline = store.load().unwrap().entries["PR-1"].attempts[0]
                .no_verdict_retry_at
                .unwrap();
            assert!((deadline - chrono::Utc::now()).num_seconds() >= 1190);
            assert!(probe_unneeded_with_coverage(&store, &c, || None)
                .unwrap()
                .is_none());
            store
                .transaction("PR-1", |state| {
                    attempt_mut(state, "PR-1", &attempt.token)
                        .unwrap()
                        .no_verdict_retry_at =
                        Some(chrono::Utc::now() - chrono::Duration::seconds(1));
                    Ok(())
                })
                .unwrap();
            let reopened = Store::open(&store.root, &store.load().unwrap().repository).unwrap();
            attempt = dispatch(select(&reopened, &c, None, 2).unwrap());
            assert_eq!(attempt.no_verdict_attempts, count + 1);
            assert_eq!(reopened.round_for("PR-1", &attempt).unwrap(), 1);
        }
        let fresh = dispatch(select(&store, &change(1, 2, false), None, 2).unwrap());
        assert_eq!(fresh.no_verdict_attempts, 0);
    }
}

// trace:BUG-2521 | ai:codex
#[test]
fn bug2521_waiting_preserves_capacity_and_conclusive_verdict_gates() {
    for verdict in ["APPROVED", "CHANGES REQUESTED"] {
        for phase in [Phase::Exited, Phase::Completed] {
            let (_temp, store) = fixture();
            let c = change(1, 1, false);
            let attempt = dispatch(select(&store, &c, None, 1).unwrap());
            store
                .transaction("PR-1", |state| {
                    let a = attempt_mut(state, "PR-1", &attempt.token).unwrap();
                    a.phase = Phase::Exited;
                    a.no_verdict_retry_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
                    a.reviewer_spawning = true;
                    Ok(())
                })
                .unwrap();
            assert!(
                matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason)
        if reason.contains("unfinished review processes"))
            );
            store
                .transaction("PR-1", |state| {
                    attempt_mut(state, "PR-1", &attempt.token)
                        .unwrap()
                        .reviewer_spawning = false;
                    Ok(())
                })
                .unwrap();
            let waiting = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
            write_verdict(
                &waiting.path().join("PR-1.json"),
                &verdict_json(&c.head, "WAITING"),
            );
            let other = change(2, 2, false);
            let held = dispatch(select(&store, &other, None, 1).unwrap());
            for _ in 0..3 {
                assert!(
                    matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason)
            if reason.contains("global reviewer capacity"))
                );
                assert_eq!(
                    store.load().unwrap().entries["PR-1"].attempts[0].no_verdict_attempts,
                    1
                );
            }
            store
                .transaction("PR-2", |state| {
                    attempt_mut(state, "PR-2", &held.token).unwrap().phase = Phase::Failed;
                    Ok(())
                })
                .unwrap();
            let retried = dispatch(select(&store, &c, None, 1).unwrap());
            assert_eq!(retried.no_verdict_attempts, 2);
            let verdicts = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
            write_verdict(
                &verdicts.path().join("PR-1.json"),
                &verdict_json(&c.head, verdict),
            );
            store
                .transaction("PR-1", |state| {
                    let a = attempt_mut(state, "PR-1", &retried.token).unwrap();
                    a.phase = phase.clone();
                    let mut dead = Identity::current()?;
                    dead.boot = "previous-boot".into();
                    a.identity = Some(dead);
                    Ok(())
                })
                .unwrap();
            assert!(matches!(
                select(&store, &c, None, 1).unwrap(),
                Action::Skip(_)
            ));
            assert!(probe_unneeded_with_coverage(&store, &c, || None)
                .unwrap()
                .is_some());
            assert_eq!(
                store.load().unwrap().entries["PR-1"].attempts[0].no_verdict_attempts,
                2
            );
        }
    }
}

// Exercise real synced publications from the two-node signing fixture, with
// either no local attempt or an elapsed local retry on the final shared try.
// trace:BUG-2521 | ai:codex
pub(crate) fn bug2521_assert_peer_waiting_backoff(
    root: &Path,
    deadline: chrono::DateTime<chrono::Utc>,
) {
    let store = Store::open(root, "github:github.com/owner/repo").unwrap();
    let mut c = change(7, 1, false);
    c.head = "a".repeat(40);
    for elapsed_local in [false, true] {
        if elapsed_local {
            store
                .transaction("PR-7", |state| {
                    let mut a: Attempt = serde_json::from_value(serde_json::json!({
                        "head": c.head, "token": uuid::Uuid::new_v4().to_string(),
                        "phase": "exited"
                    }))
                    .unwrap();
                    a.no_verdict_attempts = 2;
                    a.no_verdict_retry_at = Some(chrono::Utc::now() - chrono::Duration::minutes(2));
                    state
                        .entries
                        .entry("PR-7".into())
                        .or_default()
                        .attempts
                        .push(a);
                    Ok(())
                })
                .unwrap();
        }
        let attempts = |state: State| {
            serde_json::to_value(
                state
                    .entries
                    .get("PR-7")
                    .map(|entry| &entry.attempts)
                    .cloned()
                    .unwrap_or_default(),
            )
            .unwrap()
        };
        let before = attempts(store.load().unwrap());
        let (action, _) = select_with_coverage(&store, &c, None, 2, || None).unwrap();
        assert!(
            matches!(action, Action::Skip(ref reason) if reason.contains(&format!("retry after {deadline}"))),
            "{action:?}"
        );
        let after = store.load().unwrap();
        assert_eq!(
            attempts(after),
            before,
            "backoff must not consume the final attempt"
        );
    }
}

// trace:BUG-2534 | ai:codex
#[test]
fn bug2534_ledger_only_verdict_stops_retries_and_preserves_rounds() {
    use crate::gate::ledger::{ChangeKey, EventBody, GateEvent};
    for gitlab in [false, true] {
        let (temp, store) = fixture();
        let mut c = change(1, 1, false);
        c.gitlab = gitlab;
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        complete(&store, &c, &attempt);
        store
            .transaction(&c.key(), |state| {
                let attempt = &mut state.entries.get_mut(&c.key()).unwrap().attempts[0];
                attempt.no_verdict_attempts = 3;
                attempt.no_verdict_retry_at = Some(chrono::Utc::now());
                Ok(())
            })
            .unwrap();
        let key = ChangeKey::parse(&c.key()).unwrap();
        let record = verdict_json(&c.head, "approved")
            .as_object()
            .unwrap()
            .clone();
        crate::gate::ledger::store::append_one(
            temp.path(),
            GateEvent::new(key, EventBody::Verdict { record }),
        )
        .unwrap();
        assert!(!temp.path().join(".aida/review-verdicts").exists());
        assert!(store.history(&c.key()).unwrap().contains(&c.head));
        assert!(matches!(
            select(&store, &c, None, 2).unwrap(),
            Action::Skip(_)
        ));
        assert!(store.load().unwrap().entries[&c.key()].attempts[0]
            .no_verdict_retry_at
            .is_none());
        assert!(service::retry_blockers(&store.root, &store.dir)
            .unwrap()
            .is_empty());
        c.head = format!("{:040x}", 2);
        dispatch(select(&store, &c, None, 2).unwrap());
        let record = verdict_json(&c.head, "request-changes")
            .as_object()
            .unwrap()
            .clone();
        crate::gate::ledger::store::append_one(
            temp.path(),
            GateEvent::new(key, EventBody::Verdict { record }),
        )
        .unwrap();
        assert_eq!(store.history(&c.key()).unwrap().blocking(), 1);
        // A pending delivery barrier left in the append-only ledger must not
        // count as another refusing review round.
        // trace:BUG-2534 | ai:claude
        let mut barrier = verdict_json(&c.head, "request-changes")
            .as_object()
            .unwrap()
            .clone();
        barrier.insert("sweep_pending".into(), true.into());
        crate::gate::ledger::store::append_one(
            temp.path(),
            GateEvent::new(key, EventBody::Verdict { record: barrier }),
        )
        .unwrap();
        assert_eq!(store.history(&c.key()).unwrap().blocking(), 1);
        // A failed delivery re-recorded at a later head archives the pending
        // barrier inside `rounds`; nested barriers must not count either, while
        // genuine archived refusals still do.
        // trace:BUG-2534 | ai:claude
        let pending_head = format!("{:040x}", 3);
        let mut nested = verdict_json(&pending_head, "approved")
            .as_object()
            .unwrap()
            .clone();
        let mut archived_barrier = verdict_json(&pending_head, "request-changes")
            .as_object()
            .unwrap()
            .clone();
        archived_barrier.insert("sweep_pending".into(), true.into());
        let other_barrier_head = format!("{:040x}", 4);
        let mut other_barrier = verdict_json(&other_barrier_head, "request-changes")
            .as_object()
            .unwrap()
            .clone();
        other_barrier.insert("sweep_pending".into(), true.into());
        nested.insert(
            "rounds".into(),
            serde_json::json!([archived_barrier, other_barrier]),
        );
        crate::gate::ledger::store::append_one(
            temp.path(),
            GateEvent::new(key, EventBody::Verdict { record: nested }),
        )
        .unwrap();
        let history = store.history(&c.key()).unwrap();
        assert_eq!(history.blocking(), 1);
        assert!(history.contains(&pending_head));
        assert!(!history.contains(&other_barrier_head));
        let genuine_head = format!("{:040x}", 5);
        let mut with_refusal = verdict_json(&genuine_head, "approved")
            .as_object()
            .unwrap()
            .clone();
        with_refusal.insert(
            "rounds".into(),
            serde_json::json!([verdict_json(&genuine_head, "request-changes")]),
        );
        crate::gate::ledger::store::append_one(
            temp.path(),
            GateEvent::new(
                key,
                EventBody::Verdict {
                    record: with_refusal,
                },
            ),
        )
        .unwrap();
        assert_eq!(store.history(&c.key()).unwrap().blocking(), 2);
        std::fs::write(
            temp.path()
                .join(format!(".aida/gate-ledger/{}.jsonl", c.key())),
            b"broken\n",
        )
        .unwrap();
        assert!(store.history(&c.key()).is_err());
    }
}

// Ledger-only history (no watcher or collector files): a head that holds only
// a pending delivery barrier is not reviewed, and approvals whose deferred
// findings were delivered across two heads spend no refusal round, so the
// next head is still dispatched.
// trace:BUG-2534 | ai:claude
#[test]
fn bug2534_ledger_only_pending_barriers_spend_no_round_across_heads() {
    use crate::gate::ledger::{ChangeKey, EventBody, GateEvent};
    let (temp, store) = fixture();
    let mut c = change(7, 1, false);
    let key = ChangeKey::parse(&c.key()).unwrap();
    let append = |record: serde_json::Value| {
        crate::gate::ledger::store::append_one(
            temp.path(),
            GateEvent::new(
                key,
                EventBody::Verdict {
                    record: record.as_object().unwrap().clone(),
                },
            ),
        )
        .unwrap();
    };
    let barrier = |head: &str| {
        let mut record = verdict_json(head, "request-changes");
        record["sweep_pending"] = true.into();
        record
    };

    // Pending only: the barrier neither concludes the head nor blocks.
    append(barrier(&c.head));
    assert!(!temp.path().join(".aida/review-verdicts").exists());
    let history = store.history(&c.key()).unwrap();
    assert!(!history.contains(&c.head), "a barrier is not a review");
    assert!(!history.conclusive(&c.head), "a barrier is not conclusive");
    assert_eq!(history.blocking(), 0);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    complete(&store, &c, &attempt);

    // Two approved heads, each with its barrier retained before delivery.
    for head in [2u64, 3] {
        let head = format!("{head:040x}");
        append(barrier(&head));
        append(verdict_json(&head, "approved"));
    }
    let history = store.history(&c.key()).unwrap();
    assert_eq!(history.blocking(), 0, "deferred approvals spend no round");
    c.head = format!("{:040x}", 4);
    dispatch(select(&store, &c, None, 2).unwrap());
}

// trace:STORY-2763 | ai:codex
#[test]
fn review_watch_fast_rounds_count_patch_changes_and_strict_counts_heads() {
    use crate::gate::review_carryover::tests as carry;
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (fixture, approved) = carry::fixture();
    let root = fixture.path();
    carry::git(root, &["merge", "--quiet", "--no-edit", "main"]);
    let merged = carry::head(root);
    let store = Store::open(root, "github:github.com/owner/repo").unwrap();
    let dir = root.join(".aida/review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    write_verdict(
        &dir.join("PR-42.json"),
        &serde_json::json!({
            "reviewed_sha": merged, "recorded_by": "reviewer", "recorded_at": "2026-11-13T00:01:00Z", "verdict": "FAIL",
            "rounds": [{"reviewed_sha": approved, "recorded_by": "reviewer", "recorded_at": "2026-11-13T00:00:00Z", "verdict": "FAIL"}]
        }),
    );
    assert_eq!(store.history("PR-42").unwrap().blocking(), 2);
    assert!(
        skipped_rounds(root).is_empty(),
        "plain history audits nothing"
    );
    assert_eq!(
        store.history_for_head("PR-42", &merged).unwrap().blocking(),
        1
    );
    // AC5: the skipped round is audited on the ledger with its patch proof.
    // trace:STORY-2763 | ai:claude
    let skipped = skipped_rounds(root);
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    let (head, policy, proof) = &skipped[0];
    assert_eq!(head.as_deref(), Some(merged.as_str()));
    assert_eq!(policy, "fast");
    let pair: BTreeSet<&str> = [&proof["reviewed_sha"], &proof["same_patch_as"]]
        .into_iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(pair, BTreeSet::from([approved.as_str(), merged.as_str()]));
    let patch = proof["patch_id"].as_str().unwrap();
    assert!(
        patch.len() == 40 && patch.chars().all(|c| c.is_ascii_hexdigit()),
        "{proof}"
    );
    // A genuine new patch still consumes a distinct round.
    carry::write(root, "new.txt", "new patch content\n");
    let changed = carry::commit(root, "own patch changed");
    let mut history = store.history_for_head("PR-42", &changed).unwrap();
    history
        .add(
            &serde_json::to_vec(&verdict_json(&changed, "FAIL")).unwrap(),
            "new.json",
        )
        .unwrap();
    assert_eq!(history.blocking(), 2);
    carry::git(root, &["checkout", "--quiet", "main"]);
    carry::write(
        root,
        ".aida/config.toml",
        "[review]\nfreshness = 'strict'\n",
    );
    let strict = carry::commit(root, "strict policy");
    carry::git(root, &["update-ref", "refs/remotes/origin/main", &strict]);
    let audited = skipped_rounds(root).len();
    assert_eq!(
        store.history_for_head("PR-42", &merged).unwrap().blocking(),
        2
    );
    assert_eq!(
        skipped_rounds(root).len(),
        audited,
        "the strict policy skips no round, so it audits none"
    );
}

/// PR-42's `skipped-round` freshness decisions: (head, policy, proof).
// trace:STORY-2763 | ai:claude
fn skipped_rounds(root: &Path) -> Vec<(Option<String>, String, serde_json::Value)> {
    use crate::gate::ledger::{self, ChangeKey, EventBody};
    let Ok(store) = ledger::store_root(root) else {
        return Vec::new();
    };
    ledger::checked::read_change_events(
        &store,
        ChangeKey::pr(42),
        &mut ledger::checked::Budget::default(),
    )
    .unwrap_or_default()
    .into_iter()
    .filter_map(|e| match e.body {
        EventBody::FreshnessDecision {
            policy,
            decision,
            proof,
        } if decision == "skipped-round" => Some((e.head, policy, proof)),
        _ => None,
    })
    .collect()
}

// AC2: a textual conflict found in preflight routes to rework, so the
// reservation exits without launching work or failing a review round; any
// other preflight refusal still fails the attempt.
// trace:STORY-2763 | ai:claude
#[test]
fn story2763_conflict_preflight_exits_reservation_without_failing_a_round() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    let launched = std::cell::Cell::new(false);
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| Err(crate::gate::review_freshness::NeedsRework.into()),
        |_| {
            launched.set(true);
            Ok(())
        },
    )
    .expect("a routed conflict is not a reviewer failure");
    assert!(!launched.get(), "no reviewer starts on a conflicting PR");
    let recorded = &store.load().unwrap().entries[&c.key()].attempts[0];
    // A routed conflict is a deliberate exit, never phase=failed.
    // trace:STORY-2763 | ai:claude
    assert_eq!(recorded.phase, Phase::Exited);
    assert!(recorded
        .diagnostic
        .as_deref()
        .unwrap()
        .contains("conflicts with the protected base"));
    assert_eq!(store.history(&c.key()).unwrap().blocking(), 0);
    // A conflicting PR must release the sole slot for unrelated review work.
    dispatch(select(&store, &change(2, 2, false), None, 1).unwrap());

    let (_temp, store) = fixture();
    let attempt = dispatch(select(&store, &c, None, 1).unwrap());
    execute_reservation(
        &store,
        &c.key(),
        &attempt.token,
        |_| anyhow::bail!("other preflight refusal"),
        |_| Ok(()),
    )
    .unwrap_err();
    let recorded = &store.load().unwrap().entries[&c.key()].attempts[0];
    assert_eq!(recorded.phase, Phase::Failed);
}

// trace:STORY-2857 | ai:codex
#[test]
fn story2857_terminal_review_transition_requires_process_exit_proof() {
    for phase in [Phase::Exited, Phase::Completed] {
        let (temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        let mut stopped = Identity::current().unwrap();
        stopped.boot = "previous-boot".into();
        store
            .transaction(&c.key(), |state| {
                let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
                a.phase = phase;
                a.identity = Some(stopped.clone());
                a.reviewer_spawning = true;
                a.reviewer = Some(Identity::current()?);
                Ok(())
            })
            .unwrap();
        // Live reviewer survives a terminal dispatcher and released mode claim.
        assert!(crate::admission_owner::acquire(temp.path(), "land run", false).is_err());
        store
            .transaction(&c.key(), |state| {
                let mut unknown = Identity::current()?;
                unknown.pid_namespace = None;
                attempt_mut(state, &c.key(), &attempt.token)
                    .unwrap()
                    .reviewer = Some(unknown);
                Ok(())
            })
            .unwrap();
        assert!(crate::admission_owner::acquire(temp.path(), "land run", false).is_err());
        store
            .transaction(&c.key(), |state| {
                attempt_mut(state, &c.key(), &attempt.token)
                    .unwrap()
                    .reviewer = None;
                Ok(())
            })
            .unwrap();
        // Lost spawn receipt cannot attest exit.
        assert!(crate::admission_owner::acquire(temp.path(), "land run", false).is_err());
        store
            .transaction(&c.key(), |state| {
                attempt_mut(state, &c.key(), &attempt.token)
                    .unwrap()
                    .reviewer = Some(stopped.clone());
                Ok(())
            })
            .unwrap();
        store
            .transaction(&c.key(), |state| {
                attempt_mut(state, &c.key(), &attempt.token).unwrap().pgid =
                    Some(unsafe { libc::getpgrp() } as u32);
                Ok(())
            })
            .unwrap();
        // Dead recorded identities alone do not prove the group has stopped.
        assert!(crate::admission_owner::acquire(temp.path(), "land run", false).is_err());
        store
            .transaction(&c.key(), |state| {
                attempt_mut(state, &c.key(), &attempt.token).unwrap().pgid = Some(u32::MAX);
                Ok(())
            })
            .unwrap();
        assert!(crate::admission_owner::acquire(temp.path(), "land run", false).is_ok());
    }
}

// trace:BUG-2650 | ai:codex
#[test]
fn bug2650_manual_train_coexists_and_excludes_selected_review_reservations() {
    let (temp, store) = fixture();
    let _watcher =
        crate::admission_owner::acquire(temp.path(), "legacy review-watch", true).unwrap();
    dispatch(select(&store, &change(2, 2, false), None, 2).unwrap());
    let _train = crate::admission_owner::cooperative_train(temp.path(), false).unwrap();
    let members = train_members(temp.path(), &[1]).unwrap();
    assert!(train_members(temp.path(), &[2]).is_err());
    assert!(train_members(temp.path(), &[1]).is_err());
    assert!(matches!(
        select(&store, &change(1, 1, false), None, 2).unwrap(),
        Action::Skip(_)
    ));
    assert!(crate::admission_owner::acquire(temp.path(), "land run", false).is_err());
    drop(members);
    dispatch(select(&store, &change(1, 1, false), None, 2).unwrap());
    assert!(train_members(temp.path(), &[1]).is_err());
}

// trace:BUG-2650 | ai:codex
#[test]
fn bug2650_terminal_member_history_requires_confirmed_dead_descendants() {
    for phase in [Phase::Failed, Phase::Exited, Phase::Completed] {
        let (temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        let mut dead = Identity::current().unwrap();
        dead.boot = "previous-boot".into();
        store
            .transaction(&c.key(), |state| {
                let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
                a.phase = phase;
                a.no_verdict_attempts = 3;
                a.identity = Some(dead.clone());
                a.reviewer_spawning = true;
                a.reviewer = Some(Identity::current()?);
                Ok(())
            })
            .unwrap();
        assert!(train_members(temp.path(), &[1]).is_err());
        store
            .transaction(&c.key(), |state| {
                let mut unknown = Identity::current()?;
                unknown.pid_namespace = None;
                attempt_mut(state, &c.key(), &attempt.token)
                    .unwrap()
                    .reviewer = Some(unknown);
                Ok(())
            })
            .unwrap();
        assert!(train_members(temp.path(), &[1]).is_err());
        store
            .transaction(&c.key(), |state| {
                let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
                a.reviewer = Some(dead.clone());
                a.pgid = Some(unsafe { libc::getpgrp() } as u32);
                Ok(())
            })
            .unwrap();
        assert!(train_members(temp.path(), &[1]).is_err());
        store
            .transaction(&c.key(), |state| {
                attempt_mut(state, &c.key(), &attempt.token).unwrap().pgid = Some(u32::MAX);
                Ok(())
            })
            .unwrap();
        assert!(train_members(temp.path(), &[1]).is_ok());
    }
}

// trace:BUG-2650 | ai:codex
#[test]
fn bug2650_remote_member_reservation_remains_a_blocker() {
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    store
        .transaction(&c.key(), |state| {
            attempt_mut(state, &c.key(), &attempt.token).unwrap().phase = Phase::RemoteHeld;
            Ok(())
        })
        .unwrap();
    assert!(train_members(temp.path(), &[1]).is_err());
    assert!(train_members(temp.path(), &[2]).is_ok());
}

// Exercise the same all-ready member-locking step used by manual and automatic
// trains, with blocked candidates first so they cannot consume --max slots.
// trace:BUG-2650 | ai:codex
#[test]
fn bug2650_all_ready_ejects_blocked_member_and_admits_rest() {
    for phase in [
        Phase::Reserved,
        Phase::Running,
        Phase::RemoteHeld,
        Phase::Superseding,
        Phase::Completed,
    ] {
        let (temp, store) = fixture();
        let c = change(1, 1, false);
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        store
            .transaction(&c.key(), |state| {
                let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
                a.phase = phase.clone();
                if phase == Phase::Running {
                    a.identity = Some(Identity::current()?);
                }
                if phase == Phase::Superseding {
                    a.supersede = Some(Supersede {
                        by: format!("{:040x}", 2),
                        requested_at: chrono::Utc::now(),
                        term_at: None,
                        kill_at: None,
                        diagnostic: None,
                    });
                }
                if phase == Phase::Completed {
                    let mut dead = Identity::current()?;
                    dead.boot = "previous-boot".into();
                    a.identity = Some(dead);
                    let mut unknown = Identity::current()?;
                    unknown.pid_namespace = None;
                    a.reviewer = Some(unknown);
                    a.reviewer_spawning = true;
                }
                Ok(())
            })
            .unwrap();
        let _train = crate::admission_owner::cooperative_train(temp.path(), false).unwrap();
        // Explicit lists retain whole-train refusal.
        assert!(select_train_members(temp.path(), &[1, 2], false).is_err());
        let (locks, ejected) = select_train_members(temp.path(), &[1, 2], true).unwrap();
        assert_eq!(locks.len(), 1);
        assert_eq!(ejected.len(), 1);
        assert_eq!(ejected[0].pr, 1);
        assert!(ejected[0].reason.contains(if phase == Phase::Completed {
            "reviewer exit unconfirmed"
        } else {
            "review reservation active"
        }));
        // The surviving member remains protected against a new reservation.
        assert!(matches!(
            select(&store, &change(2, 2, false), None, 2).unwrap(),
            Action::Skip(_)
        ));
        drop(locks);
        assert!(matches!(
            select(&store, &change(2, 2, false), None, 2).unwrap(),
            Action::Dispatch(_)
        ));
    }
}

// Invalid shared state cannot become a per-member ejection or an empty train.
// trace:BUG-2650 | ai:codex
#[test]
fn bug2650_all_ready_refuses_invalid_shared_review_evidence() {
    let (temp, store) = fixture();
    store.transaction("PR-1", |_| Ok(())).unwrap();
    store.dir.write(STATE, b"{invalid").unwrap();
    assert!(select_train_members(temp.path(), &[1, 2], true).is_err());
    std::fs::remove_file(store.dir.path().join(STATE)).unwrap();
    assert!(select_train_members(temp.path(), &[1, 2], true).is_err());
}

fn pause_for(reason: &str, duration: &str) -> pause::Control {
    pause::Control::Pause {
        reason: reason.into(),
        duration: Some(duration.into()),
    }
}

// trace:STORY-3291 | ai:claude
#[test]
fn story3291_status_names_the_full_log_of_the_newest_early_end() {
    let (temp, store) = fixture();
    let mut old = dispatch(select(&store, &change(1, 1, false), None, 2).unwrap());
    (old.phase, old.diagnostic) = (Phase::Failed, Some("SECRET-MARKER".into()));
    old.identity = Some(Identity::current().unwrap());
    let mut new = old.clone();
    (new.head, new.token) = ("a".repeat(40), uuid::Uuid::new_v4().to_string());
    let logs = temp.path().join(".aida/review-watch/logs");
    std::fs::create_dir(&logs).unwrap();
    let log = logs.join(format!("PR-1-{}.log", new.token));
    std::fs::write(&log, "SECRET-MARKER").unwrap();
    let mut status = |phase: Phase| {
        new.phase = phase;
        let entry = Entry {
            attempts: vec![old.clone(), new.clone()],
            ..Default::default()
        };
        let put = |s: &mut State| Ok(s.entries.insert("PR-1".into(), entry));
        store.transaction("PR-1", put).unwrap();
        let before = store.dir.read(STATE).unwrap();
        pause::run(&store, &pause::Control::Status { json: false }).unwrap();
        let lines = pause::ended_early_lines(&store, &store.load().unwrap());
        assert_eq!(store.dir.read(STATE).unwrap(), before);
        lines
    };
    let line =
        |end: &str| format!("PR-1 at aaaaaaaaaaaa: the last review attempt ended early {end}");
    let path = log.display();
    let exited = line(&format!("(exited); full log: {path}"));
    assert_eq!(status(Phase::Exited), [exited]);
    let failed = line(&format!("(failed); full log: {path}"));
    assert_eq!(status(Phase::Failed), [failed]);
    assert!(status(Phase::Running).is_empty() && status(Phase::Completed).is_empty());
    std::fs::remove_file(&log).unwrap();
    let missing = line("(exited); no log file was kept");
    assert_eq!(status(Phase::Exited), [missing]);
}

fn pause_events(store: &Store) -> Vec<serde_json::Value> {
    let audit: serde_json::Value =
        serde_json::from_slice(&store.dir.read("pause.json").unwrap().unwrap()).unwrap();
    audit["events"].as_array().unwrap().clone()
}

// (a) The pause is a record, not a lock: a train reserves members while a
// pause is active, and a pause is recorded while the train holds them.
// trace:BUG-2650 | ai:claude
#[test]
fn bug2650_pause_never_blocks_train_reservations() {
    let (temp, store) = fixture();
    let now = chrono::Utc::now();
    pause::fixture_change(&store, &pause_for("cutover", "1h"), "advisor-a", now).unwrap();
    let _train = crate::admission_owner::cooperative_train(temp.path(), false).unwrap();
    let (locks, ejected) = select_train_members(temp.path(), &[1, 2], true).unwrap();
    assert_eq!(locks.len(), 2);
    assert!(ejected.is_empty());
    // Pause controls and launch checks proceed while the train holds members.
    pause::fixture_change(&store, &pause_for("extend", "2h"), "advisor-a", now).unwrap();
    assert!(pause::check_launch(&store)
        .unwrap_err()
        .is::<pause::Paused>());
    // The member lock still decides first for a reserved change.
    assert!(
        matches!(select(&store, &change(1, 1, false), None, 2).unwrap(),
        Action::Skip(reason) if reason == "change reserved by a merge train")
    );
    drop(locks);
    assert!(store
        .load()
        .unwrap()
        .entries
        .values()
        .all(|e| e.attempts.is_empty()));
}

// (b) A pause skips new launches (at selection and at the dispatcher's
// pre-spawn check) and logs the owner and reason; a running review is never
// cancelled and completes normally.
// trace:BUG-2650 | ai:claude
#[test]
fn bug2650_pause_skips_new_launches_and_running_review_completes() {
    let (temp, store) = fixture();
    let running = change(1, 1, false);
    let attempt = dispatch(select(&store, &running, None, 2).unwrap());
    store
        .transaction(&running.key(), |state| {
            let a = attempt_mut(state, &running.key(), &attempt.token).unwrap();
            a.phase = Phase::Running;
            a.identity = Some(Identity::current()?);
            Ok(())
        })
        .unwrap();
    // A dispatcher reserved before the pause has not started queue work yet.
    let late = change(3, 3, false);
    let reserved = dispatch(select(&store, &late, None, 3).unwrap());

    let now = chrono::Utc::now();
    pause::fixture_change(
        &store,
        &pause_for("  rollback \"window\"  ", "3600"),
        "advisor-a",
        now,
    )
    .unwrap();
    let repository = store.repository.clone();
    drop(store);
    let store = Store::open(temp.path(), &repository).unwrap();

    let skipped = match select(&store, &change(2, 2, false), None, 3).unwrap() {
        Action::Skip(reason) => reason,
        other => panic!("expected pause skip: {other:?}"),
    };
    assert!(skipped.starts_with("review-watch paused by advisor-a until "));
    assert!(skipped.ends_with(": rollback \"window\""));
    assert!(
        !store.load().unwrap().entries.contains_key("PR-2")
            || store.load().unwrap().entries["PR-2"].attempts.is_empty()
    );

    let mut launched = false;
    execute_reservation(
        &store,
        &late.key(),
        &reserved.token,
        |_| pause::check_launch(&store),
        |_| {
            launched = true;
            Ok(())
        },
    )
    .unwrap();
    assert!(!launched);
    assert_eq!(
        store.load().unwrap().entries["PR-3"].attempts[0].phase,
        Phase::Failed
    );

    let state = store.load().unwrap();
    assert_eq!(state.entries["PR-1"].attempts[0].phase, Phase::Running);
    store
        .transition(&running.key(), &attempt.token, Phase::Completed)
        .unwrap();
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Completed
    );
}

// (c) Expiry auto-resumes launches and is audited once at its deadline.
// trace:BUG-2650 | ai:claude
#[test]
fn bug2650_pause_expiry_auto_resumes() {
    let (_temp, store) = fixture();
    let past = chrono::Utc::now() - chrono::Duration::seconds(3600);
    pause::fixture_change(&store, &pause_for("window", "30m"), "advisor-a", past).unwrap();
    assert!(pause::check_launch(&store).is_ok());
    dispatch(select(&store, &change(1, 1, false), None, 2).unwrap());
    assert!(pause::current(&store, chrono::Utc::now())
        .unwrap()
        .is_none());
    let events = pause_events(&store);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["pause"]["expires_at"], events[1]["expired"]["at"]);

    // An unreadable record fails closed.
    store.dir.write("pause.json", b"{").unwrap();
    assert!(select(&store, &change(2, 2, false), None, 2).is_err());
    assert!(pause::check_launch(&store).is_err());
}

// (d) Resume is audited with its actor; a redundant resume records nothing.
// trace:BUG-2650 | ai:claude
#[test]
fn bug2650_resume_is_audited_with_actor() {
    let (_temp, store) = fixture();
    let now = chrono::Utc::now();
    pause::fixture_change(&store, &pause_for("cutover", "1h"), "advisor-a", now).unwrap();
    pause::fixture_change(
        &store,
        &pause::Control::Resume,
        "operator-b (uid 1000)",
        now,
    )
    .unwrap();
    assert!(pause::check_launch(&store).is_ok());
    dispatch(select(&store, &change(1, 1, false), None, 2).unwrap());
    let message = pause::fixture_change(
        &store,
        &pause::Control::Resume,
        "operator-b (uid 1000)",
        now,
    )
    .unwrap();
    assert!(message.contains("already inactive"));
    let events = pause_events(&store);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["pause"]["actor"], "advisor-a");
    assert_eq!(events[0]["pause"]["reason"], "cutover");
    assert_eq!(events[1]["resume"]["actor"], "operator-b (uid 1000)");
}

// Durations default and cap from `[review] watch_pause_default/max`.
// trace:BUG-2650 | ai:claude
#[test]
fn bug2650_pause_duration_limits_come_from_config() {
    assert_eq!(
        pause::parse_limits("").unwrap(),
        pause::Limits {
            default: 3600,
            max: 86400
        }
    );
    assert_eq!(
        pause::parse_limits("[review]\nwatch_pause_default = \"30m\"\nwatch_pause_max = 7200\n")
            .unwrap(),
        pause::Limits {
            default: 1800,
            max: 7200
        }
    );
    assert_eq!(
        pause::parse_limits("[review]\nwatch_pause_max = \"10m\"\n").unwrap(),
        pause::Limits {
            default: 600,
            max: 600
        }
    );
    for bad in [
        "[review]\nwatch_pause_default = \"2h\"\nwatch_pause_max = \"1h\"\n",
        "[review]\nwatch_pause_max = 700000\n",
        "[review]\nwatch_pause_max = 0\n",
        "[review]\nwatch_pause_default = true\n",
    ] {
        assert!(pause::parse_limits(bad).is_err(), "{bad}");
    }
    let (_temp, store) = fixture();
    let now = chrono::Utc::now();
    assert!(pause::fixture_change(&store, &pause_for("long", "25h"), "advisor-a", now).is_err());
    assert!(pause::fixture_change(&store, &pause_for("bad", "soon"), "advisor-a", now).is_err());
    assert!(store.dir.read("pause.json").unwrap().is_none());
    let default = pause::Control::Pause {
        reason: "default".into(),
        duration: None,
    };
    pause::fixture_change(&store, &default, "advisor-a", now).unwrap();
    let paused = pause::current(&store, now).unwrap().unwrap();
    assert_eq!(paused.expires_at, now + chrono::Duration::seconds(3600));
}

// trace:BUG-2703 | ai:claude
fn bug2703_loop_claims(root: &Path) -> Vec<String> {
    crate::admission_owner::holders(root)
        .unwrap()
        .into_iter()
        .filter(|h| h.state == "claim")
        .map(|h| h.purpose)
        .collect()
}

/// Review round 4, finding 1, at the review-watch pause: the control shares
/// the loops drain's authority check. Without a grant, a process with no
/// terminal and a process an agent identity marks as managed can neither
/// pause nor resume, and the journal is left as it was; the operator at a
/// terminal outside any agent session can do both.
// trace:BUG-2703 | ai:claude
#[test]
fn bug2703_pause_control_refuses_a_managed_process_without_a_grant() {
    const REFUSAL: &str = "review-watch pause control requires an advisor grant or an operator at an interactive terminal outside any agent session";
    let (temp, store) = fixture();
    let mut env = crate::test_env::AmbientGuard::hermetic_and(
        temp.path(),
        None,
        &[
            ("AIDA_AGENT_NAME", None),
            ("AIDA_AGENT_TYPE", None),
            ("AIDA_SESSION_ID", None),
            ("AIDA_HEADLESS", None),
        ],
    );
    let pause = pause::Control::Pause {
        reason: "landing-driver cutover".into(),
        duration: None,
    };
    let paused = || {
        pause::current(&store, chrono::Utc::now())
            .unwrap()
            .is_some()
    };
    let refused = |what: &str, expect_paused: bool| {
        for control in [&pause, &pause::Control::Resume] {
            let error = format!("{:#}", pause::run(&store, control).expect_err(what));
            assert!(error.contains(REFUSAL), "{what}: {error}");
            assert_eq!(paused(), expect_paused, "{what}");
        }
    };
    for expect_paused in [false, true] {
        if expect_paused {
            // The operator's own pause, which no refused caller may clear.
            env.set_terminal(true);
            pause::run(&store, &pause).unwrap();
            assert!(paused());
        }
        env.set_terminal(false);
        refused("no grant and no terminal", expect_paused);
        // trace:TASK-3210 | ai:codex
        env.set_terminals(true, true, false);
        refused("stderr redirected", expect_paused);
        env.set_terminals(false, true, true);
        refused("stdin redirected", expect_paused);
        env.set_terminal(true);
        for (key, value) in [
            ("AIDA_AGENT_NAME", "claude-implementer"),
            ("AIDA_AGENT_TYPE", "claude"),
            ("AIDA_SESSION_ID", "01a1fad87977"),
        ] {
            env.set_key(key, value);
            refused(key, expect_paused);
            env.unset_key(key);
        }
    }
    pause::run(&store, &pause::Control::Resume).unwrap();
    assert!(!paused());
}

// trace:BUG-2703 | ai:claude
fn bug2703_wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Claim-step unit for AC3 (the production-path regression is
/// `bug2703_real_worker_loops_yield_to_the_real_ship_handler`): the loops'
/// boundary and idle helpers give the claim up to a waiting ship's admission
/// within the configured bound, take none while it holds the exclusive mode,
/// and take theirs again afterwards.
// trace:BUG-2703 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac6ca3ea | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.acc625bf | ai:claude
#[test]
fn bug2703_ship_gets_admission_while_both_loop_workers_run() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (temp, _store) = fixture();
    let root = temp.path().to_path_buf();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[admission]\nwait_secs = 30\n",
    )
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let review = {
        let (root, stop) = (root.clone(), stop.clone());
        std::thread::spawn(move || {
            let store = Store::open(&root, "github:github.com/owner/repo").unwrap();
            let mut claim = None;
            while !stop.load(Ordering::SeqCst) {
                hold_admission(&root, &mut claim, false).unwrap();
                idle_yielding(&root, &store, 1, &mut claim).unwrap();
            }
        })
    };
    let train = {
        let (root, stop) = (root.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut claim = None;
            while !stop.load(Ordering::SeqCst) {
                let _ = super::train::hold_admission(&root, &Ok(None), &mut claim);
                super::train::idle(&root, 1, &mut claim).unwrap();
            }
        })
    };
    let both = |root: &Path| {
        let claims = bug2703_loop_claims(root);
        claims.iter().any(|p| p == "legacy review-watch")
            && claims.iter().any(|p| p == "legacy auto-train")
    };
    bug2703_wait_for("both loop workers hold claims", || both(&root));
    let started = std::time::Instant::now();
    let ship = crate::admission_owner::ship_admission(&root)
        .expect("ship acquires admission within the bound")
        .expect("ship holds its own claim");
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    assert_eq!(
        bug2703_loop_claims(&root),
        vec!["manual train/ship".to_string()]
    );
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(
        bug2703_loop_claims(&root),
        vec!["manual train/ship".to_string()],
        "no loop retakes a claim while the ship holds the exclusive mode"
    );
    drop(ship);
    bug2703_wait_for("loops resume after the ship", || both(&root));
    stop.store(true, Ordering::SeqCst);
    review.join().unwrap();
    train.join().unwrap();
}

/// Review round 4, AC ac6ca3ea: settlement does not wait for the discovery
/// interval. A watcher with `--interval 3600` (twenty times the default ship
/// bound) is in its idle sleep, holding its claim, when a ship arrives. It
/// yields within a second; the superseding review still in flight exits a
/// little later, well inside that sleep. The idle watcher settles it on its
/// own short cadence, so the ship crosses admission within its bound. Before
/// this, the attempt stayed active until the next pass, an hour away, and
/// the ship gave up with both workers idle and the review already gone.
// trace:BUG-2703 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac6ca3ea | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug2703_idle_watcher_with_an_hour_interval_settles_a_review_that_exits() {
    use std::time::{Duration, Instant};
    const INTERVAL: u64 = 3600;
    const BOUND: u64 = 60;
    assert!(SETTLEMENT_CADENCE_SECS * 4 <= BOUND && BOUND < INTERVAL);
    let (temp, store) = fixture();
    let root = temp.path().to_path_buf();
    std::fs::write(
        root.join(".aida/config.toml"),
        format!("[admission]\nwait_secs = {BOUND}\n"),
    )
    .unwrap();
    // In flight: a claimed review being superseded, signals already sent.
    let (process, stdin, exit) = bug2703_review_process();
    let c = change(4324, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
            let now = chrono::Utc::now();
            a.identity = Some(process.clone());
            a.phase = Phase::Superseding;
            a.supersede = Some(Supersede {
                by: format!("{:040x}", 3),
                requested_at: now,
                term_at: Some(now),
                kill_at: Some(now),
                diagnostic: None,
            });
            Ok(())
        })
        .unwrap();
    // The watcher, as its loop runs it after a pass: claim held, then the
    // idle sleep of a whole discovery interval.
    let watcher = {
        let root = root.clone();
        std::thread::spawn(move || {
            let store = Store::open(&root, "github:github.com/owner/repo").unwrap();
            let mut claim = None;
            assert_eq!(hold_admission(&root, &mut claim, false).unwrap(), None);
            let started = Instant::now();
            let result = idle_yielding(&root, &store, INTERVAL, &mut claim);
            (result, started.elapsed(), claim.is_some())
        })
    };
    let holds = |root: &Path| {
        bug2703_loop_claims(root)
            .iter()
            .any(|p| p == "legacy review-watch")
    };
    bug2703_wait_for("the watcher holds its claim", || holds(&root));
    // Once the watcher has yielded to the ship (its settlement at that
    // moment finds the review still running), the review exits on its own.
    let reviewer = {
        let root = root.clone();
        let store = Store::open(&root, "github:github.com/owner/repo").unwrap();
        std::thread::spawn(move || {
            bug2703_wait_for("the ship registered its intent", || {
                crate::admission_owner::yield_reason(&root, "legacy review-watch").is_some()
            });
            bug2703_wait_for("the watcher yielded", || !holds(&root));
            std::thread::sleep(Duration::from_millis(1500));
            let in_flight = store
                .load()
                .unwrap()
                .entries
                .values()
                .flat_map(|e| &e.attempts)
                .all(active);
            drop(stdin);
            in_flight
        })
    };
    let started = Instant::now();
    let ship = crate::admission_owner::ship_admission(&root);
    let waited = started.elapsed();
    assert!(reviewer.join().unwrap(), "the review was still in flight");
    assert!(
        exit.join().unwrap().success(),
        "the review was not signalled"
    );
    let ship = ship
        .unwrap_or_else(|error| panic!("refused after {waited:?}: {error:#}"))
        .expect("a claim of its own");
    assert!(waited >= Duration::from_millis(1500), "{waited:?}");
    assert!(waited < Duration::from_secs(BOUND), "{waited:?}");
    // Only the idle watcher can have settled it: nothing else runs here.
    let state = store.load().unwrap();
    assert_eq!(
        state.entries["PR-4324"].attempts[0].phase,
        Phase::Superseded
    );
    drop(ship);
    // The watcher is still inside the same idle sleep, without its claim.
    assert!(!watcher.is_finished());
    crate::review_watch::stop_test_loops(&root);
    let (result, idled, claimed) = watcher.join().unwrap();
    let error = result.expect_err("stopped by the fixture");
    assert!(
        format!("{error:#}").contains("test fixture stopped the loop"),
        "{error:#}"
    );
    assert!(idled < Duration::from_secs(INTERVAL), "{idled:?}");
    assert!(!claimed);
}

/// AC3 control: a waiting ship never interrupts work in progress. A review
/// already in flight keeps running after its watcher yields (the ship gives
/// up at its bound, naming it), and a train pass that has not reached its
/// boundary keeps its claim.
// trace:BUG-2703 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac336622 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.acc625bf | ai:claude
#[test]
fn bug2703_ship_wait_never_interrupts_a_review_or_train_in_progress() {
    let (temp, store) = fixture();
    let root = temp.path().to_path_buf();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[admission]\nwait_secs = 2\n",
    )
    .unwrap();
    let in_flight = |store: &Store| {
        store
            .load()
            .unwrap()
            .entries
            .values()
            .flat_map(|e| &e.attempts)
            .any(active)
    };
    // A review launch is in flight under the watcher's claim.
    let c = change(1, 1, false);
    dispatch(select(&store, &c, None, 2).unwrap());
    assert!(in_flight(&store));
    let mut watcher = None;
    assert_eq!(hold_admission(&root, &mut watcher, false).unwrap(), None);
    let ship = {
        let root = root.clone();
        std::thread::spawn(move || {
            crate::admission_owner::ship_admission(&root).map(|c| c.is_some())
        })
    };
    bug2703_wait_for("ship registers its intent", || {
        crate::admission_owner::yield_reason(&root, "legacy review-watch").is_some()
    });
    // At its boundary the watcher yields and launches nothing more...
    assert!(hold_admission(&root, &mut watcher, false)
        .unwrap()
        .is_some());
    assert!(watcher.is_none());
    // ...but the running review is not cut short, so the ship gives up.
    let error = ship
        .join()
        .unwrap()
        .err()
        .expect("ship waits, then gives up");
    let text = format!("{error:#}");
    assert!(text.contains("not quiescent"), "{text}");
    assert!(
        text.contains(&format!("the review of {} is ", c.key())),
        "{text}"
    );
    assert!(text.contains("gave up after waiting"), "{text}");
    assert!(in_flight(&store), "the review attempt is untouched");
    // A one-shot watcher retakes its claim once nobody waits.
    assert_eq!(hold_admission(&root, &mut watcher, true).unwrap(), None);
    drop(watcher);

    // A train pass in progress (not at a boundary) keeps its claim.
    let (temp, _store) = fixture();
    let root = temp.path();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[admission]\nwait_secs = 2\n",
    )
    .unwrap();
    let mut train = None;
    super::train::hold_admission(root, &Ok(None), &mut train).unwrap();
    let error = crate::admission_owner::ship_admission(root).err().unwrap();
    assert!(
        error.to_string().contains("purpose legacy auto-train"),
        "{error}"
    );
    assert!(train.is_some(), "the running pass keeps its claim");
    assert_eq!(
        bug2703_loop_claims(root),
        vec!["legacy auto-train".to_string()]
    );
    // With nobody waiting any more, its next boundary keeps the claim.
    super::train::hold_admission(root, &Ok(None), &mut train).unwrap();
    assert!(train.is_some());
}

/// Review round 4, finding 2: with the loop workers yielded, a running
/// review is the only thing a ship waits for. The refusal it ends with names
/// that review's change and its live process, not only "not quiescent"; a
/// review whose process has exited but is not yet proved gone names its
/// change too.
// trace:BUG-2703 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac336622 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug2703_busy_refusal_names_the_running_review_and_its_process() {
    let (temp, store) = fixture();
    let root = temp.path();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[admission]\nwait_secs = 1\n",
    )
    .unwrap();
    let (process, stdin, exit) = bug2703_review_process();
    let pid = process.pid;
    let c = change(4324, 1, false);
    let attempt = dispatch(select(&store, &c, None, 2).unwrap());
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
            a.phase = Phase::Running;
            a.identity = Some(process.clone());
            Ok(())
        })
        .unwrap();
    // No loop worker holds a claim: the review alone blocks the ship.
    assert!(bug2703_loop_claims(root).is_empty());
    let refusal = || {
        let error = crate::admission_owner::ship_admission(root)
            .err()
            .expect("the ship is refused");
        assert!(
            error
                .downcast_ref::<crate::admission_owner::AdmissionBusy>()
                .is_some(),
            "{error:#}"
        );
        error.to_string()
    };
    let text = refusal();
    assert!(text.contains("the review of PR-4324 is running"), "{text}");
    assert!(text.contains(&format!("(PID {pid})")), "{text}");
    assert!(text.contains("gave up after waiting"), "{text}");
    assert!(text.contains("(bound 1s, "), "{text}");
    // `land run` ends with the same evidence.
    let land = crate::admission_owner::land_admission(root)
        .err()
        .expect("the land is refused");
    let land = land.to_string();
    assert!(land.contains("the review of PR-4324 is running"), "{land}");
    assert!(land.contains(&format!("(PID {pid})")), "{land}");
    // A reservation with no process yet says so, and still names the change.
    store
        .transaction(&c.key(), |state| {
            let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
            a.phase = Phase::Reserved;
            a.identity = None;
            Ok(())
        })
        .unwrap();
    let text = refusal();
    assert!(
        text.contains("the review of PR-4324 is reserved and not yet running"),
        "{text}"
    );
    assert!(text.contains("(no live process recorded)"), "{text}");
    drop(stdin);
    assert!(exit.join().unwrap().success());
}

/// Review round 4, finding 5: a yielded watcher's settlement drops no entry.
/// A change another watcher reserved after this one last read the state (its
/// dispatcher has not claimed it yet) is still there afterwards; judged
/// against an older set of keys, as the settlement used to, it is discarded.
// trace:BUG-2703 | ai:claude
#[test]
fn bug2703_yielded_settlement_never_discards_an_unclaimed_reservation() {
    let (_temp, store) = fixture();
    // What the yielded watcher saw before it settled.
    let seen = change(1, 1, false);
    dispatch(select(&store, &seen, None, 2).unwrap());
    let snapshot: BTreeSet<String> = store.load().unwrap().entries.keys().cloned().collect();
    // Another watcher, already in a pass, reserves a new change.
    let new = change(2, 2, false);
    let reserved = dispatch(select(&store, &new, None, 2).unwrap());
    assert!(reserved.unclaimed_before_spawn());
    settle_while_yielded(&store).unwrap();
    store.reconcile().unwrap();
    let state = store.load().unwrap();
    assert_eq!(state.entries.keys().collect::<Vec<_>>(), ["PR-1", "PR-2"]);
    let kept = &state.entries["PR-2"].attempts[0];
    assert_eq!(
        (&kept.token, &kept.phase),
        (&reserved.token, &Phase::Reserved)
    );
    // The same state judged against the older key set loses the reservation:
    // why the settlement takes no key set at all.
    assert_eq!(store.prune(&snapshot).unwrap(), 1);
    assert_eq!(
        store.load().unwrap().entries.keys().collect::<Vec<_>>(),
        ["PR-1"]
    );
    // Reconciliation itself still runs: a claimed review whose dispatcher is
    // gone without a terminal receipt is settled, and its entry kept.
    #[cfg(target_os = "linux")]
    {
        let (process, stdin, exit) = bug2703_review_process();
        drop(stdin);
        assert!(exit.join().unwrap().success());
        let lost = change(3, 3, false);
        let attempt = dispatch(select(&store, &lost, None, 2).unwrap());
        store
            .transaction(&lost.key(), |state| {
                let a = attempt_mut(state, &lost.key(), &attempt.token).unwrap();
                a.phase = Phase::Running;
                a.identity = Some(process.clone());
                Ok(())
            })
            .unwrap();
        settle_while_yielded(&store).unwrap();
        let state = store.load().unwrap();
        assert!(!active(&state.entries["PR-3"].attempts[0]));
        assert!(state.entries.contains_key("PR-1"));
    }
}

/// A review process the fixture controls: alive until the test closes its
/// stdin, then it exits on its own (status 0). Reaped by its own thread.
// trace:BUG-2703 | ai:claude
#[cfg(target_os = "linux")]
fn bug2703_review_process() -> (
    Identity,
    std::process::ChildStdin,
    std::thread::JoinHandle<std::process::ExitStatus>,
) {
    let mut child = Command::new("sh")
        .args(["-c", "read _ignored; exit 0"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let identity = Identity::child(&child).unwrap();
    let stdin = child.stdin.take().unwrap();
    (
        identity,
        stdin,
        std::thread::spawn(move || child.wait().unwrap()),
    )
}

/// Review findings 2 and 3 (round 2), through the production entry points:
/// the real review-watch worker loop (`run_with_program`, as the service
/// worker runs it), the real auto-train worker loop (`train::run_passes`,
/// the loop `train::run` is, around a controlled train pass) and the real
/// `aida pr ship` handler (`pr_ship_handler`).
///
/// In flight when the ship arrives: a claimed review that is running, a
/// claimed superseding review whose processes have not exited yet, and a
/// train pass that has not returned. The ship waits; nothing in flight is
/// signalled or cut short; the review-watch worker, though yielded, keeps
/// settling, so once the processes exit on their own both attempts settle
/// (the superseding one confirmed and cleared, finding 2) and the ship
/// crosses admission within its bound. Its target is an open PR whose pushed
/// head carries a recorded approval and green CI (review round 4, finding 7):
/// after admission the handler reads that head, passes its approval and CI
/// checks and asks the forge to merge exactly that head. The fixture's forge
/// refuses the merge call itself, so nothing merges. Afterwards both workers
/// take their claims again.
// trace:BUG-2703 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac6ca3ea | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac336622 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.acc625bf | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug2703_real_worker_loops_yield_to_the_real_ship_handler() {
    // The fixture's forge and Git wrappers go on PATH: run in its own process.
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let hub = temp.path().join("hub.git");
    let bin = temp.path().join("bin");
    let home = temp.path().join("home");
    for dir in [&root, &bin, &home] {
        std::fs::create_dir(dir).unwrap();
    }
    let git = |cwd: &Path, args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(
        temp.path(),
        &["init", "-q", "--bare", hub.to_str().unwrap()],
    );
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "fixture"]);
    git(&root, &["config", "user.email", "fixture@test"]);
    std::fs::write(root.join("own.rs"), "initial").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "initial"]);
    git(&root, &["remote", "add", "origin", hub.to_str().unwrap()]);
    git(&root, &["push", "-q", "origin", "main"]);
    git(&root, &["fetch", "-q", "origin"]);
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    // The ship's target (review round 4, finding 7): PR-4324, open, its head
    // pushed and approved. The ship runs from the default branch, as the
    // advisor's did.
    git(&root, &["checkout", "-q", "-b", "claude/bug-4324"]);
    std::fs::write(root.join("own.rs"), "changed").unwrap();
    git(&root, &["commit", "-q", "-am", "fix(x): change"]);
    git(&root, &["push", "-q", "origin", "claude/bug-4324"]);
    let approved_head = {
        let out = crate::test_git::git_command()
            .current_dir(&root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&root, &["checkout", "-q", "main"]);
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n\n[admission]\nwait_secs = 30\n",
    )
    .unwrap();
    // The forge is GitHub by origin URL; Git transport stays in the bare hub.
    // Review-watch's own discovery read lists no open change, so the watcher
    // launches nothing new; the ship's reads answer with PR-4324, approved
    // at its pushed head, with green CI. A merge call fails: no merge is
    // needed to show the ship got that far. Every call is logged.
    let real_git = crate::find_executable_on_path("git").expect("git on PATH");
    let q = |p: &Path| crate::sh_single_quote(&p.to_string_lossy());
    crate::test_exec::write_executable(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\nif [ \"$1 $2 $3\" = 'remote get-url origin' ]; then echo https://github.com/owner/repo.git; exit 0; fi\nfor a in \"$@\"; do shift; if [ \"$a\" = https://github.com/owner/repo.git ]; then set -- \"$@\" {hub}; else set -- \"$@\" \"$a\"; fi; done\nexec {git} \"$@\"\n",
            hub = q(&hub),
            git = q(&real_git)
        ),
    );
    let gh_calls = temp.path().join("gh-calls");
    let pr_view = temp.path().join("pr-view.json");
    std::fs::write(
        &pr_view,
        serde_json::json!({
            "number": 4324,
            "url": "https://github.com/owner/repo/pull/4324",
            "state": "OPEN", "isDraft": false, "mergedAt": null,
            "headRefOid": approved_head, "headRefName": "claude/bug-4324",
            "baseRefName": "main", "title": "fix(x): change", "body": "",
            "labels": [], "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "reviewDecision": "APPROVED", "author": {"login": "implementer"},
        })
        .to_string(),
    )
    .unwrap();
    crate::test_exec::write_executable(
        &bin.join("gh"),
        &format!(
            r#"#!/usr/bin/env python3
import json, subprocess, sys
a = sys.argv[1:]
open({gh_calls:?}, "a").write(" ".join(a) + "\n")
def opt(name):
    for i, x in enumerate(a):
        if x == name and i + 1 < len(a):
            return a[i + 1]
    return None
def emit(doc):
    q = opt("-q") or opt("--jq")
    text = json.dumps(doc)
    if q:
        r = subprocess.run(["jq", "-r", q], input=text, capture_output=True, text=True)
        sys.stdout.write(r.stdout)
        sys.exit(r.returncode)
    print(text)
    sys.exit(0)
verb = " ".join(a[:2])
doc = json.load(open({pr_view:?}))
if verb == "pr view" and a[2] == "4324":
    emit(doc)
if verb == "pr list":
    if opt("--json") == {DISCOVERY_FIELDS:?} or opt("--base") is not None:
        emit([])
    emit([doc])
if verb == "pr checks":
    emit([{{"name": "ci", "state": "SUCCESS", "bucket": "pass", "link": "", "workflow": "ci"}}])
if verb in ("pr edit", "label create"):
    sys.exit(0)
sys.exit(1)
"#,
            DISCOVERY_FIELDS =
                "number,headRefOid,headRefName,baseRefName,isDraft,state,author,title",
        ),
    );
    // The approval of that head, as `aida review record` stamps it from an
    // independent reviewer seat.
    let record_approval = |root: &Path| {
        let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
            root,
            crate::test_env::HERMETIC_TEST_USER,
            "reviewer",
            &[],
        );
        let grant = crate::gate::seat_authority::read_grant(&grant_id).unwrap();
        let attestation = crate::gate::review_verdict::RecorderAttestation {
            sha: approved_head.clone(),
            seat: Some("reviewer".into()),
            grant_id: Some(grant_id),
            identity: vec!["session:independent-reviewer".into()],
            grant_binding: grant.binding.clone(),
            ..Default::default()
        };
        let record = serde_json::json!({
            "schema_version": 1,
            "pr": 4324,
            "verdict": "APPROVED",
            "head_sha": approved_head,
            "recorded_by": "reviewer",
            "recorded_at": (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339(),
            "summary": format!("approved at {approved_head}"),
            "spec_ids": ["BUG-2703"],
            "findings": [],
            crate::gate::review_verdict::ATTESTATION_KEY: attestation,
        });
        let dir = root.join(".aida/review-verdicts");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("PR-4324.json"),
            serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();
    };
    let inputs = aida_core::exec_context::Environment::capture();
    let path = format!(
        "{}:{}",
        bin.display(),
        inputs.get("PATH").unwrap().to_string_lossy()
    );
    let gh = bin.join("gh");
    let mut env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &root,
        "advisor",
        &["reviewer"],
        &[
            ("PATH", Some(path.as_str())),
            ("HOME", Some(home.to_str().unwrap())),
            ("AIDA_HOME", Some(home.to_str().unwrap())),
            ("AIDA_TEST_GH_BINARY", Some(gh.to_str().unwrap())),
            ("GH_REPO", None),
            ("AIDA_CONTAINED", None),
            ("AIDA_HEADLESS", None),
            ("AIDA_SESSION_ID", None),
            (crate::standalone_implementer::MARKER_ENV, None),
        ],
    );
    // Reissue the advisor parent in the pinned home (as the watcher test does).
    let parent = crate::gate::seat_authority::test_support::mint_grant_for(
        &root,
        crate::test_env::HERMETIC_TEST_USER,
        "advisor",
        &["reviewer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &parent);
    record_approval(&root);

    // Work in flight: a claimed running review (PR-1) and a claimed review
    // being superseded whose signals were already sent (PR-2).
    let repo = forge::Repository::load(&root).unwrap();
    let store = Store::open(&root, &repo.identity).unwrap();
    let (running_id, running_stdin, running_exit) = bug2703_review_process();
    let (superseding_id, superseding_stdin, superseding_exit) = bug2703_review_process();
    for (c, process, supersede) in [
        (change(1, 1, false), running_id, false),
        (change(2, 2, false), superseding_id, true),
    ] {
        let attempt = dispatch(select(&store, &c, None, 2).unwrap());
        store
            .transaction(&c.key(), |state| {
                let a = attempt_mut(state, &c.key(), &attempt.token).unwrap();
                a.phase = Phase::Running;
                a.identity = Some(process.clone());
                if supersede {
                    let now = chrono::Utc::now();
                    a.phase = Phase::Superseding;
                    a.supersede = Some(Supersede {
                        by: format!("{:040x}", 3),
                        requested_at: now,
                        term_at: Some(now),
                        kill_at: Some(now),
                        diagnostic: None,
                    });
                }
                Ok(())
            })
            .unwrap();
    }

    // The two production worker loops.
    let review = {
        let root = root.clone();
        let args = ReviewWatchArgs {
            control: None,
            once: false,
            interval: 1,
            max_concurrent: None,
            vendor: None,
            release: None,
            launch_reservation: None,
        };
        std::thread::spawn(move || run_with_program(&args, &root, None).map(|_| ()))
    };
    let train_started = Arc::new(AtomicBool::new(false));
    let train_release = Arc::new(AtomicBool::new(false));
    let train_finished: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let train_passes = Arc::new(AtomicUsize::new(0));
    // The auto-train takes its claim per pass only (BUG-2769), so a later
    // pass records whether it ran under the claim again.
    let train_retook = Arc::new(AtomicBool::new(false));
    let train = {
        let root = root.clone();
        let (started, release, finished, passes, retook) = (
            train_started.clone(),
            train_release.clone(),
            train_finished.clone(),
            train_passes.clone(),
            train_retook.clone(),
        );
        std::thread::spawn(move || {
            let pass_root = root.clone();
            super::train::run_passes(
                &root,
                1,
                || Ok(true),
                move || {
                    // The first pass is a train stack in progress until released.
                    if passes.fetch_add(1, Ordering::SeqCst) == 0 {
                        started.store(true, Ordering::SeqCst);
                        while !release.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        *finished.lock().unwrap() = Some(Instant::now());
                    } else if bug2703_loop_claims(&pass_root)
                        .iter()
                        .any(|p| p == "legacy auto-train")
                    {
                        retook.store(true, Ordering::SeqCst);
                    }
                    Ok(())
                },
            )
        })
    };
    let both_hold = || {
        let claims = bug2703_loop_claims(&root);
        claims.iter().any(|p| p == "legacy review-watch")
            && claims.iter().any(|p| p == "legacy auto-train")
    };
    bug2703_wait_for("both workers hold claims, a train in progress", || {
        both_hold() && train_started.load(Ordering::SeqCst)
    });

    // While the ship waits: nothing in flight is interrupted. Then the work
    // finishes on its own.
    let ship_done = Arc::new(AtomicBool::new(false));
    let observer = {
        let (root, done, finished, release) = (
            root.clone(),
            ship_done.clone(),
            train_finished.clone(),
            train_release.clone(),
        );
        let (running, superseding) = (running_stdin, superseding_stdin);
        let store = Store::open(&root, &repo.identity).unwrap();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while crate::admission_owner::yield_reason(&root, "legacy review-watch").is_none() {
                assert!(Instant::now() < deadline, "the ship registered no intent");
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_secs(3));
            let claims = bug2703_loop_claims(&root);
            let attempts: Vec<Attempt> = store
                .load()
                .unwrap()
                .entries
                .values()
                .flat_map(|e| e.attempts.clone())
                .collect();
            let seen = (
                done.load(Ordering::SeqCst),
                claims,
                finished.lock().unwrap().is_some(),
                attempts
                    .iter()
                    .all(|a| a.recorded().iter().all(|p| p.alive())),
                attempts.iter().all(active),
            );
            drop(running);
            drop(superseding);
            release.store(true, Ordering::SeqCst);
            seen
        })
    };
    let started = Instant::now();
    let shipped = crate::with_review_pr_subject(
        crate::ReviewPrSubject {
            head_ref: "claude/bug-4324".into(),
            commit_subjects: vec!["fix(x): change".into()],
        },
        || {
            crate::pr_cmd::pr_ship_handler(
                Some(4324),
                true,
                true,
                false,
                false,
                None,
                None,
                true,
                false,
                false,
                None,
                true,
            )
        },
    );
    let waited = started.elapsed();
    ship_done.store(true, Ordering::SeqCst);
    let (done_early, claims_during, train_done_during, processes_alive, attempts_active) =
        observer.join().unwrap();
    assert!(!done_early, "the ship waited for the work in flight");
    assert_eq!(
        claims_during,
        vec!["legacy auto-train".to_string()],
        "review-watch yielded; the running train pass kept its claim"
    );
    assert!(!train_done_during, "the train pass was not cut short");
    assert!(processes_alive, "no review process was signalled");
    assert!(attempts_active, "both reviews were still in flight");
    // The ship crossed admission within its bound and went on to check its
    // own PR at the forge: never an admission refusal.
    let error = format!("{:#}", shipped.unwrap_err());
    let calls = std::fs::read_to_string(&gh_calls).unwrap_or_default();
    assert!(
        !error.contains("admission busy"),
        "{error}\ngh calls:\n{calls}"
    );
    // It checked that PR after admission: read its head and approval state,
    // found the recorded approval at that head, read its CI, and asked the
    // forge to merge exactly the approved head. Only the fixture's merge
    // refusal stopped it.
    assert!(
        error.contains("`gh pr merge` failed") && error.contains("#4324"),
        "{error}\ngh calls:\n{calls}"
    );
    let ship_calls: Vec<&str> = calls.lines().filter(|l| l.contains(" 4324 ")).collect();
    let position = |start: &str| {
        ship_calls
            .iter()
            .position(|l| l.starts_with(start))
            .unwrap_or_else(|| panic!("no `{start}` call:\n{calls}"))
    };
    let head_read = position("pr view 4324 --json state,mergeable,reviewDecision,headRefOid");
    let ci_read = position("pr checks 4324 ");
    let merge = position("pr merge 4324 ");
    assert!(head_read < ci_read && ci_read < merge, "{calls}");
    assert!(
        calls.contains(&format!("--match-head-commit {approved_head}")),
        "the merge is pinned to the approved head:\n{calls}"
    );
    assert_eq!(
        calls.lines().filter(|l| l.starts_with("pr merge ")).count(),
        1,
        "{calls}"
    );
    assert!(waited < Duration::from_secs(30), "{waited:?}");
    assert!(waited >= Duration::from_secs(3), "{waited:?}");
    // The work ran to its own end: exit 0, never a signal.
    assert!(running_exit.join().unwrap().success());
    assert!(superseding_exit.join().unwrap().success());
    assert!(train_finished.lock().unwrap().is_some());
    // Only the yielded watcher's settlement can have cleared the superseding
    // attempt (finding 2): the ship got in, so it did. A later ordinary pass
    // may already have pruned both closed entries.
    let state = store.load().unwrap();
    if let Some(entry) = state.entries.get("PR-2") {
        assert_eq!(entry.attempts[0].phase, Phase::Superseded);
    }
    assert!(state
        .entries
        .values()
        .flat_map(|e| &e.attempts)
        .all(|a| !active(a)));
    // With nobody waiting, both workers take their claims again: the
    // auto-train for each pass it runs (BUG-2769). trace:BUG-2769 | ai:claude
    bug2703_wait_for("both workers resume their claims", || {
        bug2703_loop_claims(&root)
            .iter()
            .any(|p| p == "legacy review-watch")
            && train_retook.load(Ordering::SeqCst)
    });
    crate::review_watch::stop_test_loops(&root);
    for (name, worker) in [("review-watch", review), ("auto-train", train)] {
        let error = worker.join().unwrap().expect_err("stopped by the fixture");
        assert!(
            format!("{error:#}").contains("test fixture stopped the loop"),
            "{name}: {error:#}"
        );
    }
    assert!(
        train_passes.load(Ordering::SeqCst) >= 2,
        "the auto-train passed again"
    );
}

/// Review round 3, finding 3 (the BUG-2650 coexistence survives a yield):
/// the watcher holds its claim beside a running manual cooperative train; a
/// ship arrives, the watcher yields to its intent at the pass boundary; the
/// ship cannot get in (the train is running) and gives up at its bound; the
/// watcher then takes its claim back while that train is still running, and
/// the train's own claim was never disturbed.
// trace:BUG-2703 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-465.ac6ca3ea | ai:claude
#[test]
fn bug2703_watcher_retakes_its_claim_beside_a_manual_train_after_a_ship_gives_up() {
    use fs2::FileExt;
    let (temp, _store) = fixture();
    let root = temp.path().to_path_buf();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[admission]\nwait_secs = 2\n",
    )
    .unwrap();
    let mut watcher = None;
    assert_eq!(hold_admission(&root, &mut watcher, false).unwrap(), None);
    // A manual train takes its cooperative claim and runs (holds run.lock).
    let train = crate::admission_owner::manual_train_admission(&root, false, &[])
        .unwrap()
        .expect("the manual train coexists with the watcher");
    std::fs::create_dir_all(root.join(".aida/train")).unwrap();
    let run = std::fs::File::create(root.join(".aida/train/run.lock")).unwrap();
    run.lock_exclusive().unwrap();
    assert!(crate::pr_train::admission_train_running(&root).unwrap());
    assert_eq!(hold_admission(&root, &mut watcher, false).unwrap(), None);
    let coexisting = vec![
        "legacy review-watch".to_string(),
        "cooperative manual train".to_string(),
    ];
    assert_eq!(bug2703_loop_claims(&root), coexisting);

    // A ship comes: the watcher yields at its boundary and stays yielded.
    let ship = {
        let root = root.clone();
        std::thread::spawn(move || {
            crate::admission_owner::ship_admission(&root).map(|c| c.is_some())
        })
    };
    bug2703_wait_for("ship registers its intent", || {
        crate::admission_owner::yield_reason(&root, "legacy review-watch").is_some()
    });
    let reason = hold_admission(&root, &mut watcher, false)
        .unwrap()
        .expect("the watcher yields to the waiting ship");
    assert!(reason.contains("exclusive admission requested"), "{reason}");
    assert!(watcher.is_none());
    assert_eq!(
        bug2703_loop_claims(&root),
        vec!["cooperative manual train".to_string()]
    );
    // The ship never gets in beside the running train, and gives up.
    let error = ship.join().unwrap().expect_err("the ship gives up");
    let text = format!("{error:#}");
    assert!(text.contains("gave up after waiting"), "{text}");
    assert!(text.contains("cooperative manual train"), "{text}");

    // The intent is gone: the watcher retakes its claim, train still running.
    assert_eq!(
        crate::admission_owner::yield_reason(&root, "legacy review-watch"),
        None
    );
    assert!(crate::pr_train::admission_train_running(&root).unwrap());
    assert_eq!(
        hold_admission(&root, &mut watcher, false).unwrap(),
        None,
        "the watcher rejoins the running manual train"
    );
    assert!(watcher.is_some());
    let mut claims = bug2703_loop_claims(&root);
    claims.sort();
    let mut want = coexisting;
    want.sort();
    assert_eq!(claims, want);
    // The same holds after a drain and its resume.
    crate::admission_drain::fixture_drain(&root, "joe (uid 1)", "x", 600, chrono::Utc::now())
        .unwrap();
    assert!(hold_admission(&root, &mut watcher, false)
        .unwrap()
        .is_some());
    assert!(watcher.is_none());
    crate::admission_drain::fixture_resume(&root, "joe (uid 1)").unwrap();
    assert_eq!(hold_admission(&root, &mut watcher, false).unwrap(), None);
    assert!(watcher.is_some());
    drop(train);
    FileExt::unlock(&run).unwrap();
}

/// Review round 3, finding 8: a watcher that starts yielded (drained, or a
/// ship waiting) still sweeps leaked probe refs, the first time it takes
/// its claim, and only once.
// trace:BUG-2703 | ai:claude
#[test]
fn bug2703_probe_refs_are_swept_the_first_time_the_claim_is_taken() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "s",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    let leak = |name: &str| {
        let name = format!(
            "refs/aida/review-watch/4000000001-t{}-{name}/base",
            chrono::Utc::now().timestamp() - 3600
        );
        git(&["update-ref", &name, &head]);
    };
    let leaked = || {
        git(&[
            "for-each-ref",
            "--format=%(refname)",
            "refs/aida/review-watch/",
        ])
    };
    leak("0b7c6a52-1f3e-4c1d-9a7e-5d2f8c3b4a10");
    // The watcher starts drained: no claim, so no sweep yet.
    crate::admission_drain::fixture_drain(root, "joe (uid 1)", "x", 600, chrono::Utc::now())
        .unwrap();
    let (mut claim, mut swept) = (None, false);
    assert!(hold_admission(root, &mut claim, false).unwrap().is_some());
    assert_eq!(sweep_on_first_claim(root, claim.is_some(), &mut swept), 0);
    assert!(!swept);
    assert!(!leaked().is_empty());
    // The first pass that holds the claim sweeps.
    crate::admission_drain::fixture_resume(root, "joe (uid 1)").unwrap();
    assert_eq!(hold_admission(root, &mut claim, false).unwrap(), None);
    assert_eq!(sweep_on_first_claim(root, claim.is_some(), &mut swept), 1);
    assert!(swept);
    assert_eq!(leaked(), "");
    // Later passes do not sweep again.
    leak("1c2d3e4f-1f3e-4c1d-9a7e-5d2f8c3b4a10");
    assert_eq!(sweep_on_first_claim(root, claim.is_some(), &mut swept), 0);
    assert!(!leaked().is_empty());
}

// trace:BUG-2735 | ai:codex
#[test]
fn bug2735_watchers_yield_core_budget_to_train_ci() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let gh = root.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
[ "$1" = --version ] || echo "$*" >> calls
case "$*" in
    'browse --no-browser') git remote get-url upstream ;;
    'api rate_limit --cache 60s')
        case "$GH_HOST" in
            github.com) /bin/cat origin-budget ;;
            enterprise.example) /bin/cat budget ;;
            *) echo '{"resources":{"core":{"limit":5000,"remaining":5000}}}' ;;
        esac ;;
    'run list '*) echo '[{"databaseId":42}]' ;;
    'run watch 42') echo "$GH_REPO" > watched
        echo '{"resources":{"core":{"limit":5000,"remaining":1}}}' > budget ;;
    --version) echo 'gh version 2.60.0' ;;
    *check-runs*) echo '{"total_count":0,"check_runs":[]}' ;;
    *'/status?'*) cat status ;;
    'pr list '*) echo '[]' ;;
    *) exit 1 ;;
esac
"#,
    );
    let path = format!("{}:/usr/bin:/bin", root.display());
    let mut env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        root,
        "advisor",
        &["reviewer"],
        &[
            ("PATH", Some(&path)),
            ("AIDA_TEST_GH_BINARY", None),
            ("GH_REPO", None),
            ("GH_HOST", Some("github.com")),
        ],
    );
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "https://github.com/org/repo.git"],
        vec![
            "remote",
            "add",
            "upstream",
            "https://enterprise.example/org/repo",
        ],
    ] {
        assert!(crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let repo = forge::Repository::load(root).unwrap();
    let budget = |file: &str, remaining| {
        std::fs::write(
            root.join(file),
            format!(r#"{{"resources":{{"core":{{"limit":5000,"remaining":{remaining}}}}}}}"#),
        )
        .unwrap()
    };
    budget("budget", 999);
    budget("origin-budget", 999);
    assert!(crate::queue_cmd::integrate_discovery_backoff(root, true)
        .unwrap()
        .contains("999/5000"));
    assert!(crate::queue_cmd::integrate_discovery_backoff(root, false).is_none());
    // trace:TASK-3888 | ai:codex
    let args = ReviewWatchArgs {
        once: true,
        interval: 10,
        max_concurrent: Some(1),
        vendor: None,
        control: None,
        release: None,
        launch_reservation: None,
    };
    let error = run_with_program(&args, root, None).unwrap_err();
    assert!(error.is::<forge::WatchThrottle>(), "{error:#}");
    assert!(error.to_string().contains("999/5000"));
    assert!(crate::main_watch::live_pass(root).unwrap()[0].contains("backing off"));
    assert!(!std::fs::read_to_string(root.join("calls"))
        .unwrap()
        .contains("pr list"));
    let sha = "a".repeat(40);
    std::fs::write(
        root.join("status"),
        serde_json::json!({"sha":sha,"statuses":[],"total_count":0}).to_string(),
    )
    .unwrap();
    let train_forge = crate::forge::forge_for_kind(root, crate::forge::ForgeKind::GitHub);
    assert_eq!(train_forge.commit_checks(&sha).unwrap().sha, sha);
    budget("origin-budget", 1000);
    assert!(repo.discover_for_watch(root).unwrap().is_empty());
    budget("origin-budget", 5000);
    budget("budget", 1000);
    // Only the bounded resolver can find this gh. The default API host
    // has ample budget, but the watched host drops below threshold in watch.
    let bin = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/usr/bin/git", bin.path().join("git")).unwrap();
    env.set_key("PATH", bin.path());
    env.set_key("AIDA_TEST_FORGE_FALLBACK_DIRS", root);
    env.set_key("GH_HOST", "default.example");

    std::fs::write(root.join("calls"), "").unwrap();
    assert!(crate::ci_watch::stream_ci(Some(root), "topic").is_none());
    assert_eq!(
        std::fs::read_to_string(root.join("watched"))
            .unwrap()
            .trim(),
        "enterprise.example/org/repo"
    );
    let calls = std::fs::read_to_string(root.join("calls")).unwrap();
    assert_eq!(calls.matches("api rate_limit").count(), 2);
    assert!(!calls.contains("pr list"));
    budget("budget", 1000);
    env.set_key("GH_REPO", "enterprise.example/org/override");
    assert!(crate::ci_watch::stream_ci(Some(root), "topic").is_none());
    assert_eq!(
        std::fs::read_to_string(root.join("watched"))
            .unwrap()
            .trim(),
        "enterprise.example/org/override"
    );
}

// trace:BUG-2720 | ai:codex
#[test]
fn bug2757_bug2720_exited_pickup_retries_after_worktree_release() {
    let (temp, store) = fixture();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.org",
        "commit",
        "--allow-empty",
        "-qm",
        "base",
    ]);
    git(&["worktree", "add", "-qb", "pr-1", "held"]);
    let c = change(1, 1, false);
    for _ in 0..2 {
        let a = dispatch(select(&store, &c, None, 1).unwrap());
        execute_reservation(
            &store,
            "PR-1",
            &a.token,
            |_| Ok(()),
            |_| crate::queue_cmd::preflight_queue_work_branch(temp.path(), Some("pr-1")),
        )
        .unwrap_err();
    }
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let dead = Identity::child(&child).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let receipt = |identity: &Identity, due: bool, retries: u8| {
        store
            .transaction("PR-1", |state| {
                let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
                assert_eq!(a.phase, Phase::Exited);
                a.identity = Some(identity.clone());
                a.pickup.pickup_retry_at = due.then(chrono::Utc::now);
                a.pickup.pickup_retries = retries;
                Ok(())
            })
            .unwrap();
    };
    let skip = |message: &str| {
        let (action, outcome) = select_with_coverage(&store, &c, None, 1, || None).unwrap();
        let Action::Skip(reason) = action else {
            panic!("unexpected dispatch")
        };
        assert!(reason.contains(message), "{reason}");
        // The pass line names why each change is held. trace:BUG-2776 | ai:claude
        assert!(
            matches!(&outcome, Admission::Held { why, .. } if !why.is_empty()),
            "{outcome:?}"
        );
    };
    skip("process exit unconfirmed");
    receipt(&dead, false, 0);
    skip("backoff");
    receipt(&dead, true, 0);
    skip("is held by worktree");
    git(&["worktree", "remove", "held"]);
    receipt(&dead, true, 3);
    skip("retry cap");
    receipt(&dead, true, 0);
    // The probe observes a free branch. A train can reserve even this member
    // while the probe is in flight, and a new checkout invalidates its result.
    let occupy = |branch: &str| {
        crate::queue_cmd::preflight_queue_work_branch(temp.path(), Some(branch))?;
        let _train = train_members(temp.path(), &[1])?;
        git(&["worktree", "add", "-q", "raced", branch]);
        Ok(())
    };
    let free = || crate::queue_cmd::RetainedReview::Free;
    let (action, _) = select_with_probes(&store, &c, None, 1, || None, free, occupy).unwrap();
    assert!(
        matches!(action, Action::Skip(reason) if reason.contains("worktree ownership changed"))
    );
    assert_eq!(
        store.load().unwrap().entries["PR-1"].attempts[0].phase,
        Phase::Exited
    );
    git(&["worktree", "remove", "raced"]);
    receipt(&dead, true, 0);
    let retry = dispatch(select(&store, &c, None, 1).unwrap());
    assert_eq!(retry.pickup.pickup_retries, 1);
    assert_eq!(retry.head, c.head);
}

/// A moved head held by an exited reviewer's leftover checkout: a kept
/// checkout names why in the pass outcome; a reclaimed one dispatches the new
/// head in the same pass. trace:BUG-2776 | ai:claude
#[test]
fn bug2776_reclaimed_leftover_dispatches_the_moved_head_in_the_same_pass() {
    use crate::queue_cmd::RetainedReview;
    let (temp, store) = fixture();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.org",
        "commit",
        "--allow-empty",
        "-qm",
        "base",
    ]);
    git(&["worktree", "add", "-qb", "pr-1", "aida-pr-1"]);
    let c = change(1, 2, false);
    // The first refusal is a setup failure; the retry's refusal leaves the
    // Exited receipt review-watch retries.
    let preflight =
        |_: &Attempt| crate::queue_cmd::preflight_queue_work_branch(temp.path(), Some("pr-1"));
    for _ in 0..2 {
        let a = dispatch(select(&store, &c, None, 1).unwrap());
        execute_reservation(&store, "PR-1", &a.token, |_| Ok(()), preflight).unwrap_err();
    }
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let dead = Identity::child(&child).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let due = || {
        store
            .transaction("PR-1", |state| {
                let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
                assert_eq!(a.phase, Phase::Exited);
                a.identity = Some(dead.clone());
                a.pickup.pickup_retry_at = Some(chrono::Utc::now());
                Ok(())
            })
            .unwrap()
    };
    due();
    let dirty = || RetainedReview::Kept("dirty".into());
    let (action, outcome) = select_with_probes(
        &store,
        &c,
        None,
        1,
        || None,
        dirty,
        |b| crate::queue_cmd::preflight_queue_work_branch(temp.path(), Some(b)),
    )
    .unwrap();
    assert!(
        matches!(&action, Action::Skip(r) if r.contains("is held by worktree") && r.contains("retained checkout kept: dirty")),
        "{action:?}"
    );
    assert_eq!(
        outcome,
        Admission::Held {
            why: "dirty".into(),
            retained: true
        }
    );
    due();
    // Paused, then capped: the reclaim is never run, and the cap surfaces as
    // a retained-checkout block. trace:TASK-3921 | ai:claude
    let never = || -> RetainedReview { panic!("a paused or capped watcher reclaimed") };
    let probe = |b: &str| crate::queue_cmd::preflight_queue_work_branch(temp.path(), Some(b));
    let now = chrono::Utc::now();
    pause::fixture_change(&store, &pause_for("cutover", "1h"), "advisor-a", now).unwrap();
    due();
    let (action, _) = select_with_probes(&store, &c, None, 1, || None, never, probe).unwrap();
    assert!(
        matches!(&action, Action::Skip(r) if r.contains("is held by worktree")),
        "{action:?}"
    );
    pause::fixture_change(&store, &pause::Control::Resume, "advisor-a", now).unwrap();
    let capped = |retries: u8| {
        store
            .transaction("PR-1", |state| {
                state.entries.get_mut("PR-1").unwrap().attempts[0]
                    .pickup
                    .pickup_retries = retries;
                Ok(())
            })
            .unwrap()
    };
    capped(3);
    let (action, outcome) = select_with_probes(&store, &c, None, 1, || None, never, probe).unwrap();
    assert!(
        matches!(&action, Action::Skip(r) if r.contains("pickup retry cap reached")),
        "{action:?}"
    );
    assert_eq!(
        outcome,
        Admission::Held {
            why: "pickup retry cap reached".into(),
            retained: true
        }
    );
    // A reclaim, even inside the backoff, makes the retry due; its pickup
    // resets the cap. trace:TASK-3921 | ai:claude
    capped(2);
    store
        .transaction("PR-1", |state| {
            state.entries.get_mut("PR-1").unwrap().attempts[0]
                .pickup
                .pickup_retry_at = Some(chrono::Utc::now() + chrono::Duration::hours(1));
            Ok(())
        })
        .unwrap();
    let reclaimed = || {
        git(&["worktree", "remove", "aida-pr-1"]);
        RetainedReview::Reclaimed
    };
    let (action, outcome) =
        select_with_probes(&store, &c, None, 1, || None, reclaimed, probe).unwrap();
    let retry = dispatch(action);
    assert_eq!(retry.head, c.head);
    assert_eq!(retry.pickup.pickup_retries, 0);
    assert!(retry.setup_retry);
    assert_eq!(outcome, Admission::Settled);
}

// trace:BUG-2720 | ai:codex
#[test]
fn bug2720_lock_contention_preserves_same_head_retry() {
    let (temp, store) = fixture();
    let c = change(1, 1, false);
    let held = crate::agent_handle::lock_namespace(temp.path()).unwrap();
    for _ in 0..2 {
        let a = dispatch(select(&store, &c, None, 1).unwrap());
        execute_reservation(
            &store,
            "PR-1",
            &a.token,
            |_| Ok(()),
            |_| {
                crate::agent_handle::lock_namespace_within(temp.path(), std::time::Duration::ZERO)
                    .map(drop)
            },
        )
        .unwrap_err();
    }
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let dead = Identity::child(&child).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let expire = || {
        store
            .transaction("PR-1", |state| {
                let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
                assert_eq!(a.phase, Phase::Exited);
                assert_eq!(a.pickup.pickup_retries, 0);
                a.identity = Some(dead.clone());
                a.pickup.pickup_retry_at = Some(chrono::Utc::now());
                Ok(())
            })
            .unwrap()
    };
    for _ in 0..4 {
        expire();
        assert!(
            matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(msg)
            if msg.contains("handle allocation lock busy"))
        );
    }
    drop(held);
    expire();
    let retry = dispatch(select(&store, &c, None, 1).unwrap());
    assert_eq!(retry.head, c.head);
    assert_eq!(retry.pickup.pickup_retries, 1);
}

// trace:BUG-2746 | ai:codex
#[test]
fn bug2746_unrecorded_takeover_and_failed_record() {
    use std::io::{BufRead, BufReader};
    let (_temp, store) = fixture();
    let path = store.dir.path().join("admission.lock");
    let held = store
        .dir
        .admission_lock("review-watch updating PR-2")
        .unwrap();
    let stale = std::fs::read(&path).unwrap();
    drop(held);
    assert!(std::fs::read(&path).unwrap().is_empty());
    std::fs::write(&path, stale).unwrap();
    let mut child = Command::new("flock")
        .arg("-F")
        .arg(_temp.path().join(".aida/review-watch/admission.lock"))
        .args(["sh", "-c", "echo held; cat >/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "held\n");
    let unknown = || {
        let err = store
            .dir
            .admission_lock("train selecting members")
            .err()
            .unwrap();
        assert!(is_busy(&err) && err.to_string().contains("activity and age unknown"));
    };
    unknown();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let _held = store
        .dir
        .admission_lock_with(|_| Err(std::io::Error::from_raw_os_error(libc::ENOSPC)))
        .unwrap();
    unknown();
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-1392.AC1 | ai:codex
#[test]
fn task3892_rollover_pause_and_admission_hub() {
    let (_temp, store) = fixture();
    let now = chrono::Utc::now();
    pause::fixture_change(&store, &pause_for("cutover", "1h"), "advisor-a", now).unwrap();
    let mut journal: serde_json::Value =
        serde_json::from_slice(&store.dir.read("pause.json").unwrap().unwrap()).unwrap();
    journal["future"] = true.into();
    journal["events"][0]["pause"]["future"] = true.into();
    store
        .dir
        .write("pause.json", &serde_json::to_vec(&journal).unwrap())
        .unwrap();
    assert_eq!(
        pause::current(&store, now).unwrap().unwrap().reason,
        "cutover"
    );

    let hub = serde_json::json!({
        "repository": "org/repo", "url": "https://example.org/org/repo",
        "reference": "refs/heads/admission"
    });
    let expected: admission::Hub = serde_json::from_value(hub.clone()).unwrap();
    let mut future = hub;
    future["future"] = true.into();
    let change = change(1, 1, false);
    pause::fixture_change(&store, &pause::Control::Resume, "advisor-a", now).unwrap();
    dispatch(select(&store, &change, None, 1).unwrap());
    let mut state: serde_json::Value =
        serde_json::from_slice(&store.dir.read(STATE).unwrap().unwrap()).unwrap();
    state["entries"][change.key()]["attempts"][0]["admission_hub"] = future;
    store
        .dir
        .write(STATE, &serde_json::to_vec(&state).unwrap())
        .unwrap();
    assert_eq!(
        store.load().unwrap().entries[&change.key()].attempts[0].admission_hub,
        Some(expected)
    );
}

// trace:TASK-b6b1278890774ef993d2ebc327862470-1392.AC2 | ai:codex
#[test]
fn task3892_retry_deadline_and_counter_persist_together() {
    let due = chrono::Utc::now();
    let (_temp, store) = fixture();
    let change = change(1, 1, false);
    dispatch(select(&store, &change, None, 1).unwrap());
    for (count, deadline) in [(0, None), (0, Some(due)), (1, None), (2, Some(due))] {
        store
            .transaction(&change.key(), |state| {
                state.entries.get_mut(&change.key()).unwrap().attempts[0].pickup = PickupRetry {
                    pickup_retries: count,
                    pickup_retry_at: deadline,
                };
                Ok(())
            })
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&store.dir.read(STATE).unwrap().unwrap()).unwrap();
        let attempt = &json["entries"][change.key()]["attempts"][0];
        let used = count != 0 || deadline.is_some();
        assert_eq!(attempt.get("pickup_retries").is_some(), used);
        assert_eq!(attempt.get("pickup_retry_at").is_some(), used);
        let loaded = store.load().unwrap();
        let pickup = &loaded.entries[&change.key()].attempts[0].pickup;
        assert_eq!(
            (pickup.pickup_retries, pickup.pickup_retry_at),
            (count, deadline)
        );
    }
}

// trace:BUG-2758 | ai:codex
#[test]
fn bug2758_rollover_loads_additive_fields_and_omits_zero_retries() {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    dispatch(select(&store, &c, None, 1).unwrap());
    let bytes = store.dir.read(STATE).unwrap().unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    json["future_state"] = true.into();
    let entry = &mut json["entries"][c.key()];
    entry["future_entry"] = 1.into();
    let attempt = &mut entry["attempts"][0];
    assert!(attempt.get("pickup_retries").is_none());
    attempt["future_attempt"] = serde_json::json!({"extra": ["value"]});
    store
        .dir
        .write(STATE, &serde_json::to_vec(&json).unwrap())
        .unwrap();
    assert_eq!(
        store.load().unwrap().entries[&c.key()].attempts[0]
            .pickup
            .pickup_retries,
        0
    );

    store
        .transaction(&c.key(), |state| {
            state.entries.get_mut(&c.key()).unwrap().attempts[0]
                .pickup
                .pickup_retries = 2;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        store.load().unwrap().entries[&c.key()].attempts[0]
            .pickup
            .pickup_retries,
        2
    );
}

// Local half of the head-keyed hold: no liveness probe, same head held until
// --release, a moved head dispatched, and the old head's verdict not counted.
// trace:BUG-2763.AC1 | ai:claude
// trace:BUG-2763.AC2 | ai:codex
#[test]
fn bug2763_exited_hold_is_scoped_to_reviewed_head() {
    let (_temp, store) = fixture();
    let old = change(1, 1, false);
    let new = change(1, 2, false);
    let first = dispatch(select(&store, &old, None, 1).unwrap());
    store
        .transaction("PR-1", |state| {
            let attempt = attempt_mut(state, "PR-1", &first.token).unwrap();
            attempt.phase = Phase::Exited;
            attempt.setup_retry = true;
            attempt.spawning = true;
            Ok(())
        })
        .unwrap();
    let Action::Skip(reason) = select(&store, &old, None, 1).unwrap() else {
        panic!("expected same-head hold");
    };
    assert!(reason.contains("aida review watch --release PR-1"));
    let next = dispatch(select(&store, &new, None, 1).unwrap());
    assert_eq!(next.head, new.head);
    let verdicts = Directory::open(&store.runtime.path().join("review-verdicts")).unwrap();
    write_verdict(
        &verdicts.path().join("PR-1.json"),
        &verdict_json(&old.head, "approved"),
    );
    let history = store.history_for_head("PR-1", &new.head).unwrap();
    assert!(history.conclusive(&old.head));
    assert!(!history.conclusive(&new.head));
}

/// AC2: the forge scan is slow (a stub forge that sleeps per PR), and a ship
/// and a manual train are each admitted while a PR's forge read is still in
/// flight. Only the decision takes the claim: a ship holding exclusive
/// admission at that moment defers the decision to the next pass.
// trace:BUG-2765 | ai:claude
#[test]
fn bug2765_ship_and_manual_train_admitted_during_a_slow_forge_scan() {
    use std::time::Duration;
    let (temp, store) = fixture();
    let root = temp.path().to_path_buf();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[admission]\nwait_secs = 5\n",
    )
    .unwrap();
    let mut admission = None;
    assert_eq!(hold_admission(&root, &mut admission, false).unwrap(), None);
    assert_eq!(
        bug2703_loop_claims(&root),
        vec!["legacy review-watch".to_string()]
    );
    let mut claim = PassClaim::new(&root, &mut admission);
    claim.release("pass setup");
    let mut pass = service::PassCounts::default();
    let mut watched = Watched::default();
    let mut held_ship = None;
    let result = watch_pass(
        &store,
        &mut claim,
        vec![
            change(1, 1, false),
            change(2, 2, false),
            change(3, 3, false),
        ],
        &mut pass,
        &mut watched,
        |change, claim| {
            // A waiter arrives as this PR's forge read starts.
            let (tx, rx) = std::sync::mpsc::channel();
            let waiter = root.clone();
            let id = change.id;
            std::thread::spawn(move || {
                let got = if id == 2 {
                    crate::admission_owner::manual_train_admission(&waiter, false, &[])
                } else {
                    crate::admission_owner::ship_admission(&waiter)
                };
                let _ = tx.send(got.map(|c| c.expect("waiter holds its own claim")));
            });
            // The stub forge: one slow `gh pr view` per PR.
            std::thread::sleep(Duration::from_millis(1500));
            let got = rx
                .try_recv()
                .expect("admitted while the forge read was in flight")
                .unwrap();
            // PR-1's ship and PR-2's train finish; PR-3's ship still holds.
            if id == 3 {
                held_ship = Some(got);
            } else {
                drop(got);
            }
            match claim.decide(&change, || unreachable!("snapshot is fresh"))? {
                Some(reason) => {
                    assert!(reason.contains("admission yielded"), "{reason}");
                    Ok(Admission::Skipped("deferred"))
                }
                None => {
                    assert!(bug2703_loop_claims(&root).contains(&"legacy review-watch".into()));
                    Ok(Admission::Settled)
                }
            }
        },
    );
    result.unwrap();
    assert!(watched.refused.is_empty(), "{:?}", watched.refused);
    assert_eq!(pass.skipped["deferred"], vec!["PR-3".to_string()]);
    // The other two were decided (settled) under the retaken claim.
    assert_eq!(
        pass.skipped["skipped"],
        vec!["PR-1".to_string(), "PR-2".to_string()]
    );
    // The claim is given up after every decision.
    assert!(claim.claim.is_none());
    assert_eq!(
        bug2703_loop_claims(&root),
        vec!["manual train/ship".to_string()]
    );
    drop(held_ship);
}

/// AC1: under the claim, a snapshot older than the bound is rechecked by a
/// re-read made with the claim released; a moved change is not decided.
// trace:BUG-2765 | ai:claude
#[test]
fn bug2765_stale_snapshot_is_reread_outside_the_claim() {
    let (temp, _store) = fixture();
    let root = temp.path().to_path_buf();
    let stale = std::time::Instant::now() - SNAPSHOT_TTL - std::time::Duration::from_secs(1);
    let c = change(7, 7, false);
    let mut admission = None;
    let mut claim = PassClaim::new(&root, &mut admission);
    claim.observed = stale;
    let current = claim
        .decide(&c, || {
            assert!(
                bug2703_loop_claims(&root).is_empty(),
                "re-read under the claim"
            );
            Ok(c.clone())
        })
        .unwrap();
    assert_eq!(current, None);
    assert!(
        claim.claim.is_some(),
        "an unchanged change is decided under the claim"
    );
    claim.release("test");
    for (reread, want) in [
        (
            Ok(change(7, 8, false)),
            "change moved during the forge scan",
        ),
        (
            Err(anyhow::anyhow!("gh down")),
            "forge re-read refused: gh down",
        ),
    ] {
        let reason = claim.decide(&c, || reread).unwrap().unwrap();
        assert!(reason.contains(want), "{reason}");
        assert!(claim.claim.is_none(), "no decision on a moved change");
    }
}

/// AC3: a hold longer than the bound is logged, naming its phase.
// trace:BUG-2765 | ai:claude
#[test]
fn bug2765_long_admission_hold_warns_with_its_phase() {
    let (temp, _store) = fixture();
    let mut admission = None;
    assert_eq!(
        hold_admission(temp.path(), &mut admission, false).unwrap(),
        None
    );
    let mut claim = PassClaim::new(temp.path(), &mut admission);
    assert_eq!(claim.release("pass setup"), None, "a short hold is quiet");
    assert_eq!(
        claim
            .decide(&change(1, 1, false), || unreachable!())
            .unwrap(),
        None
    );
    claim.since = Some(std::time::Instant::now() - HOLD_WARN - std::time::Duration::from_secs(5));
    let warning = claim.release("dispatch decision for PR-1").unwrap();
    assert!(
        warning.contains("during dispatch decision for PR-1"),
        "{warning}"
    );
    assert!(warning.contains("admission held 35s"), "{warning}");
    assert_eq!(claim.release("again"), None, "nothing held, nothing logged");
}

/// r1 F1/F2: the production `admit_change`, given the pass claim, makes its
/// forge reads (the base probe's fetch) without the claim, then decides and
/// launches the review under it; a stale head's `update-branch` (a forge
/// write) also runs under it. Every fake forge, Git and launcher call logs
/// whether the watcher's claim was held at that moment.
// trace:BUG-2765 | ai:claude
#[test]
fn bug2765_admit_change_reads_unclaimed_then_writes_under_the_claim() {
    admit_change_fixture(false, false);
}

// trace:STORY-3134 | ai:codex
#[test]
fn story_3134_review_watch_refuses_before_claim_and_dispatches_after_reset() {
    admit_change_fixture(false, true);
}

include!("task_3691_review_watch_admission_tests.rs");

fn admit_change_fixture(reprobe_rework: bool, outage: bool) {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (root, hub, bin) = (
        temp.path().join("repo"),
        temp.path().join("hub.git"),
        temp.path().join("bin"),
    );
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&bin).unwrap();
    let real_git = crate::find_executable_on_path("git").expect("git on PATH");
    let git_run = |cwd: &Path, args: &[&str]| -> String {
        let out = Command::new(&real_git)
            .args(crate::test_git::git_command().get_args())
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().into()
    };
    git_run(
        temp.path(),
        &["init", "-q", "--bare", "-b", "main", hub.to_str().unwrap()],
    );
    git_run(&root, &["init", "-q", "-b", "main"]);
    git_run(&root, &["config", "user.name", "fixture"]);
    git_run(&root, &["config", "user.email", "fixture@test"]);
    std::fs::write(root.join("own.rs"), "initial").unwrap();
    if reprobe_rework {
        crate::test_env::write_project_config_fixture(&root, "[review]\nfreshness = 'fast'\n");
    }
    git_run(&root, &["add", "."]);
    git_run(&root, &["commit", "-q", "-m", "initial"]);
    git_run(&root, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(root.join("own.rs"), "feature").unwrap();
    git_run(&root, &["commit", "-qam", "feature"]);
    let head = git_run(&root, &["rev-parse", "HEAD"]);
    git_run(&root, &["checkout", "-q", "main"]);
    git_run(&root, &["remote", "add", "origin", hub.to_str().unwrap()]);
    git_run(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git_run(
        &root,
        &["push", "-q", "origin", "main", "feature:refs/pull/1/head"],
    );
    let q = |p: &Path| crate::sh_single_quote(&p.to_string_lossy());
    let log = temp.path().join("calls.log");
    let claimed = format!(
        "if grep -qs 'legacy review-watch' {}/*.json; then c=held; else c=free; fi\n",
        q(&root.join(".aida/admission-owner"))
    );
    crate::test_exec::write_executable(&bin.join("git"), &format!(
        "#!/bin/sh\n{claimed}if [ \"$1 $2 $3\" = 'remote get-url origin' ]; then echo https://github.com/owner/repo.git; exit 0; fi\nif [ \"$1\" = fetch ]; then echo \"fetch claim=$c\" >> {log}; shift 5; exec {git} fetch --no-write-fetch-head --no-tags -- {hub} \"$@\"; fi\n\
         case \"$1 $2\" in 'merge-base refs/aida/review-watch/'*|'diff --no-renames') echo \"$1\" >> {log};; esac\nexec {git} \"$@\"\n",
        log = q(&log), hub = q(&hub), git = q(&real_git)));
    crate::test_exec::write_executable(&bin.join("gh"), &format!(
        "#!/bin/sh\n{claimed}echo \"gh $1 $2 $3 claim=$c\" >> {log}\n[ \"$1 $2\" = 'pr update-branch' ]\n",
        log = q(&log)));
    let launcher = bin.join("launcher");
    crate::test_exec::write_executable(
        &launcher,
        &format!(
            "#!/bin/sh\n{claimed}echo \"launch $1 $2 claim=$c\" >> {log}\n",
            log = q(&log)
        ),
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &root,
        "advisor",
        &["reviewer"],
        &[
            ("PATH", Some(path.as_str())),
            ("HOME", Some(temp.path().to_str().unwrap())),
            ("AIDA_HOME", Some(temp.path().to_str().unwrap())),
            ("GH_REPO", None),
            ("AIDA_BIN", None),
        ],
    );
    let parent = crate::gate::seat_authority::test_support::mint_grant_for(
        &root,
        crate::test_env::HERMETIC_TEST_USER,
        "advisor",
        &["reviewer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &parent);
    let repo = forge::Repository::load(&root).unwrap();
    let store = Store::open(&root, &repo.identity).unwrap();
    let mut args = ReviewWatchArgs {
        control: None,
        once: true,
        interval: 1,
        max_concurrent: Some(2),
        vendor: None,
        release: None,
        launch_reservation: None,
    };
    let mut fresh = forge::Change {
        id: 1,
        head: head.clone(),
        head_branch: Some("feature".into()),
        overlap: None,
        behind: None,
        ..change(1, 1, false)
    };
    if reprobe_rework {
        use crate::gate::{
            ledger::{self, ChangeKey, EventBody},
            review_freshness as freshness,
        };
        env.unset_key(crate::gate::seat_authority::GRANT_ENV);
        let ancestor = git_run(&root, &["rev-parse", "main"]);
        std::fs::write(root.join("own.rs"), "conflicting base edit").unwrap();
        git_run(&root, &["commit", "-qam", "conflicting base"]);
        let old = git_run(&root, &["rev-parse", "main"]);
        git_run(&root, &["push", "origin", "main"]);
        assert_eq!(repo.probe(&root, &mut fresh).unwrap(), old);
        assert_eq!(fresh.conflict, Some(true));
        freshness::record(
            &root,
            fresh.id,
            &head,
            freshness::Freshness::Fast,
            freshness::REWORK_ROUTED,
            serde_json::json!({"subjects": ["STORY-1"], "base": old}),
        )
        .unwrap();
        let rewind = format!("+{ancestor}:refs/heads/main");
        git_run(&root, &["push", hub.to_str().unwrap(), &rewind]);
        std::fs::write(&log, "").unwrap();
        let result = admit_change(
            &root,
            &repo,
            &store,
            &args,
            &mut Vec::new(),
            &update::AuthorLiveness::default(),
            fresh,
            None,
            None,
            chrono::Utc::now(),
        );
        let events = ledger::checked::read_change_events(
            &ledger::store_root(&root).unwrap(),
            ChangeKey::pr(1),
            &mut ledger::checked::Budget::default(),
        )
        .unwrap();
        assert!(events.iter().any(|event| {
            event.head.as_deref() == Some(head.as_str())
                && matches!(&event.body, EventBody::FreshnessDecision { decision, proof, .. }
                    if decision == freshness::REWORK_CLEARED && proof["base"].as_str() == Some(ancestor.as_str()))
        }), "admission must clear the receipt against the rewound base {ancestor}");
        let refused = result.expect_err("fixture has no reviewer grant");
        assert!(refused.to_string().contains("no valid parent seat grant"));
        assert_eq!(freshness::rework_receipt(&root, 1, &head).unwrap(), None);
        // Receipt re-probe, then ordinary probe. Neither needs merge-base or diff.
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls, "fetch claim=free\nfetch claim=free\n");
        return;
    }
    // PR-2: a stale head already notified, whose author has no live session.
    let stale = forge::Change {
        id: 2,
        head_branch: Some("gone".into()),
        ..change(2, 2, true)
    };
    let Action::Notify(notice) = select(&store, &stale, None, 2).unwrap() else {
        panic!("a stale overlapping head is notified first")
    };
    deliver(&root, &notice).unwrap();
    store
        .transaction(&stale.key(), |state| {
            let entry = state.entries.get_mut(&stale.key()).unwrap();
            entry.notices.get_mut(&stale.head).unwrap().sent = true;
            Ok(())
        })
        .unwrap();
    let mut admission = None;
    let mut claim = PassClaim::new(&root, &mut admission);
    let authors = update::AuthorLiveness::default();
    let mut children = Vec::new();
    let now = chrono::Utc::now();
    let second = chrono::Duration::seconds(1);
    let reset = now + second;
    let vendor = crate::session::HeadlessVendor::Codex.as_str();
    if outage {
        env.set_key("AIDA_HEADLESS_VENDOR", vendor);
        crate::vendor_outage::record(
            &root,
            &crate::vendor_outage::Outage::new(vendor, Some(reset), "fixture usage limit".into()),
        )
        .unwrap();
        for vendor_override in [None, Some(vendor.to_string())] {
            args.vendor = vendor_override;
            assert_eq!(
                admit_change(
                    &root,
                    &repo,
                    &store,
                    &args,
                    &mut children,
                    &authors,
                    fresh.clone(),
                    Some(&launcher),
                    Some(&mut claim),
                    now,
                )
                .unwrap(),
                Admission::Skipped("vendor outage")
            );
        }
        let entry = &store.load().unwrap().entries[&fresh.key()];
        let until = reset.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
        assert!(entry
            .skipped
            .as_ref()
            .unwrap()
            .line
            .contains(&format!("`{vendor}` is unavailable until {until}")));
        assert!(entry.attempts.is_empty());
        assert!(children.is_empty());
        assert!(claim.claim.is_none());
        assert!(!log.exists(), "refused before probing or launching");
        args.vendor = Some(crate::session::HeadlessVendor::Claude.as_str().to_string());
    }
    let mut admit = |c: &forge::Change, claim: &mut PassClaim<'_>, args: &ReviewWatchArgs, now| {
        admit_change(
            &root,
            &repo,
            &store,
            args,
            &mut children,
            &authors,
            c.clone(),
            Some(&launcher),
            Some(claim),
            now,
        )
        .unwrap()
    };
    assert!(matches!(
        admit(&stale, &mut claim, &args, now),
        Admission::Settled
    ));
    assert!(claim.claim.is_none(), "given up before the report");
    args.vendor = None;
    assert!(matches!(
        admit(&fresh, &mut claim, &args, reset + second),
        Admission::Admitted
    ));
    assert!(claim.claim.is_some(), "the launch runs under the claim");
    if outage {
        let state = store.load().unwrap();
        assert_eq!(
            state.entries[&fresh.key()].attempts[0].vendor.as_deref(),
            Some(vendor)
        );
    }
    for dispatcher in &mut children {
        dispatcher.child.wait().unwrap();
    }
    claim.release("test");
    let calls = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(
        lines,
        vec![
            "gh pr update-branch 2 claim=held",
            "fetch claim=free",
            "launch review watch claim=held",
        ],
        "{calls}"
    );
}

// An integration-base PR's reviewer runs on the integration track; any other
// base leaves the child's track as review-watch's own.
// trace:BUG-2946 | ai:claude
#[test]
fn bug2946_track_for_base_maps_only_integration() {
    assert_eq!(track_for_base("integration"), Some("integration"));
    assert_eq!(track_for_base("main"), None);
    assert_eq!(track_for_base("feature/parent"), None);
}

// trace:BUG-2946 | ai:claude
#[test]
fn bug2946_reviewer_child_runs_on_its_pr_base_track() {
    let track = |base: &str| {
        let mut command = Command::new("true");
        set_reviewer_track(&mut command, base);
        command
            .get_envs()
            .find(|(key, _)| *key == "AIDA_TRACK")
            .map(|(_, value)| value.map(|v| v.to_owned()))
    };
    assert_eq!(track("integration"), Some(Some("integration".into())));
    assert_eq!(track("main"), None);
}

// A pickup that used all its retries is shown as exhausted. trace:TASK-3883 | ai:claude
mod task3883_capped_pickup {
    use super::*;
    use crate::forge_observed::Observed::Known;
    use crate::gate::review_verdict::VerdictKind;
    use crate::pr_state::{classify, Ci, PrFacts, PrState, Verdict};
    fn exited(head: u64, retries: u8) -> Attempt {
        let (_temp, store) = fixture();
        let mut a = dispatch(select(&store, &change(1, head, false), None, 1).unwrap());
        (a.phase, a.pickup.pickup_retries) = (Phase::Exited, retries);
        let mut gone = Command::new("true").spawn().unwrap();
        a.identity = Some(Identity::child(&gone).unwrap());
        gone.wait().unwrap();
        a.diagnostic = Some("review-watch lock busy: admission.lock".into());
        a
    }
    #[rustfmt::skip]
    fn observe(attempts: Vec<Attempt>, verdict: Option<VerdictKind>) -> PrFacts {
        let (_temp, store) = fixture();
        let mut state = store.load().unwrap();
        state.entries.entry("PR-1".into()).or_default().attempts = attempts;
        let head = format!("{:040x}", 1);
        let mut f = PrFacts { observed_at: String::new(), project: String::new(), number: 1,
            head: head.clone(), observed_head: head.clone(), base: "b".repeat(40),
            workflow: Known("w".into()), workflow_fresh: true, open: Known(true), mergeable: Known(true),
            behind: false, ci: Known(Ci::Green), held: Known(false), operation_owner: None,
            unsafe_evidence: None, policy_ruling: None, attempts: 0, retry_backoff: false,
            verdict: verdict.map(|kind| Verdict { head, kind, identity: "r".into(), attested: true }),
            retry_exhausted: false, owners: crate::pr_state::Owners { advisor: vec!["a".into()],
                implementer: vec!["i".into()], reviewer: vec!["r".into()], train: vec!["t".into()] } };
        apply_pr_state_snapshot(&PrStateSnapshot(Some(state), Vec::new(), None), &mut f);
        f
    }
    #[test]
    fn task3883_capped_pickup_exhausted_only_at_current_head_without_retries_left() {
        let f = observe(vec![exited(1, PICKUP_RETRY_LIMIT)], None);
        assert!(f.retry_exhausted && !f.retry_backoff, "{f:?}");
        assert_eq!(classify(f).reason, "review retry policy exhausted");
        let f = observe(vec![exited(1, PICKUP_RETRY_LIMIT - 1)], None);
        assert!(!f.retry_exhausted && f.retry_backoff, "{f:?}");
        let f = observe(vec![exited(0, PICKUP_RETRY_LIMIT)], None);
        assert!(!f.retry_exhausted, "an older head never counts: {f:?}");
    }
    #[test]
    fn task3883_later_conclusive_verdict_wins_over_capped_pickup() {
        let capped = || exited(1, PICKUP_RETRY_LIMIT);
        let approved = Some(VerdictKind::Approved);
        let mut later = capped();
        (later.phase, later.diagnostic) = (Phase::Completed, None);
        let f = observe(vec![capped(), later], approved);
        assert!(!f.retry_exhausted, "{f:?}");
        let f = observe(vec![capped()], approved);
        assert_eq!(classify(f).state, PrState::ReadyForTrain);
    }
}

// trace:BUG-3078 | ai:claude
#[path = "bug_3078_s2a_filter_held_tests.rs"]
mod bug_3078_s2a;

// trace:BUG-3135 | ai:codex
#[test]
fn bug_3135_watch() {
    bug_3135_check_log("Completed", |_| None);
}

pub(crate) fn bug_3135_check_log(status: &str, mut command: impl FnMut(&str) -> Option<Command>) {
    let (_temp, store) = fixture();
    let c = change(1, 1, false);
    let mut gone = Command::new("true").spawn().unwrap();
    let dead = Identity::child(&gone).unwrap();
    gone.wait().unwrap();
    let mut attempt = dispatch(select(&store, &c, None, 1).unwrap());
    let reason = command("PR-1")
        .map(|cmd| pickup_log(cmd, &store, "PR-1", &attempt))
        .unwrap_or_else(|| format!("{REVIEW_STORY_RETRY} forge down"));
    for retry in 0..=3 {
        assert_eq!(attempt.pickup.pickup_retries, retry);
        execute_reservation(
            &store,
            "PR-1",
            &attempt.token,
            |_| Ok(()),
            |_| anyhow::bail!("queue work exited exit status: 1: {reason}"),
        )
        .unwrap_err();
        let receipt = |due| {
            store
                .transaction("PR-1", |state| {
                    let a = &mut state.entries.get_mut("PR-1").unwrap().attempts[0];
                    a.identity = Some(dead.clone());
                    if due {
                        a.pickup.pickup_retry_at = Some(chrono::Utc::now());
                    }
                    Ok(())
                })
                .unwrap()
        };
        receipt(false);
        let before = chrono::Utc::now();
        let (action, admission) = select_with_coverage(&store, &c, None, 1, || None).unwrap();
        if retry == 3 {
            assert!(matches!(action, Action::Skip(reason) if reason.contains("retry cap")));
            break;
        }
        assert!(
            matches!(&admission, Admission::Held { why, .. } if why.contains("backoff") && why.contains(&reason)),
            "{admission:?}"
        );
        let deadline = store.load().unwrap().entries["PR-1"].attempts[0]
            .pickup
            .pickup_retry_at
            .unwrap();
        let delay = chrono::Duration::seconds(60 << retry);
        assert!(deadline >= before + delay && deadline <= chrono::Utc::now() + delay);
        receipt(true);
        attempt = dispatch(select(&store, &c, None, 1).unwrap());
    }
    let c = change(2, 1, false);
    let a = dispatch(select(&store, &c, None, 1).unwrap());
    let held = command("PR-2")
        .map(|cmd| pickup_log(cmd, &store, "PR-2", &a))
        .unwrap_or_else(|| format!("{REVIEW_STORY_HELD} STORY-1 (Completed)"));
    assert!(
        held.contains(REVIEW_STORY_HELD) && held.contains(status),
        "{held}"
    );
    execute_reservation(
        &store,
        "PR-2",
        &a.token,
        |_| Ok(()),
        |_| anyhow::bail!("{held}"),
    )
    .unwrap_err();
    assert!(
        matches!(select(&store, &c, None, 1).unwrap(), Action::Skip(reason) if reason.contains(&held))
    );
}

fn pickup_log(mut cmd: Command, store: &Store, key: &str, attempt: &Attempt) -> String {
    let name = log_name(key, &attempt.token);
    let logs = Directory::open(&store.dir.path().join("logs")).unwrap();
    let file = logs.file(&name, true).unwrap();
    cmd.stdout(Stdio::from(file.try_clone().unwrap()))
        .stderr(Stdio::from(file));
    assert!(!cmd.status().unwrap().success());
    let text = std::fs::read_to_string(logs.path().join(&name)).unwrap();
    let reason = log_tail(store, &name).unwrap();
    eprintln!("{text}kept {reason}");
    if key == "PR-1" {
        assert_ne!(text.lines().next(), text.lines().last());
        assert!(text.lines().last().unwrap().contains("help:"));
        assert!(reason.contains(REVIEW_STORY_RETRY) && reason.contains("unavailable"));
    }
    reason
}

// trace:BUG-3162 | ai:codex
mod bug_3162 {
    use super::*;
    use crate::gate::{review_marker, review_verdict, seat_authority};
    use serde_json::{json, Value};

    struct Fixture {
        _env: crate::test_env::AmbientGuard,
        temp: tempfile::TempDir,
        head: String,
        repo: forge::Repository,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let path = format!("{}:/usr/bin:/bin", root.display());
            let gh = root.join("gh");
            let env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
                root,
                "advisor",
                &["reviewer"],
                &[
                    ("PATH", Some(&path)),
                    ("AIDA_TEST_GH_BINARY", gh.to_str()),
                    ("GH_REPO", None),
                ],
            );
            let base = crate::test_git::commit_fixture(root);
            let git = |args: &[&str]| {
                let out = crate::test_git::git_command()
                    .current_dir(root)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            };
            git(&[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repo.git",
            ]);
            git(&["checkout", "-qb", "topic"]);
            git(&["commit", "--allow-empty", "-m", "change (BUG-81)"]);
            let head = git(&["rev-parse", "HEAD"]);
            git(&["checkout", "-q", "main"]);
            git(&["update-ref", "refs/remotes/origin/main", &base]);
            git(&["update-ref", "refs/pull/1/head", &head]);
            crate::test_exec::write_executable(
                &root.join("git"),
                r#"#!/bin/sh
if [ "$1" = fetch ]; then
    shift 5
    exec /usr/bin/git -c maintenance.auto=false -c gc.auto=0 fetch --no-write-fetch-head --no-tags -- . "$@"
fi
if [ "$1" = -C ] && [ "$3 $4 $5 $6" = "ls-remote --symref origin HEAD" ]; then
    exec /usr/bin/git -C "$2" ls-remote --symref . HEAD
fi
exec /usr/bin/git "$@"
"#,
            );
            crate::test_exec::write_executable(
                &gh,
                r#"#!/usr/bin/python3
import json, os, sys
a = sys.argv[1:]
if a == ["--version"]:
    print("gh version 2.60.0")
    sys.exit()
open("calls","a").write(" ".join(a)+"\n")
if a[:2] == ["api", "rate_limit"]:
    print(open("budget").read())
elif a[:2] == ["pr", "list"]:
    if os.path.exists("refuse-list"):
        sys.exit(open("refuse-list").read() or "GraphQL: API rate limit already exceeded")
    rows = json.load(open("rows"))
    if os.path.exists("refuse-notice"):
        rows[0].pop("headRefName")
    print(json.dumps(rows))
elif a[:2] == ["pr", "update-branch"]:
    sys.exit("API rate limit exceeded for account")
elif a[:2] == ["pr", "view"]:
    if a[2] == "2" and os.path.exists("bad-state"):
        open(".aida/review-watch/state.json","w").write("invalid")
    if (os.path.exists("refuse-view") or
        (os.path.exists("refuse-notice") and open("calls").read().count("pr view") >= 3) or
        (a[2] == "2" and os.path.exists("refuse-second")) or
        ("url,state,headRefOid,labels" in a and os.path.exists("refuse-hold"))):
        sys.exit("API rate limit exceeded for account")
    print(json.dumps(json.load(open("rows"))[int(a[2])-1]))
elif "check-runs" in a[-1]:
    print('{"total_count":0,"check_runs":[]}')
elif "/status?" in a[-1]:
    statuses = [{"context":"build","state":"success"}] if os.path.exists("green") else []
    print(json.dumps({"sha":json.load(open("rows"))[0]["headRefOid"],"total_count":len(statuses),"statuses":statuses}))
else:
    sys.exit(1)
"#,
            );
            let repo = forge::Repository::load(root).unwrap();
            std::fs::create_dir_all(root.join(".aida/review-verdicts")).unwrap();
            let f = Self {
                _env: env,
                temp,
                head,
                repo,
            };
            f.budget(90, 90);
            f.rows(1);
            f
        }

        fn root(&self) -> &Path {
            self.temp.path()
        }

        fn budget(&self, core: u64, graphql: u64) {
            let data = json!({"resources":{"core":{"limit":100,"remaining":core},
                "graphql":{"limit":100,"remaining":graphql}}});
            std::fs::write(self.root().join("budget"), data.to_string()).unwrap();
        }

        fn rows(&self, count: u64) {
            let rows: Vec<_> = (1..=count)
                .map(|n| {
                    json!({
                        "number": n, "url":format!("https://github.com/owner/repo/pull/{n}"),
                        "headRefOid":self.head, "headRefName":format!("topic-{n}"),
                        "baseRefName":"main", "isDraft":n>13, "state":"OPEN",
                        "author":{"login":"writer"}, "title":format!("change (BUG-{n})"),
                        "labels":[], "statusCheckRollup":[], "mergeable":"MERGEABLE"
                    })
                })
                .collect();
            std::fs::write(self.root().join("rows"), json!(rows).to_string()).unwrap();
        }

        fn calls(&self) -> String {
            let file = self.root().join("calls");
            let calls = std::fs::read_to_string(&file).unwrap_or_default();
            std::fs::write(file, "").unwrap();
            calls
        }

        fn args(once: bool) -> ReviewWatchArgs {
            ReviewWatchArgs {
                once,
                interval: 1,
                control: None,
                max_concurrent: None,
                vendor: Some("codex".into()),
                release: None,
                launch_reservation: None,
            }
        }

        fn watch(&self, once: bool) -> Result<()> {
            run_with_program(&Self::args(once), self.root(), None).map(|_| ())
        }

        fn lease(&self, branch: &str, scope: &str) -> crate::leases::SessionLease {
            let pid = std::process::id();
            let lease: crate::leases::SessionLease = serde_json::from_value(json!({
                "id":"abc123def456", "scope":scope, "slug":"fixture", "owner":"fixture",
                "worktree_path":self.root(), "branch":branch, "started_at":chrono::Utc::now(),
                "hostname":crate::coordination::hostname(), "role":"implementer", "active_pid":pid,
                "active_pid_start_time":crate::process_probe::process_start_identity(pid),
                "pid_namespace":crate::agent_registry::current_pid_namespace(),
                "holder_record":serde_json::to_string(&aida_core::proc_identity::HolderRecord::capture(pid)).unwrap()
            })).unwrap();
            let path = crate::leases::lease_path(self.root(), &lease.id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, toml::to_string(&lease).unwrap()).unwrap();
            lease
        }

        fn verdict(&self, word: &str, identity: &str) {
            let grant_id = seat_authority::test_support::mint_grant_for(
                self.root(),
                crate::test_env::HERMETIC_TEST_USER,
                "reviewer",
                &[],
            );
            let grant = seat_authority::read_grant(&grant_id).unwrap();
            let attestation = review_verdict::RecorderAttestation {
                sha: self.head.clone(),
                seat: Some("reviewer".into()),
                grant_id: Some(grant_id),
                identity: vec![format!("session:{identity}")],
                grant_binding: grant.binding.clone(),
                ..Default::default()
            };
            write_verdict(
                &self.root().join(".aida/review-verdicts/PR-1.json"),
                &json!({
                    "schema_version":1, "pr":1, "verdict":word, "head_sha":self.head,
                    "recorded_by":"reviewer", "recorded_at":chrono::Utc::now().to_rfc3339(),
                    "summary":"reviewed", "spec_ids":["BUG-81"], "findings":[],
                    review_verdict::ATTESTATION_KEY:attestation
                }),
            );
        }
    }

    #[test]
    fn bug_3162_one_list() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        std::env::set_current_dir(f.root()).unwrap();
        let _transport = crate::review_pr_transport_fixture();
        f.lease("elsewhere", "BUG-99");
        let (process, stdin, exit) = bug2703_review_process();
        for n in 1..=13 {
            let mut marker =
                review_marker::Marker::for_this_process(n, Some(&f.head), None, "reviewer seat");
            marker.pid = process.pid;
            marker.pid_start = Some(process.start.clone());
            review_marker::write(f.root(), &marker).unwrap();
        }
        for count in [13, 15] {
            f.rows(count);
            run(&Fixture::args(true)).unwrap();
            let calls = f.calls();
            assert_eq!(calls.lines().count(), 2, "{calls}");
            assert!(!calls.contains("pr view"), "{calls}");
            assert!(skipped_changes(f.root()).is_empty());
        }
        drop(stdin);
        assert!(exit.join().unwrap().success());
        f.rows(1);
        std::fs::remove_file(crate::gate::review_marker::marker_path(f.root(), 1)).unwrap();
        f.verdict("APPROVED", "independent");
        run(&Fixture::args(true)).unwrap();
        let calls = f.calls();
        assert_eq!(
            calls.matches("state,title,author,mergedAt").count(),
            2,
            "{calls}"
        );
        assert_eq!(calls.lines().count(), 7, "{calls}");
        assert!(
            calls.contains("check-runs") && calls.contains("/status?"),
            "{calls}"
        );
    }

    #[test]
    fn bug_3162_deferred() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        f.rows(2);
        let lease = f.lease("topic-1", "BUG-2");
        f.watch(true).unwrap();
        let skipped = skipped_changes(f.root());
        assert_eq!(skipped.len(), 2);
        for (_, _, reason, _) in skipped {
            assert_eq!(
                reason,
                format!(
                    "deferred: implementer lane live ({}, {})",
                    lease.hostname, lease.id
                )
            );
        }
        assert!(!f.calls().contains("pr view"));
    }

    #[test]
    fn bug_3162_readiness() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let _transport = crate::review_pr_transport_fixture();
        let mut change = f.repo.discover(f.root()).unwrap().remove(0);
        change.behind = Some(0);
        change.overlap = Some(false);
        let live = ready::Live {
            root: f.root(),
            repo: &f.repo,
        };
        let read = || ready::evaluate(&change, &live).0.line(&change);
        let lease = f.lease("topic-1", "BUG-81");
        crate::gate::review_authority::record_authoring_lease(f.root(), &lease);
        let mut lines = Vec::new();
        for (word, identity) in [
            ("", ""),
            ("APPROVED", "independent"),
            ("APPROVED", lease.id.as_str()),
            ("request-changes", "independent"),
        ] {
            if !word.is_empty() {
                f.verdict(word, identity);
            }
            let direct = read();
            let _subject = crate::WatchSubject::enter(&change);
            assert_eq!(read(), direct);
            lines.push(direct);
        }
        assert!(lines[1].contains("no CI checks"), "{lines:?}");
        assert_ne!(lines[1], lines[2]);
        assert!(lines[3].contains("no approval"), "{lines:?}");
    }

    #[test]
    fn bug_3162_land() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let _transport = crate::review_pr_transport_fixture();
        f.verdict("APPROVED", "independent");
        let land = || {
            f.calls();
            let (_, decision) = crate::land::live_pass_with(f.root(), |prs, evidence| {
                let decision = evidence.approval(&prs[0]).unwrap();
                assert!(
                    matches!(decision, crate::land::Approval::Approved(_)),
                    "{decision:?}"
                );
                let _ = evidence.approval(&prs[0]).unwrap();
                (vec![], format!("{decision:?}"))
            })
            .unwrap();
            let calls = f.calls();
            assert_eq!(calls.lines().count(), 2, "{calls}");
            assert!(calls.contains("pr view 1"), "{calls}");
            (decision, calls)
        };
        let before = land();
        f.watch(true).unwrap();
        assert_eq!(land(), before);
        let listed = f.repo.discover(f.root()).unwrap().remove(0);
        f.calls();
        ready::live_approval(f.root(), &listed).unwrap();
        let calls = f.calls();
        assert_eq!(calls.matches("pr view 1").count(), 1, "{calls}");
    }

    #[test]
    fn bug_3162_scope() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let _transport = crate::review_pr_transport_fixture();
        f.rows(2);
        let change = f.repo.discover(f.root()).unwrap().remove(0);
        let read = |id| crate::review_pr_subject_from_forge(f.root(), id);
        let fail = || -> Result<()> {
            let _guard = crate::WatchSubject::enter(&change);
            assert_eq!(read(1)?.commit_subjects, ["change (BUG-81)"]);
            assert_eq!(read(2)?.head_ref, "topic-2");
            anyhow::bail!("fixture error")
        };
        assert_eq!(fail().unwrap_err().to_string(), "fixture error");
        assert_eq!(read(1).unwrap().head_ref, "topic-1");
        let calls = f.calls();
        assert_eq!(calls.matches("pr view").count(), 2, "{calls}");
    }

    #[test]
    fn bug_3162_rate_limit() {
        if let Some(out) = crate::test_env::run_path_isolated_test_output() {
            let log = String::from_utf8_lossy(&out.stderr);
            assert_eq!(log.matches("API rate limit").count(), 2, "{log}");
            assert_eq!(log.matches("discovery refused").count(), 1, "{log}");
            assert!(log.contains("13 open change(s)"), "{log}");
            assert!(!log.contains("PR-2:"), "{log}");
            return;
        }
        TEST_IDLE.set(true);
        for refusal in ["refuse-list", "refuse-view"] {
            let f = Fixture::new();
            f.rows(13);
            f.lease("elsewhere", "BUG-99");
            std::fs::write(f.root().join(refusal), "").unwrap();
            assert_eq!(f.watch(false).unwrap_err().to_string(), "idle 60");
            let calls = f.calls();
            let count = if refusal == "refuse-list" { 2 } else { 3 };
            assert_eq!(calls.lines().count(), count, "{calls}");
            let report: Value = serde_json::from_slice(
                &std::fs::read(f.root().join(".aida/review-watch/last-pass.json")).unwrap(),
            )
            .unwrap();
            assert!(report["stopped"]
                .as_str()
                .unwrap()
                .contains("API rate limit"));
            assert_eq!(report["refused"], 0);
            assert_eq!(
                report["changes"],
                if refusal == "refuse-list" { 0 } else { 13 }
            );
            assert_eq!(report["dispatched"], 0);
        }
    }

    // trace:BUG-3162 | ai:codex
    impl Fixture {
        fn flag(&self, name: &str) {
            std::fs::write(self.root().join(name), "").unwrap();
        }

        fn store(&self) -> Store {
            Store::open(self.root(), &self.repo.identity).unwrap()
        }

        fn last_pass(&self) -> Value {
            let path = self.root().join(".aida/review-watch/last-pass.json");
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        }
    }

    #[test]
    fn bug_3162_update_retry() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let store = f.store();
        let mut stale = f.repo.discover(f.root()).unwrap().remove(0);
        stale.behind = Some(1);
        stale.overlap = Some(true);
        let Action::Notify(notice) = select(&store, &stale, None, 2).unwrap() else {
            panic!("expected stale notice");
        };
        deliver(f.root(), &notice).unwrap();
        mark_notice_sent(&store, "PR-1", &f.head, &notice.message.id).unwrap();
        TEST_IDLE.set(true);
        for (writes, routes) in [(1, 0), (1, 1), (0, 1)] {
            if writes == 1 {
                assert_eq!(f.watch(false).unwrap_err().to_string(), "idle 60");
            } else {
                f.watch(true).unwrap();
            }
            let mail = aida_core::mailbox::read_local_messages(f.root()).unwrap();
            assert_eq!(
                mail.iter()
                    .filter(
                        |m| m.to == aida_core::mailbox::Recipient::Agent("advisor".into())
                            && m.subject
                                .as_deref()
                                .is_some_and(|s| s.contains(" with overlap; "))
                    )
                    .count(),
                routes
            );
            let calls = f.calls();
            assert_eq!(calls.matches("pr update-branch").count(), writes, "{calls}");
            assert!(skipped_changes(f.root())[0].2.contains("API rate limit"));
        }
    }

    #[test]
    fn bug_3162_unreadable_hold() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let _transport = crate::review_pr_transport_fixture();
        f.verdict("APPROVED", "independent");
        f.flag("green");
        f.watch(true).unwrap();
        let store = f.store();
        store
            .transaction("PR-1", |state| {
                let entry = state.entries.get_mut("PR-1").unwrap();
                let report = entry.readiness.as_mut().unwrap();
                assert_eq!(report.line, "ready");
                report.checked_at -= chrono::Duration::hours(1);
                let wake = entry.wakes.values_mut().next().unwrap();
                wake.sent = false;
                entry.sent_ids.remove(&wake.message.id);
                Ok(())
            })
            .unwrap();
        f.flag("refuse-hold");
        TEST_IDLE.set(true);
        assert_eq!(f.watch(false).unwrap_err().to_string(), "idle 60");
        let state = store.load().unwrap();
        let entry = &state.entries["PR-1"];
        let line = &entry.readiness.as_ref().unwrap().line;
        assert!(
            line.starts_with("not ready: merge-hold evidence unreadable"),
            "{line}"
        );
        assert!(entry.wakes.is_empty());
        let ps = crate::ps_integrate::ps_review_watch_ready_json(&readiness_reports(f.root()));
        assert!(ps[0]["readiness"].as_str().unwrap().contains(line), "{ps}");
        assert!(!ps.to_string().contains(": ready"));
        assert!(f.last_pass()["stopped"].is_string());
    }

    #[test]
    fn bug_3162_notice_receipts() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let _transport = crate::review_pr_transport_fixture();
        let path = f.root().join(".aida/review-verdicts/PR-1.json");
        let mut verdict = verdict_json(&f.head, "request-changes");
        verdict["rounds"] = json!([verdict_json(&"a".repeat(40), "request-changes")]);
        write_verdict(&path, &verdict);
        f.flag("refuse-notice");
        TEST_IDLE.set(true);
        assert_eq!(f.watch(false).unwrap_err().to_string(), "idle 60");
        let state = f.store().load().unwrap();
        let entry = &state.entries["PR-1"];
        assert!(entry.cap.as_ref().unwrap().sent);
        assert_eq!(entry.findings.len(), 1);
        assert!(entry.findings.values().all(|notice| notice.sent));
        assert!(entry.readiness.is_none());
        assert_eq!(f.calls().matches("pr view").count(), 3);
    }

    #[test]
    fn bug_3162_conflict_receipts() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let mut f = Fixture::new();
        let _transport = crate::review_pr_transport_fixture();
        let git = |args: &[&str]| crate::test_git::submodule::git(f.temp.path(), args);
        for branch in ["topic", "main"] {
            git(&["checkout", "-q", branch]);
            std::fs::write(f.root().join("conflict"), branch).unwrap();
            git(&["add", "conflict"]);
            if branch == "main" {
                crate::test_env::write_project_config_fixture(
                    f.root(),
                    "[review]\nfreshness = 'fast'\n",
                );
                git(&["add", "-f", ".aida/config.toml"]);
            }
            git(&["commit", "-qm", "change (BUG-81)"]);
        }
        git(&["update-ref", "refs/remotes/origin/main", "main"]);
        git(&["update-ref", "refs/pull/1/head", "topic"]);
        f.head = git(&["rev-parse", "topic"]);
        f.rows(1);
        f.verdict("WAITING", "independent");
        f.flag("refuse-hold");
        let change = f.repo.discover(f.root()).unwrap().remove(0);
        assert!(fast_freshness(f.root(), &change));
        TEST_IDLE.set(true);
        for expected in [1, 0] {
            let (result, calls) =
                crate::review_launch::recording_rework_dispatches(|| f.watch(false));
            assert_eq!(result.unwrap_err().to_string(), "idle 60");
            assert_eq!(calls.len(), expected);
            assert!(skipped_changes(f.root())[0].2.contains("textual conflict"));
            assert!(
                crate::gate::review_freshness::rework_receipt(f.root(), 1, &f.head)
                    .unwrap()
                    .is_some()
            );
            assert!(readiness_reports(f.root())[0]
                .1
                .contains("merge-hold evidence unreadable"));
            f.store()
                .transaction("PR-1", |state| {
                    let entry = state.entries.get_mut("PR-1").unwrap();
                    entry.readiness.as_mut().unwrap().checked_at -= chrono::Duration::hours(1);
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn bug_3162_stopped_counts() {
        if let Some(out) = crate::test_env::run_path_isolated_test_output() {
            let log = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<_> = log
                .lines()
                .filter(|s| s.contains("review-watch pass:"))
                .collect();
            assert_eq!(lines.len(), 2, "{log}");
            for (line, reason) in lines
                .iter()
                .zip(["API rate limit", "invalid review-watch state"])
            {
                assert!(line.contains("2 open change(s), 1 dispatched"), "{line}");
                assert!(line.contains(reason), "{line}");
            }
            return;
        }
        TEST_IDLE.set(true);
        for flag in ["refuse-second", "bad-state"] {
            let f = Fixture::new();
            let _transport = crate::review_pr_transport_fixture();
            f.rows(2);
            f.flag(flag);
            let launcher = f.root().join("launcher");
            crate::test_exec::write_executable(&launcher, "#!/bin/sh\nexit 0\n");
            let result = run_with_program(&Fixture::args(true), f.root(), Some(&launcher));
            assert!(result.is_err(), "{}", f.calls());
            let pass = f.last_pass();
            assert_eq!(pass["changes"], 2, "{pass}");
            assert_eq!(pass["dispatched"], 1, "{pass}");
            assert!(pass["stopped"].is_string());
        }
    }

    #[test]
    fn bug_3162_refusal_text() {
        use std::os::unix::process::ExitStatusExt;
        for (message, expected) in [
            ("API rate limit exceeded for account", true),
            ("aPi RATE Limit", true),
            ("You have exceeded a secondary rate limit. (HTTP 403)", true),
            ("SECONDARY RATE LIMIT", true),
            ("gh: Too Many Requests (HTTP 429)", true),
            ("http 429", true),
            ("HTTP 403", false),
            ("PR 429", false),
        ] {
            let _scope = forge::RateScope::enter();
            let out = std::process::Output {
                status: std::process::ExitStatus::from_raw(256),
                stderr: message.as_bytes().to_vec(),
                stdout: Vec::new(),
            };
            assert_eq!(forge::rate_refusal(&out), expected, "{message}");
        }
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let message = "You have exceeded a secondary rate limit. (HTTP 403)";
        std::fs::write(f.root().join("refuse-list"), message).unwrap();
        TEST_IDLE.set(true);
        assert_eq!(f.watch(false).unwrap_err().to_string(), "idle 60");
        assert_eq!(f.calls().lines().count(), 2);
    }

    #[test]
    fn bug_3162_allowance() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        for (core, graphql, which) in [(90, 5, "graphql"), (5, 90, "core")] {
            f.budget(core, graphql);
            let reason = f.watch(true).unwrap_err().to_string();
            assert!(reason.contains(which), "{reason}");
            assert_eq!(f.calls().lines().count(), 1);
        }
        f.budget(90, 5);
        assert!(crate::forge::watcher_backoff(
            f.root(),
            crate::forge::ForgeKind::GitHub,
            Some(&f.repo)
        )
        .is_none());
        assert_eq!(f.calls().lines().count(), 1);
    }
}
