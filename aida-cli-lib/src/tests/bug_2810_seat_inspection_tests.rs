use super::*;

// trace:BUG-2810 | ai:codex
#[test]
fn task_2053_bwrap_bug_2810_publication_and_session_end_retry() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    use super::super::seat_publish_tests::{no_commit, opts, seat_with_commit, test_bundle};
    use crate::ship_from_seat::*;
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee002810";
    let (clone, tip) = seat_with_commit(&fx, "retry", id, "bug-1-retry", "fix: retry (BUG-1)");
    let path = bwrap_shim_path(&fx, "");
    let real = crate::agent_registry_root::find_executable_on_path("bwrap").unwrap();
    let marker = fx.root.join("timeout-count");
    let quoted_marker = crate::shell_quote(&marker.to_string_lossy());
    let real = crate::shell_quote(&real.to_string_lossy());
    crate::test_exec::write_executable(
        &fx.root.join("bwrap-shim/bwrap"),
        format!(
            r#"#!/bin/sh
case "$*" in
    *aida-seat-unpushed*)
        if [ ! -f {quoted_marker} ] || grep -qx always {quoted_marker}; then
            printf '%s\n' attempt >> {quoted_marker}
            sleep 4
        fi ;;
esac
exec {real} "$@"
"#
        ),
    );
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        &fx.main,
        None,
        &[
            ("PATH", Some(&path)),
            ("AIDA_SEAT_INSPECTION_ATTEMPT_SECS", Some("1")),
        ],
    );
    let deps = Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(crate::forge::fake::RecordingForge::new()),
        after_open: &|_, _| {},
    };
    let exit = || {
        publish_queue_exit_with(
            &fx.main,
            "BUG-1",
            || PostExitCommit::Clean,
            || inspect_for_publication(&fx.main, &clone),
            || run_from(&fx.main, opts(&clone, false, true), &deps),
            || panic!("unpublished commit must reach publication"),
        )
    };
    std::fs::write(&marker, "always\n").unwrap();
    let error = with_post_exit_step(Box::new(|_, _, _, _, _| PostExitCommit::Clean), || {
        publish_queue_exit(&fx.main, &clone, "BUG-1", id, true)
    })
    .unwrap_err();
    assert!(error.is::<PublishDeferred>(), "{error:#}");
    assert_eq!(
        std::fs::read_to_string(&marker)
            .unwrap()
            .matches("attempt")
            .count(),
        3
    );
    assert!(error.to_string().contains(&tip));
    assert!(error.to_string().contains(&format!(
        "Retry: cd {} && aida ship --from-seat {}",
        crate::shell_quote(&fx.main.to_string_lossy()),
        crate::shell_quote(&clone.to_string_lossy()),
    )));
    assert!(crate::lease_path(&fx.main, id).exists());
    assert!(!ref_exists(&fx.origin, "refs/heads/bug-1-retry"));

    std::fs::remove_file(&marker).unwrap();
    exit().unwrap();
    assert!(marker.exists() && ref_exists(&fx.origin, "refs/heads/bug-1-retry"));

    std::fs::remove_file(&marker).unwrap();
    end_session(id, false).unwrap();
    assert!(marker.exists() && !crate::lease_path(&fx.main, id).exists());
}
