//! Exercise session setup, including the queue's resolved-PR handoff.
// trace:BUG-2451 | ai:codex
use super::tests::{fixture, git_ok};
use crate::session_start::{session_start_with_receipt, PathReentry};
use std::path::Path;

// trace:BUG-3115 | ai:codex
#[test]
fn bug_3115_queue_lookup() {
    with_cold_pickup(|fx, storage| {
        let _sync = crate::kernel::test_aida_exe::set("/bin/true".into());
        let reply = "42\tfix (BUG-2451)\thttps://example.invalid/42\toriginal-pr";
        forge_fixture(&fx.main, &fx.root, reply);
        let argv = ["aida", "queue", "work", "BUG-2451", "--no-launch"];
        let cli = crate::command_registry::parse_from(argv);
        let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
        let store = fx.main.join(".aida-store");
        let pickup = || {
            let error =
                crate::queue_cmd::handle_queue_command(&args.inner, storage, &store).unwrap_err();
            assert_eq!(crate::orchestrator_leases::exit_code_for_error(&error), 1);
            assert!(crate::list_leases(&fx.main).is_empty());
            assert!(crate::coordination::list_claims(&store).is_empty());
            assert_eq!(crate::status_prs::list_worktrees(&fx.main).len(), 1);
            error.to_string()
        };
        assert_eq!(pickup(), "open change head `original-pr` is unavailable locally and on origin; refusing to fork from the default branch");
        let missing = "/nonexistent/origin.git";
        git_ok(&fx.main, &["config", "remote.origin.url", missing]);
        let error = pickup();
        let failed =
            "could not look up open change head `original-pr` because origin did not answer";
        assert!(error.contains(failed), "{error}");
        assert!(error.contains("Nothing was started. It is safe to try again."));
        assert!(!error.contains("unavailable locally"));
        super::tests::offline_git(fx);
        let error = pickup();
        assert!(error.contains("https://***@example.invalid"), "{error}");
        assert!(!error.contains("secret3115"));
    });
}

// trace:BUG-3115 | ai:codex
#[test]
fn bug_3115_session_seats_exact_origin_head_beside_suffix_match() {
    with_cold_pickup(|fx, _| {
        let branch = "original-pr";
        git_ok(
            &fx.main,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "push",
                "origin",
                "HEAD:refs/heads/original-pr",
                "HEAD:refs/heads/archive/refs/heads/original-pr",
            ],
        );
        let seat = fx.root.join("new-seat");
        let resolved = Some(Some((42, branch.into())));
        start("BUG-2451", &seat, false, resolved).unwrap().disarm();
        assert_eq!(git_ok(&seat, &["branch", "--show-current"]), branch);
    });
}

// A name that ends in a no-break space is another branch. trace:BUG-3115 | ai:claude
#[test]
fn bug_3115_session_seats_origin_head_ending_in_no_break_space() {
    with_cold_pickup(|fx, _| {
        let branch = "original-pr\u{a0}";
        let push = format!("HEAD:refs/heads/{branch}");
        git_ok(
            &fx.main,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "push",
                "origin",
                &push,
            ],
        );
        let seat = fx.root.join("new-seat");
        let resolved = Some(Some((42, branch.into())));
        start("BUG-2451", &seat, false, resolved).unwrap().disarm();
        let git_dir = git_ok(&seat, &["rev-parse", "--absolute-git-dir"]);
        let head = std::fs::read_to_string(Path::new(&git_dir).join("HEAD")).unwrap();
        assert_eq!(head, format!("ref: refs/heads/{branch}\n"));
    });
}

// trace:BUG-2211 | ai:codex
#[test]
fn bug_2211_session_reuses_local_and_remote_only_branches_without_config_writes() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (local, explicit_reuse) in [(true, true), (true, false), (false, true)] {
        let fx = fixture();
        let _ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let branch = "retained-work";
        let tip = git_ok(
            &fx.main,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "retained work",
            ],
        );
        git_ok(&fx.main, &["config", "branch.autoSetupMerge", "always"]);
        if local {
            git_ok(&fx.main, &["branch", "--no-track", branch, &tip]);
            git_ok(
                &fx.main,
                &["branch", "--set-upstream-to=origin/main", branch],
            );
        } else {
            git_ok(
                &fx.main,
                &[
                    "-c",
                    "maintenance.auto=false",
                    "-c",
                    "gc.auto=0",
                    "push",
                    "-q",
                    "origin",
                    &format!("{tip}:refs/heads/retained-work"),
                ],
            );
            assert!(!super::tests::ref_exists(
                &fx.main,
                "refs/heads/retained-work"
            ));
        }
        let config_path = fx.main.join(".git/config");
        let config_before = std::fs::read(&config_path).unwrap();
        let seat = fx.root.join("reuse-seat");
        let mut receipt = session_start_with_receipt(
            "BUG-2211",
            Some(branch),
            None,
            explicit_reuse,
            seat.to_str(),
            None,
            "auto",
            false,
            None,
            false,
            None,
            None,
            false,
            Some("implementer".into()),
            false,
            Some(false),
            true,
            None,
            false,
            true,
            PathReentry::None,
            Some(None),
            false,
            false,
        )
        .unwrap_or_else(|err| panic!("local={local}, explicit_reuse={explicit_reuse}: {err:#}"));
        receipt.disarm();

        assert_eq!(git_ok(&seat, &["branch", "--show-current"]), branch);
        assert_eq!(git_ok(&seat, &["rev-parse", "HEAD"]), tip);
        assert_eq!(std::fs::read(config_path).unwrap(), config_before);
        assert!(!fx.main.join(".git/config.lock").exists());
        let upstream = git_ok(
            &seat,
            &[
                "for-each-ref",
                "--format=%(upstream:short)",
                "refs/heads/retained-work",
            ],
        );
        assert_eq!(upstream, if local { "origin/main" } else { "" });
    }
}

fn start(
    scope: &str,
    path: &Path,
    contained: bool,
    resolved: Option<Option<(u64, String)>>,
) -> anyhow::Result<crate::session_start::SessionStartReceipt> {
    session_start_with_receipt(
        scope,
        None,
        None,
        false,
        path.to_str(),
        None,
        "auto",
        false,
        None,
        false,
        None,
        None,
        false,
        Some("implementer".into()),
        false,
        Some(false),
        true,
        None,
        contained,
        false,
        PathReentry::None,
        resolved,
        /* done_rework_admitted */ false,
        false,
    )
}

fn forge_fixture(main: &Path, root: &Path, reply: &str) -> std::path::PathBuf {
    std::fs::create_dir_all(main.join(".aida")).unwrap();
    std::fs::write(
        main.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    git_ok(main, &["init", "-q", ".aida-store"]);
    let gh = root.join("fake-gh");
    crate::test_exec::write_executable(&gh, format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh test'; exit 0; fi\nif [ \"$1 $2\" = 'pr list' ]; then printf '%s\\n' '{reply}'; exit 0; fi\nexit 1\n"
    ));
    gh
}

#[test]
fn bug_2451_real_session_refuses_a_held_head_in_worktree_and_clone_modes() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(
        &fx.main,
        &fx.root,
        "42\tfix (BUG-2451)\thttps://example.invalid/42\toriginal-pr",
    );
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let holder = fx.root.join("holder");
    git_ok(
        &fx.main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "original-pr",
            holder.to_str().unwrap(),
        ],
    );
    for contained in [false, true] {
        let error = start("BUG-2451", &fx.root.join("new-seat"), contained, None)
            .err()
            .expect("a held PR head must refuse")
            .to_string();
        assert!(error.contains(&holder.display().to_string()), "{error}");
        assert!(error.contains("held by worktree"), "{error}");
        assert!(!fx.root.join("new-seat").exists());
        assert!(crate::list_leases(&fx.main).is_empty());
        assert!(!super::tests::ref_exists(&fx.main, "refs/heads/bug-2451-2"));
    }
}

#[test]
fn bug_2451_real_session_seats_origin_only_head_after_stale_seat_removal() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(
        &fx.main,
        &fx.root,
        "42\tgeneric fix\thttps://example.invalid/42\toriginal-pr",
    );
    // The hold remains positive association evidence even with generic metadata.
    use crate::gate::merge_hold_core as mh;
    let mut hold = mh::typed_hold(42, mh::HoldReasonKind::Rework, "rework", None);
    hold.spec = Some("BUG-2451".into());
    mh::place_hold(&fx.main, &hold).unwrap();
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let old = fx.root.join("old-seat");
    git_ok(
        &fx.main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "original-pr",
            old.to_str().unwrap(),
        ],
    );
    std::fs::write(old.join("original-work"), "must survive\n").unwrap();
    git_ok(&old, &["add", "original-work"]);
    git_ok(
        &old,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-qm",
            "original fix (BUG-2451)",
        ],
    );
    let head = git_ok(&old, &["rev-parse", "HEAD"]);
    git_ok(
        &old,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "push",
            "-q",
            "origin",
            "HEAD:original-pr",
        ],
    );
    git_ok(&fx.main, &["worktree", "remove", old.to_str().unwrap()]);
    git_ok(&fx.main, &["branch", "-D", "original-pr"]);
    let seated = fx.root.join("new-seat");
    let mut receipt = start("BUG-2451", &seated, false, None).unwrap();
    receipt.disarm();
    assert_eq!(git_ok(&seated, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_ok(&seated, &["branch", "--show-current"]),
        "original-pr"
    );
    assert_eq!(
        std::fs::read_to_string(seated.join("original-work")).unwrap(),
        "must survive\n"
    );
    assert_eq!(crate::list_leases(&fx.main)[0].branch, "original-pr");
}

#[test]
fn bug_2451_real_session_skips_forge_for_broad_scopes_and_resolved_queue_pickup() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for scope in ["feature:x", "src/**", "EPIC-2451", "BUG-2451"] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        crate::test_exec::write_executable(&gh, "#!/bin/sh\nexit 1\n");
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        let resolved = (scope == "BUG-2451").then_some(None);
        let mut receipt = start(scope, &fx.root.join("seat"), false, resolved).unwrap();
        receipt.disarm();
    }
}

#[test]
fn bug_2451_queue_workspace_dates_confirmed_merged_retained_branch() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(&fx.main, &fx.root, "");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh test'; exit 0; fi
case "$*" in
  *'pr list'*'--state merged'*) printf '88\tmerged fix\thttps://example.invalid/88\tbug-2451\n';;
esac
exit 0
"#,
    );
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["branch", "bug-2451"]);
    // The ordinary queue-work resolver must allocate a dated branch without
    // operator flags, while leaving the retained branch intact.
    let (_, planned) =
        crate::session_start::resolve_pickup_workspace(&fx.main, "BUG-2451", "auto").unwrap();
    assert!(planned.starts_with("bug-2451-"), "{planned}");
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    let leases = crate::list_leases(&fx.main);
    assert_eq!(leases.len(), 1);
    let seated = leases[0].worktree_path.clone();
    assert_eq!(git_ok(&seated, &["branch", "--show-current"]), planned);
    assert!(super::tests::ref_exists(&fx.main, "refs/heads/bug-2451"));
    use crate::auto_complete::PhaseDriver;
    let driver = crate::RealPhaseDriver::new(
        fx.main.clone(),
        "BUG-2451".into(),
        "test".into(),
        None,
        true,
        None,
        crate::AutonomyMode::Default,
        "test-token".into(),
        false,
        false,
        false,
        false,
        crate::auto_complete::LifecycleSkip::none(),
        crate::auto_complete::AutoCompleteVariant::ThroughCi,
    );
    let (path, branch) = driver.implementer_workspace().unwrap().unwrap();
    assert_eq!(
        Path::new(&path).canonicalize().unwrap(),
        seated.canonicalize().unwrap()
    );
    assert!(branch.starts_with("bug-2451-"), "{branch}");
}

// trace:BUG-2451 | ai:codex
fn queue_work(storage: &crate::Storage, list_sessions: bool) -> anyhow::Result<()> {
    queue_work_sync(storage, list_sessions, true)
}

// trace:BUG-2501 | ai:codex
fn queue_work_sync(
    storage: &crate::Storage,
    list_sessions: bool,
    no_pull: bool,
) -> anyhow::Result<()> {
    queue_work_with(storage, list_sessions, no_pull, None, false)
}

// trace:STORY-2768 | ai:claude
fn queue_work_with(
    storage: &crate::Storage,
    list_sessions: bool,
    no_pull: bool,
    branch: Option<&str>,
    over_wip: bool,
) -> anyhow::Result<()> {
    pickup_as(
        storage,
        "BUG-2451",
        "implementer",
        list_sessions,
        no_pull,
        branch,
        over_wip,
    )
}

// trace:STORY-4658 | ai:codex
fn pickup_as(
    storage: &crate::Storage,
    scope: &str,
    role: &str,
    list_sessions: bool,
    no_pull: bool,
    branch: Option<&str>,
    over_wip: bool,
) -> anyhow::Result<()> {
    crate::queue_cmd::handle_queue_work(
        storage,
        None,
        crate::test_env::HERMETIC_TEST_USER,
        Some(scope),
        None,
        false,
        /* no_launch */ true,
        crate::queue_cmd::QueueWorkRoleInput::direct(Some(role)),
        no_pull,
        None,
        /* branch_override */ branch,
        None,
        false,
        None,
        false,
        false,
        false,
        /* force_claim */ false,
        None,
        false,
        list_sessions,
        None,
        "claude",
        false,
        crate::phase_driver::AutonomyMode::Default,
        None,
        false,
        false,
        false,
        None,
        None,
        None,
        false,
        false,
        false,
        false,
        None,
        over_wip,
        None,
        None,
        false,
    )
}

/// STORY-2768 S3b: a fresh snapshot saying `open` changes are open.
// trace:STORY-2768 | ai:claude
fn story_2768_snapshot(main: &Path, open: usize) {
    let dir = main.join(".aida").join("cache");
    std::fs::create_dir_all(&dir).unwrap();
    let snapshot = serde_json::json!({
        "version": 1,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "pass_seconds": 1,
        "open_prs": open,
        "wip_max": 10,
        "main": { "merges_today": 0 },
        "items": [],
        "queues": {
            "approved_not_started": 0,
            "awaiting_review": 0,
            "awaiting_rework": 0
        },
        "attention": []
    });
    std::fs::write(dir.join("now.json"), snapshot.to_string()).unwrap();
}

/// STORY-2768 S3b, through `handle_queue_work`: at the limit a new spec is
/// refused before anything is claimed; under it, with `--over-wip`, or on an
/// explicit `--branch`, the pickup goes on.
// trace:STORY-2768 | ai:claude
#[test]
fn story_2768_queue_work_refuses_a_new_spec_at_the_open_change_limit() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let gh_quiet = "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh test'; fi\nexit 0\n";
    let setup = |open: usize| {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        crate::test_exec::write_executable(&gh, gh_quiet);
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        story_2768_snapshot(&fx.main, open);
        let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
        (fx, ambient, storage)
    };

    // At the limit: refused, and nothing was claimed.
    let (fx, _ambient, storage) = setup(10);
    let refused = queue_work_with(&storage, false, true, None, false)
        .unwrap_err()
        .to_string();
    assert!(refused.contains("10 changes are open"), "{refused}");
    assert!(refused.contains("--over-wip"), "{refused}");
    assert!(crate::list_leases(&fx.main).is_empty(), "nothing claimed");
    // Listing sessions allocates nothing and is never limited.
    queue_work_with(&storage, true, true, None, false).unwrap();
    drop(_ambient);

    // The same count with --over-wip: the pickup takes its lease.
    let (fx, _ambient, storage) = setup(10);
    queue_work_with(&storage, false, true, None, true).unwrap();
    assert_eq!(crate::list_leases(&fx.main).len(), 1, "--over-wip");
    drop(_ambient);

    // Under the limit: no refusal.
    let (fx, _ambient, storage) = setup(9);
    queue_work_with(&storage, false, true, None, false).unwrap();
    assert_eq!(crate::list_leases(&fx.main).len(), 1, "under the limit");
    drop(_ambient);

    // An explicit --branch names existing work: exempt at the limit. Whatever
    // the pickup then decides about that branch, it is not the WIP refusal.
    let (fx, _ambient, storage) = setup(10);
    git_ok(&fx.main, &["branch", "bug-2451-existing"]);
    if let Err(error) = queue_work_with(&storage, false, true, Some("bug-2451-existing"), false) {
        let error = format!("{error:#}");
        assert!(!error.contains("changes are open"), "{error}");
    }
}

// trace:BUG-2451 | ai:codex
#[test]
fn bug_2451_queue_list_sessions_never_contacts_offline_forge() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(&fx.main, &fx.root, "");
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\necho contacted > \"${0%/*}/contacted\"\nexit 1\n",
    );
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, true).unwrap();
    assert!(!fx.root.join("contacted").exists());
    assert!(crate::list_leases(&fx.main).is_empty());
}

// trace:BUG-2451 | ai:codex
#[test]
fn bug_2451_retained_branch_requires_confirmed_absence_of_open_pr() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for open_reply in [
        "echo offline >&2; exit 1",
        "printf '99\\topen fix\\thttps://example.invalid/99\\tbug-2451\\n'",
    ] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        crate::test_exec::write_executable(
            &gh,
            format!(
                r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh test'; exit 0; fi
case "$*" in
  *'--state merged'*) printf '88\tmerged fix\thttps://example.invalid/88\tbug-2451\n';;
  *) {open_reply} ;;
esac
"#
            ),
        );
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        git_ok(&fx.main, &["branch", "bug-2451"]);
        let error = crate::session_start::resolve_session_branch(&fx.main, "bug-2451", "auto")
            .unwrap_err()
            .to_string();
        assert!(error.contains("pass --branch explicitly"), "{error}");
        assert!(!error.contains("--branch-style"), "{error}");
    }
}

// trace:BUG-2501 | ai:codex
fn bug_2501_private_allocation_setting(main: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let store = main.join(".aida-store");
    crate::test_env::enroll_synthetic_home(&store).unwrap();
    let common = aida_core::allocation_authority::common_dir(&store).unwrap();
    std::fs::set_permissions(
        common.join(aida_core::allocation_authority::CONFIG_FILE),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
}

// trace:BUG-2501 | ai:codex
#[test]
fn bug_2501_pull_failure_stops_pickup_before_implicit_queue_write() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(&fx.main, &fx.root, "");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    bug_2501_private_allocation_setting(&fx.main);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    let user = crate::test_env::HERMETIC_TEST_USER;
    let row = storage.queue_list(user, false).unwrap().remove(0);
    storage.queue_remove(user, &row.requirement_id).unwrap();
    let before = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-2451")
        .unwrap()
        .clone();
    let fake = fx.root.join("failing-aida");
    crate::test_exec::write_executable(&fake, "#!/bin/sh\nexit 42\n");
    let _exe = crate::kernel::test_aida_exe::set(fake);
    let error = queue_work_sync(&storage, false, false).unwrap_err();
    assert!(
        error.to_string().contains("pre-pickup pull failed"),
        "{error:#}"
    );
    assert!(storage.queue_list(user, false).unwrap().is_empty());
    let after = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-2451")
        .unwrap()
        .clone();
    assert_eq!(before.status, after.status);
    assert_eq!(before.history, after.history);
    assert!(crate::list_leases(&fx.main).is_empty());
}

// trace:BUG-2501 | ai:codex
#[test]
fn bug_2501_burndown_residual_refuses_failed_pull() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    forge_fixture(&fx.main, &fx.root, "");
    bug_2501_private_allocation_setting(&fx.main);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "store_path = '.aida-store'\n",
    )
    .unwrap();
    git_ok(storage.path(), &["add", "."]);
    git_ok(
        storage.path(),
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    git_ok(
        storage.path(),
        &[
            "remote",
            "add",
            "origin",
            fx.root.join("missing.git").to_str().unwrap(),
        ],
    );
    let before = storage
        .queue_list(crate::test_env::HERMETIC_TEST_USER, false)
        .unwrap();
    let initial = crate::burndown_run::handle_burndown_run(
        "approved", None, None, None, None, None, true, false, false, true, None, None, false,
    )
    .unwrap_err();
    assert!(
        initial.to_string().contains("refusing to continue"),
        "{initial:#}"
    );
    let error =
        crate::burndown_run::probe_burndown_residual(&fx.main, "approved", None, None, &[], true)
            .unwrap_err();
    assert!(
        error.to_string().contains("refusing to continue"),
        "{error:#}"
    );
    assert_eq!(
        storage
            .queue_list(crate::test_env::HERMETIC_TEST_USER, false)
            .unwrap()
            .len(),
        before.len()
    );
}

// Recovery exercises ordinary configured store discovery, unlike setup-only
// pickup fixtures which intentionally pass an unattached store explicitly.
// trace:BUG-2549 | ai:codex
fn recovery_forge_fixture(main: &Path, root: &Path) -> std::path::PathBuf {
    let gh = forge_fixture(main, root, "");
    std::fs::write(main.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n[deployment]\nmode = \"distributed\"\nstore_path = \".aida-store\"\n").unwrap();
    gh
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_queue_resumes_prless_canonical_head_without_force() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["checkout", "-qb", "bug-2451"]);
    std::fs::write(fx.main.join("unfinished"), "keep this implementation\n").unwrap();
    git_ok(&fx.main, &["add", "unfinished"]);
    git_ok(
        &fx.main,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-qm",
            "unfinished implementation (Refs BUG-2451)",
        ],
    );
    let head = git_ok(&fx.main, &["rev-parse", "bug-2451"]);
    git_ok(&fx.main, &["checkout", "main"]);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    storage
        .update_atomically(|store| {
            store
                .get_requirement_by_spec_id_mut("BUG-2451")
                .unwrap()
                .status = aida_core::RequirementStatus::InProgress;
        })
        .unwrap();
    queue_work(&storage, false).unwrap();
    let leases = crate::list_leases(&fx.main);
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].branch, "bug-2451");
    assert_eq!(
        git_ok(&leases[0].worktree_path, &["rev-parse", "HEAD"]),
        head
    );
    assert_eq!(
        std::fs::read_to_string(leases[0].worktree_path.join("unfinished")).unwrap(),
        "keep this implementation\n"
    );
    assert!(!super::tests::ref_exists(&fx.main, "refs/heads/bug-2451-2"));
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert!(req
        .comments
        .iter()
        .any(|comment| comment.content.contains(&head)));
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_queue_refuses_dirty_canonical_worktree_without_status_mutation() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let held = fx.root.join("held");
    git_ok(
        &fx.main,
        &["worktree", "add", "-qb", "bug-2451", held.to_str().unwrap()],
    );
    std::fs::write(held.join("pending"), "retain me").unwrap();
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    let error = queue_work(&storage, false).unwrap_err().to_string();
    assert!(error.contains("held by worktree"), "{error}");
    assert!(crate::list_leases(&fx.main).is_empty());
    assert_eq!(
        std::fs::read_to_string(held.join("pending")).unwrap(),
        "retain me"
    );
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .status,
        aida_core::RequirementStatus::Approved
    );
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_reference_merge_returns_unheld_spec_and_preserves_open_pr_claims() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, set_status) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    set_status(aida_core::RequirementStatus::InProgress);
    crate::lane_recovery::reconcile_reference(&fx.main, "BUG-2451", "merged-slice-sha").unwrap();
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(req.status, aida_core::RequirementStatus::Approved);
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.contains("merged-slice-sha")));
    for reply in [
        "printf '42\\tfix (BUG-2451)\\thttps://example.invalid/42\\tbug-2451\\n'",
        "exit 1",
    ] {
        crate::test_exec::write_executable(&gh, format!("#!/bin/sh\n{reply}\n"));
        set_status(aida_core::RequirementStatus::InProgress);
        let observation =
            crate::lane_recovery::reconcile_reference(&fx.main, "BUG-2451", "merged-slice-sha");
        if reply == "exit 1" {
            assert!(observation.is_err());
        } else {
            observation.unwrap();
        }
        assert_eq!(
            storage
                .load()
                .unwrap()
                .get_requirement_by_spec_id("BUG-2451")
                .unwrap()
                .status,
            aida_core::RequirementStatus::InProgress
        );
    }
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_prless_lane_records_lease_head_then_resets_after_release() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, set_status) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    // The setup-only fixture has no attached CLI backend for the launch bump.
    set_status(aida_core::RequirementStatus::InProgress);
    let lease = crate::list_leases(&fx.main).remove(0);
    let head = git_ok(&lease.worktree_path, &["rev-parse", "HEAD"]);
    crate::lane_recovery::reconcile(&fx.main, "BUG-2451", &lease.branch, None).unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .status,
        aida_core::RequirementStatus::InProgress
    );
    crate::lane_recovery::reconcile_reference(&fx.main, "BUG-2451", "merged-slice-sha").unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .status,
        aida_core::RequirementStatus::InProgress
    );
    std::fs::remove_file(crate::lease_path(&fx.main, &lease.id)).unwrap();
    crate::lane_recovery::reconcile(&fx.main, "BUG-2451", &lease.branch, Some(&head)).unwrap();
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(req.status, aida_core::RequirementStatus::Approved);
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.contains(&head) && c.content.contains(&lease.branch)));
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_canonical_branch_with_foreign_lease_refuses() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    let mut lease = crate::list_leases(&fx.main).remove(0);
    lease.scope = "BUG-9999".into();
    std::fs::write(
        crate::lease_path(&fx.main, &lease.id),
        toml::to_string(&lease).unwrap(),
    )
    .unwrap();
    let error = crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("still has a lease"), "{error}");
    // trace:BUG-2698 | ai:claude — the refusal names the blocker and its file.
    let lease_file = crate::lease_path(&fx.main, &lease.id);
    assert!(
        error.contains(&format!("file {}", lease_file.display())),
        "{error}"
    );
    assert!(
        error.contains(&format!("next: aida session end {}", lease.id)),
        "{error}"
    );
    assert_eq!(crate::list_leases(&fx.main)[0].scope, "BUG-9999");
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_shared_claim_and_corrupt_registry_retain_in_progress() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, set_status) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    let dir = fx.main.join(".aida-store/coordination/leases");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("foreign.toml");
    for body in [
        "scope = 'BUG-2451'\nnode_id = 'foreign'\nclone_path = '/foreign/clone'\nhost = 'other-host'\npid = 1\nagent = 'implementer'\nstarted_at = '2026-11-13T00:00:00Z'\nheartbeat_at = '2026-11-13T00:00:00Z'\nttl_secs = 1800\n",
        "torn = ",
    ] {
        std::fs::write(&path, body).unwrap();
        set_status(aida_core::RequirementStatus::InProgress);
        crate::lane_recovery::reconcile_observed(&fx.main, "BUG-2451", "bug-2451", Some("exit-head")).unwrap();
        crate::lane_recovery::reconcile_reference(&fx.main, "BUG-2451", "merge").unwrap();
        let store = storage.load().unwrap();
        let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
        assert_eq!(req.status, aida_core::RequirementStatus::InProgress);
        assert!(req.comments.iter().any(|c| c.content.contains("exit-head")));
    }
    std::fs::remove_file(path).unwrap();
    crate::lane_recovery::reconcile_reference(&fx.main, "BUG-2451", "merge").unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .status,
        aida_core::RequirementStatus::Approved
    );
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_exit_and_reference_recovery_use_legacy_store() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for file in ["requirements.yaml", "requirements.db", "selected.yaml"] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        std::fs::remove_dir_all(fx.main.join(".aida-store")).unwrap();
        let storage = aida_core::Storage::new(fx.main.join(file));
        let mut store = aida_core::RequirementsStore::default();
        let mut req = aida_core::Requirement::new("retry".into(), String::new());
        req.spec_id = Some("BUG-2451".into());
        req.status = aida_core::RequirementStatus::InProgress;
        store.requirements.push(req);
        storage.save(&store).unwrap();
        if file == "selected.yaml" {
            crate::lane_recovery::reconcile_in(
                &fx.main,
                &storage,
                "BUG-2451",
                "deleted-branch",
                Some("captured-before-removal"),
            )
            .unwrap();
        } else {
            crate::lane_recovery::reconcile_observed(
                &fx.main,
                "BUG-2451",
                "deleted-branch",
                Some("captured-before-removal"),
            )
            .unwrap();
        }
        let recovered = storage.load().unwrap();
        let req = recovered.get_requirement_by_spec_id("BUG-2451").unwrap();
        assert_eq!(req.status, aida_core::RequirementStatus::Approved);
        assert!(req
            .comments
            .iter()
            .any(|c| c.content.contains("captured-before-removal")));
        storage
            .update_atomically(|store| {
                store
                    .get_requirement_by_spec_id_mut("BUG-2451")
                    .unwrap()
                    .status = aida_core::RequirementStatus::InProgress
            })
            .unwrap();
        if file == "selected.yaml" {
            crate::lane_recovery::reconcile_reference_in(
                &fx.main,
                &storage,
                "BUG-2451",
                "legacy-merge",
            )
            .unwrap();
        } else {
            crate::lane_recovery::reconcile_reference(&fx.main, "BUG-2451", "legacy-merge")
                .unwrap();
        }
        assert_eq!(
            storage
                .load()
                .unwrap()
                .get_requirement_by_spec_id("BUG-2451")
                .unwrap()
                .status,
            aida_core::RequirementStatus::Approved
        );
        assert!(!fx.main.join(".aida-store").exists());
    }
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_post_merge_commits_resume_canonical_branch() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    git_ok(&fx.main, &["branch", "bug-2451"]);
    let merged_head = git_ok(&fx.main, &["rev-parse", "bug-2451"]);
    crate::test_exec::write_executable(
        &gh,
        format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh test'; exit 0; fi
if [ "$1 $2" = 'pr list' ]; then
  case " $* " in
    *' --state merged '*) printf '42\tRefs BUG-2451\thttps://example.invalid/42\tbug-2451\n';;
  esac
  exit 0
fi
if [ "$1 $2" = 'pr view' ]; then
  printf '%s\n' '{{"state":"MERGED","headRefOid":"{merged_head}","headRefName":"bug-2451","baseRefName":"main"}}'
  exit 0
fi
exit 1
"#
        ),
    );
    assert_eq!(
        crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None).unwrap(),
        None
    );
    git_ok(&fx.main, &["checkout", "bug-2451"]);
    std::fs::write(
        fx.main.join("post-merge-work"),
        "unfinished implementation\n",
    )
    .unwrap();
    git_ok(&fx.main, &["add", "post-merge-work"]);
    git_ok(
        &fx.main,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-qm",
            "unfinished after merge",
        ],
    );
    git_ok(&fx.main, &["checkout", "main"]);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    let head = git_ok(&fx.main, &["rev-parse", "bug-2451"]);
    assert_ne!(head, merged_head);
    // Keep origin at the merged head: local unfinished work takes precedence
    // over unchanged remote residue when selecting the canonical resume tip.
    git_ok(
        &fx.main,
        &["update-ref", "refs/remotes/origin/bug-2451", &merged_head],
    );
    // Historical merge evidence must remain harmless on repeated discovery.
    for _ in 0..2 {
        assert_eq!(
            crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None).unwrap(),
            Some("bug-2451".into())
        );
    }
    // Origin-only retained work also resumes, despite the historical merge.
    git_ok(
        &fx.main,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "push",
            "-q",
            "origin",
            "bug-2451",
        ],
    );
    git_ok(&fx.main, &["branch", "-D", "bug-2451"]);
    assert_eq!(
        crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None).unwrap(),
        Some("bug-2451".into())
    );
    queue_work(&storage, false).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    assert_eq!(lease.branch, "bug-2451");
    assert_eq!(git_ok(&lease.worktree_path, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(lease.worktree_path.join("post-merge-work")).unwrap(),
        "unfinished implementation\n"
    );
}

// Origin-only merged residue (no commits past the merged PR head) must not
// fail pickup: it allocates a fresh dated branch as main did before.
// trace:BUG-2549 | ai:claude
#[test]
fn bug_2549_merged_residue_allocates_a_fresh_branch() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let merged_head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    git_ok(
        &fx.main,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/bug-2451",
        ],
    );
    assert!(!super::tests::ref_exists(&fx.main, "refs/heads/bug-2451"));
    assert!(crate::branch_exists_anywhere(&fx.main, "bug-2451"));
    crate::test_exec::write_executable(
        &gh,
        format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh test'; exit 0; fi
if [ "$1 $2" = 'pr list' ]; then
  case " $* " in
    *' --state merged '*) printf '42\tRefs BUG-2451\thttps://example.invalid/42\tbug-2451\n';;
  esac
  exit 0
fi
if [ "$1 $2" = 'pr view' ]; then
  printf '%s\n' '{{"state":"MERGED","headRefOid":"{merged_head}","headRefName":"bug-2451","baseRefName":"main"}}'
  exit 0
fi
exit 1
"#
        ),
    );
    assert_eq!(
        crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None).unwrap(),
        None
    );
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    assert!(lease.branch.starts_with("bug-2451-"), "{}", lease.branch);
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_detached_worktree_exit_captures_actual_head() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    git_ok(&lease.worktree_path, &["checkout", "--detach"]);
    git_ok(
        &lease.worktree_path,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "--allow-empty",
            "-qm",
            "detached unfinished work",
        ],
    );
    let head = git_ok(&lease.worktree_path, &["rev-parse", "HEAD"]);
    assert_ne!(git_ok(&fx.main, &["rev-parse", &lease.branch]), head);
    // A broken live HEAD must remain unknown, never fall back to the lease branch.
    let git_dir = git_ok(&lease.worktree_path, &["rev-parse", "--absolute-git-dir"]);
    let head_path = Path::new(&git_dir).join("HEAD");
    let saved_head = std::fs::read(&head_path).unwrap();
    std::fs::write(&head_path, "ref: refs/heads/missing-exit-head\n").unwrap();
    assert_eq!(
        crate::lane_recovery::exit_head(&fx.main, &lease.branch, &[lease.clone()]).unwrap(),
        None
    );
    std::fs::write(&head_path, saved_head).unwrap();
    let captured =
        crate::lane_recovery::exit_head(&fx.main, &lease.branch, &[lease.clone()]).unwrap();
    assert_eq!(captured, Some(head.clone()));
    // Detached commits are not reachable from the recorded lease branch.
    assert_eq!(
        git_ok(
            &lease.worktree_path,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--contains",
                &head,
                "refs/heads/"
            ],
        ),
        ""
    );
    // Switching away from the lease branch must use the live tree as well.
    git_ok(&lease.worktree_path, &["checkout", "-b", "switched-exit"]);
    assert_eq!(
        crate::lane_recovery::exit_head(&fx.main, &lease.branch, &[lease.clone()]).unwrap(),
        captured
    );
    git_ok(
        &fx.main,
        &["worktree", "remove", lease.worktree_path.to_str().unwrap()],
    );
    assert_eq!(
        crate::lane_recovery::exit_head(&fx.main, &lease.branch, &[lease.clone()]).unwrap(),
        Some(git_ok(&fx.main, &["rev-parse", &lease.branch]))
    );
    // Match session end: reconcile the captured facts after tree/lease removal.
    std::fs::remove_file(crate::lease_path(&fx.main, &lease.id)).unwrap();
    crate::lane_recovery::reconcile_observed(
        &fx.main,
        "BUG-2451",
        &lease.branch,
        captured.as_deref(),
    )
    .unwrap();
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.contains(&head) && c.content.contains(&lease.branch)));
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_unavailable_forge_preserves_exit_evidence() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    git_ok(&lease.worktree_path, &["checkout", "--detach"]);
    git_ok(
        &lease.worktree_path,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "--allow-empty",
            "-qm",
            "private exit during outage",
        ],
    );
    let captured = crate::lane_recovery::exit_head(&fx.main, &lease.branch, &[lease.clone()])
        .unwrap()
        .unwrap();
    git_ok(
        &fx.main,
        &["worktree", "remove", lease.worktree_path.to_str().unwrap()],
    );
    std::fs::remove_file(crate::lease_path(&fx.main, &lease.id)).unwrap();
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh test'; exit 0; fi\nexit 1\n",
    );
    assert!(crate::lane_recovery::reconcile_observed(
        &fx.main,
        "BUG-2451",
        "bug-2451",
        Some(&captured)
    )
    .is_err());
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(req.status, aida_core::RequirementStatus::InProgress);
    assert!(req.comments.iter().any(|c| c.content.contains("bug-2451")
        && c.content.contains(&captured)
        && !c.content.contains("no open PR")));
    assert!(!req
        .comments
        .iter()
        .any(|c| c.content.contains("no open PR")));
    let comments = req.comments.len();
    // An outage retry must preserve one durable copy without changing status.
    assert!(crate::lane_recovery::reconcile_observed(
        &fx.main,
        "BUG-2451",
        "bug-2451",
        Some(&captured)
    )
    .is_err());
    let retry = storage.load().unwrap();
    let req = retry.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(req.comments.len(), comments);
    assert_eq!(req.status, aida_core::RequirementStatus::InProgress);
    // Reopen the store independently, as a later recovery process would:
    // evidence must be durable rather than an in-memory observation.
    let reopened = aida_core::Storage::new(storage.path().to_path_buf())
        .load()
        .unwrap();
    let persisted = reopened.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(persisted.status, aida_core::RequirementStatus::InProgress);
    assert_eq!(
        persisted
            .comments
            .iter()
            .filter(
                |c| c.content.starts_with("Lane exit evidence:") && c.content.contains(&captured)
            )
            .count(),
        1
    );
    // A successful spec search followed by a failed branch lookup is also
    // unknown evidence; the durable captured facts must survive this path.
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh test'; exit 0; fi\ncase \" $* \" in *' --search '*) exit 0;; esac\nexit 1\n",
    );
    assert!(crate::lane_recovery::reconcile_observed(
        &fx.main,
        "BUG-2451",
        "bug-2451",
        Some(&captured)
    )
    .is_err());
    let branch_failure = storage.load().unwrap();
    let req = branch_failure
        .get_requirement_by_spec_id("BUG-2451")
        .unwrap();
    assert_eq!(req.comments.len(), comments);
    assert_eq!(req.status, aida_core::RequirementStatus::InProgress);
    // Only a later successful no-PR observation authorizes the transition.
    recovery_forge_fixture(&fx.main, &fx.root);
    crate::lane_recovery::reconcile_observed(&fx.main, "BUG-2451", "bug-2451", Some(&captured))
        .unwrap();
    let recovered = storage.load().unwrap();
    let req = recovered.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(req.status, aida_core::RequirementStatus::Approved);
    assert!(req
        .comments
        .iter()
        .any(|c| c.content.starts_with("Lane exit evidence:") && c.content.contains(&captured)));
}

// A fake gh reporting merged change #42 for `bug-2451`, with `view` as the
// shell body answering `pr view`.
// trace:BUG-2549 | ai:claude
fn bug_2549_merged_gh(view: &str) -> String {
    format!(
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh test'; exit 0; fi
if [ "$1 $2" = 'pr list' ]; then
  case " $* " in
    *' --state merged '*) printf '42\tRefs BUG-2451\thttps://example.invalid/42\tbug-2451\n';;
  esac
  exit 0
fi
if [ "$1 $2" = 'pr view' ]; then
  {view}
fi
exit 1
"#
    )
}

// trace:BUG-2549 | ai:claude
fn bug_2549_merged_view(head: &str) -> String {
    format!(
        r#"printf '%s\n' '{{"state":"MERGED","headRefOid":"{head}","headRefName":"bug-2451","baseRefName":"main"}}'; exit 0"#
    )
}

// Confirmed merged evidence whose merged head cannot be read (empty output,
// an empty head, or a failing view) must not fail pickup: it allocates a
// dated branch, as main did.
// trace:BUG-2549 | ai:claude
#[test]
fn bug_2549_unreadable_merged_head_allocates_a_dated_branch() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for view in [
        "exit 0".to_string(),
        bug_2549_merged_view(""),
        "exit 1".to_string(),
    ] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = recovery_forge_fixture(&fx.main, &fx.root);
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        git_ok(&fx.main, &["branch", "bug-2451"]);
        crate::test_exec::write_executable(&gh, bug_2549_merged_gh(&view));
        assert_eq!(
            crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None).unwrap(),
            None,
            "{view}"
        );
        let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
        queue_work(&storage, false).unwrap();
        let lease = crate::list_leases(&fx.main).remove(0);
        assert!(lease.branch.starts_with("bug-2451-"), "{}", lease.branch);
        assert!(super::tests::ref_exists(&fx.main, "refs/heads/bug-2451"));
    }
}

// A canonical branch whose tip cannot be resolved to a commit, alongside
// confirmed merged evidence, also falls back to a dated branch instead of
// aborting pickup.
// trace:BUG-2549 | ai:claude
#[test]
fn bug_2549_unresolvable_canonical_tip_allocates_a_dated_branch() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    let merged_head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    // The branch name exists locally but does not name a commit, and origin
    // has no such branch: neither tip source resolves.
    let tree = git_ok(&fx.main, &["rev-parse", "HEAD^{tree}"]);
    let ref_path = git_ok(
        &fx.main,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "refs/heads/bug-2451",
        ],
    );
    std::fs::write(&ref_path, format!("{tree}\n")).unwrap();
    assert!(crate::branch_exists_anywhere(&fx.main, "bug-2451"));
    crate::test_exec::write_executable(
        &gh,
        bug_2549_merged_gh(&bug_2549_merged_view(&merged_head)),
    );
    assert_eq!(
        crate::queue_cmd::canonical_resume_branch(&fx.main, "BUG-2451", true, None).unwrap(),
        None
    );
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    queue_work(&storage, false).unwrap();
    let lease = crate::list_leases(&fx.main).remove(0);
    assert!(lease.branch.starts_with("bug-2451-"), "{}", lease.branch);
}

// trace:TASK-3799 | ai:codex
#[test]
fn story_2768_auto_complete_refuses_before_queue_registration_or_status_bump() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for status in [
        aida_core::RequirementStatus::Draft,
        aida_core::RequirementStatus::Approved,
        aida_core::RequirementStatus::Planned,
    ] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        story_2768_snapshot(&fx.main, 10);
        let storage = aida_core::Storage::new(fx.root.join("requirements.db"));
        let mut req = aida_core::Requirement::new("fresh work".into(), String::new());
        req.spec_id = Some("BUG-2451".into());
        req.status = status.clone();
        req.execution_mode = Some(aida_core::ExecutionMode::Drain);
        let mut store = aida_core::RequirementsStore::default();
        store.requirements.push(req);
        storage.save(&store).unwrap();
        let error = crate::ensure_queued_for_implementer(
            &storage, &fx.main, "test", "BUG-2451", false, None, false,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("10 changes are open"),
            "{error:#}"
        );
        assert!(storage.queue_list("test", false).unwrap().is_empty());
        let token = uuid::Uuid::now_v7().to_string();
        let error = crate::prepare_registered_auto_complete_phase1(
            &storage, &fx.main, "BUG-2451", &token, false, true, false, false, None,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("10 changes are open"),
            "{error:#}"
        );
        assert!(!crate::orchestrator::run_is_live(&fx.main, &token));
        assert_eq!(
            storage
                .load()
                .unwrap()
                .get_requirement_by_spec_id("BUG-2451")
                .unwrap()
                .status,
            status
        );
        assert!(crate::list_leases(&fx.main).is_empty());
        assert!(!fx.main.join(".aida/orchestrator-runs").exists());
        let events_path = crate::events::events_path(&fx.main);
        let before = std::fs::read_to_string(&events_path)
            .unwrap()
            .lines()
            .count();
        // Exercise the in-process member boundary: this must return to the
        // caller so a batch can continue and print its summary.
        let result = crate::run_auto_complete(
            &storage,
            "test",
            "BUG-2451",
            crate::auto_complete::AutoCompleteVariant::Full,
            false,
            None,
            None,
            crate::auto_complete::EscalateMode::Blocks,
            false,
            false,
            false,
            false,
            false,
            false,
            None,
        );
        assert_eq!(
            result.failed_phase,
            Some(crate::auto_complete::Phase::Implementer)
        );
        let events = std::fs::read_to_string(&events_path).unwrap();
        assert_eq!(events.lines().count(), before + 1, "{events}");
        assert!(
            events
                .lines()
                .last()
                .unwrap()
                .contains("10 changes are open"),
            "{events}"
        );
        assert!(storage.queue_list("test", false).unwrap().is_empty());
        assert_eq!(
            storage
                .load()
                .unwrap()
                .get_requirement_by_spec_id("BUG-2451")
                .unwrap()
                .status,
            status
        );
        // trace:BUG-2588 | ai:codex
        assert!(crate::gate::seat_authority::revoke_current().unwrap());
        assert!(
            crate::gate::seat_authority::held_grants("implementer", chrono::Utc::now()).is_empty()
        );
    }
}

// trace:TASK-3799 | ai:codex
#[test]
fn story_2768_approved_canonical_branch_resumes_at_limit_with_audit() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(&fx.main, &fx.root, "");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    story_2768_snapshot(&fx.main, 10);
    git_ok(&fx.main, &["branch", "bug-2451"]);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .status,
        aida_core::RequirementStatus::Approved
    );
    // The orchestrator preflight and ordinary queue pickup both recognize it.
    crate::wip_limit::admit_phase1(&fx.main, &storage, "BUG-2451", false).unwrap();
    queue_work_with(&storage, false, true, None, false).unwrap();
    let leases = crate::list_leases(&fx.main);
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].branch, "bug-2451");
    let events = std::fs::read_to_string(crate::events::events_path(&fx.main)).unwrap();
    assert!(events.contains("wip-limit-override"), "{events}");
    assert!(events.contains("selected for existing work"), "{events}");
}

// A reconciled later-phase drain resume is existing work even if a deliberate
// status reset or completed merge left no open PR or canonical branch.
// trace:TASK-3799 | ai:codex
#[test]
fn story_2768_reconciled_drain_resume_is_exempt_at_limit() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    story_2768_snapshot(&fx.main, 10);
    crate::ensure_queued_for_implementer(
        &storage,
        &fx.main,
        crate::test_env::HERMETIC_TEST_USER,
        "BUG-2451",
        true,
        None,
        false,
    )
    .unwrap();
    let token = uuid::Uuid::now_v7().to_string();
    crate::prepare_registered_auto_complete_phase1(
        &storage, &fx.main, "BUG-2451", &token, false, true, true, false, None,
    )
    .unwrap();
    assert!(crate::orchestrator::run_is_live(&fx.main, &token));
    crate::drain_state::clear_run(&fx.main, &token);
    // trace:BUG-2588 | ai:codex
    assert!(crate::gate::seat_authority::revoke_current().unwrap());
    assert!(crate::gate::seat_authority::held_grants("implementer", chrono::Utc::now()).is_empty());
}

// trace:TASK-3799 | ai:codex
#[test]
fn story_2768_auto_complete_over_wip_reaches_queue_and_registered_phase1() {
    // trace:BUG-2588 | ai:codex
    // Grant fixtures need a private process and HOME before any guard is made.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = forge_fixture(&fx.main, &fx.root, "");
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    ambient.set_key("AIDA_CONTAINED", "0");
    story_2768_snapshot(&fx.main, 10);
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    storage
        .update_atomically(|store| {
            store
                .requirements
                .iter_mut()
                .find(|req| req.spec_id.as_deref() == Some("BUG-2451"))
                .unwrap()
                .execution_mode = Some(aida_core::ExecutionMode::Drain);
        })
        .unwrap();
    // Stop after the queue preflight at an independent, deliberate launch
    // refusal. No phase child is needed to prove the override reached it.
    std::fs::write(fx.main.join(".aida/agents.toml"), "[contained]\nenabled = ").unwrap();
    let result = crate::run_auto_complete(
        &storage,
        crate::test_env::HERMETIC_TEST_USER,
        "BUG-2451",
        crate::auto_complete::AutoCompleteVariant::Full,
        false,
        None,
        None,
        crate::auto_complete::EscalateMode::Blocks,
        true,
        false,
        false,
        true,
        false,
        false,
        None,
    );
    assert_eq!(
        result.failed_phase,
        Some(crate::auto_complete::Phase::Implementer)
    );
    let events = std::fs::read_to_string(crate::events::events_path(&fx.main)).unwrap();
    assert!(events.contains("--over-wip"), "{events}");
    assert!(events.contains("wip-limit-override"), "{events}");
    let admission = crate::ensure_queued_for_implementer(
        &storage,
        &fx.main,
        crate::test_env::HERMETIC_TEST_USER,
        "BUG-2451",
        false,
        None,
        true,
    )
    .unwrap();
    let token = uuid::Uuid::now_v7().to_string();
    crate::prepare_registered_auto_complete_phase1(
        &storage,
        &fx.main,
        "BUG-2451",
        &token,
        false,
        true,
        false,
        true,
        Some(admission),
    )
    .unwrap();
    assert_eq!(
        storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .status,
        aida_core::RequirementStatus::InProgress
    );
    assert!(crate::orchestrator::run_is_live(&fx.main, &token));
    crate::drain_state::clear_run(&fx.main, &token);
    // trace:BUG-2588 | ai:codex
    assert!(crate::gate::seat_authority::revoke_current().unwrap());
    assert!(crate::gate::seat_authority::held_grants("implementer", chrono::Utc::now()).is_empty());
}

// trace:BUG-2600 | ai:codex
#[test]
fn bug_2600_phase1_admission_records_one_override_per_member() {
    // trace:BUG-2588 | ai:codex
    // Process-bound grants must never reach another test's shared-home reads.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for canonical_branch in [false, true] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        story_2768_snapshot(&fx.main, 10);
        if canonical_branch {
            git_ok(&fx.main, &["branch", "bug-2451"]);
        }
        let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
        let admission = crate::ensure_queued_for_implementer(
            &storage,
            &fx.main,
            crate::test_env::HERMETIC_TEST_USER,
            "BUG-2451",
            false,
            None,
            !canonical_branch,
        )
        .unwrap();
        let token = uuid::Uuid::now_v7().to_string();
        crate::prepare_registered_auto_complete_phase1(
            &storage,
            &fx.main,
            "BUG-2451",
            &token,
            false,
            true,
            false,
            !canonical_branch,
            Some(admission),
        )
        .unwrap();
        let events = std::fs::read_to_string(crate::events::events_path(&fx.main)).unwrap();
        assert_eq!(
            events
                .lines()
                .filter(|line| line.contains("wip-limit-override"))
                .count(),
            1,
            "canonical_branch={canonical_branch}: {events}"
        );
        assert!(crate::orchestrator::run_is_live(&fx.main, &token));
        crate::drain_state::clear_run(&fx.main, &token);
        // trace:BUG-2588 | ai:codex
        assert!(crate::gate::seat_authority::revoke_current().unwrap());
        assert!(
            crate::gate::seat_authority::held_grants("implementer", chrono::Utc::now()).is_empty()
        );
    }
}

// A headless (`--no-human`) launching pickup of BUG-2451: the path that
// records a lane result receipt and prints its terminal line.
// trace:BUG-2607 | ai:claude
fn headless_pickup(storage: &crate::Storage) -> anyhow::Result<()> {
    headless_pickup_on_branch(storage, None)
}

fn headless_pickup_on_branch(storage: &crate::Storage, branch: Option<&str>) -> anyhow::Result<()> {
    pickup_mode(storage, branch, false)
}

// trace:BUG-3105 | ai:codex
fn pickup_mode(
    storage: &crate::Storage,
    branch: Option<&str>,
    no_publish: bool,
) -> anyhow::Result<()> {
    crate::queue_cmd::handle_queue_work(
        storage,
        None,
        crate::test_env::HERMETIC_TEST_USER,
        Some("BUG-2451"),
        None,
        /* sandbox: a contained lane passes the host containment preflight */ true,
        /* no_launch */ false,
        crate::queue_cmd::QueueWorkRoleInput::direct(Some("implementer")),
        /* no_pull */ true,
        None,
        branch,
        None,
        false,
        None,
        false,
        false,
        false,
        false,
        None,
        false,
        false,
        None,
        "claude",
        /* no_human */ true,
        crate::phase_driver::AutonomyMode::Default,
        None,
        false,
        false,
        false,
        None,
        None,
        None,
        false,
        false,
        false,
        false,
        None,
        false,
        None,
        None,
        no_publish,
    )
}

// trace:BUG-3105 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn bug_3105_rework_refused_before_setup() {
    with_cold_pickup(|fx, storage| {
        let branch = "bug-2451-rework";
        let git = |args: &[&str]| git_ok(&fx.main, args);
        git(&["checkout", "-qb", branch]);
        std::fs::write(fx.main.join("proof"), "proof").unwrap();
        git(&["add", "proof"]);
        let commit = |message| {
            let status = crate::test_git::git_command()
                .current_dir(&fx.main)
                .args(["commit", "-q", "--allow-empty", "-m", message])
                .status()
                .unwrap();
            assert!(status.success());
        };
        commit("proof");
        git(&["checkout", "-q", "main"]);
        commit("advance");
        forge_fixture(
            &fx.main,
            &fx.root,
            "42\tfix BUG-2451\thttps://example.invalid/42\tbug-2451-rework",
        );
        let state = || (git(&["for-each-ref"]), git(&["worktree", "list"]));
        let before = state();
        let error = pickup_mode(storage, None, true).unwrap_err();
        assert!(
            format!("{error:#}").contains("--no-publish cannot rework"),
            "{error:#}"
        );
        assert_eq!(state(), before);
        assert!(crate::list_leases(&fx.main).is_empty());
    });
}

// trace:BUG-2740 TASK-3154 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn bug_2684_headless_pickup_returns_disk_refusal_and_records_its_receipt() {
    check_disk_refusal(false);
}

// trace:BUG-2740 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn bug_2740_unqueued_disk_refusal_keeps_the_explicit_row() {
    check_disk_refusal(true);
}

#[cfg(target_os = "linux")]
fn check_disk_refusal(unqueued: bool) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    ambient.set_key("AIDA_AGENT_CMD", "/bin/false");
    ambient.set_key(crate::orchestrator::PHASE_ENV, "");
    ambient.set_key(crate::orchestrator::AUTO_COMPLETE_ENV, "");

    // Host readiness precedes the disk check. Answer only its availability
    // probe so the regression also runs on hosts without user namespaces.
    let bin = fx.root.join("probe-bin");
    std::fs::create_dir(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("bwrap"),
        r#"#!/bin/sh
test "$*" = "--ro-bind / / --proc /proc --dev /dev --tmpfs /tmp true"
"#,
    );
    let environment = aida_core::exec_context::Environment::capture();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        environment.get("PATH").unwrap_or_default(),
    ));
    ambient.set_key("PATH", std::env::join_paths(paths).unwrap());

    let user = crate::test_env::HERMETIC_TEST_USER;
    let scope = "BUG-2451";
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, scope);
    if unqueued {
        let row = storage.queue_list(user, true).unwrap().remove(0);
        storage.queue_remove(user, &row.requirement_id).unwrap();
    }
    let _host = saturated_host();
    let _disk = crate::machine_readiness::test_lane_available_bytes(0);
    let error = headless_pickup(&storage).unwrap_err();
    let refusal = crate::lane_disk_deferral::refusal(&error)
        .unwrap_or_else(|| panic!("expected the pickup's disk refusal: {error:#}"));
    assert_eq!(
        crate::exit_code_for_error(&error),
        crate::lane_disk_deferral::EXIT_CODE
    );
    let rows = storage.queue_list(user, true).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].note.as_deref(), Some(refusal.reason().as_str()));
    assert!(crate::list_leases(&fx.main).is_empty());

    let mut receipts = std::fs::read_dir(fx.main.join(".aida/lane-results")).unwrap();
    let path = receipts.next().unwrap().unwrap().path();
    assert!(receipts.next().is_none());
    let receipt: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(receipt["spec"], scope);
    assert_eq!(receipt["started"], false);
    assert_eq!(receipt["result"], "refused-before-start");
    assert_eq!(receipt["reason_code"], "disk-deferred");
}

#[path = "../../../aida-cli/tests/support/mod.rs"]
mod binary_support;

fn with_cold_pickup(test: impl FnOnce(&super::tests::Fixture, &crate::Storage)) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    ambient.unset_key("AIDA_AGENT_MODEL");
    ambient.set_key(
        "AIDA_TEST_GH_BINARY",
        recovery_forge_fixture(&fx.main, &fx.root),
    );
    ambient.set_key(crate::orchestrator::PHASE_ENV, "");
    use binary_support::{fake_claude_with_preflight, SUCCESSFUL_BASH_PREFLIGHT};
    binary_support::contained_lane_host(&fx.root, &fx.root);
    let agent = fx.root.join("fixture-agent");
    let stub = fake_claude_with_preflight(SUCCESSFUL_BASH_PREFLIGHT, "exit 47");
    crate::test_exec::write_executable(&agent, &stub);
    ambient.set_key("AIDA_AGENT_CMD", &agent);
    let env = aida_core::exec_context::Environment::capture();
    let path = env.var("PATH").unwrap();
    ambient.set_key("PATH", format!("{}:{path}", fx.root.display()));
    ambient.set_key("AIDA_STORE_LOCK_TIMEOUT_SECS", "2");
    let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    test(&fx, &storage);
}

fn cold_host(prefix: String, on_wait: impl FnMut() + 'static) {
    crate::lane_admission::TEST_HOST.set(Some(crate::lane_admission::TestHost {
        prefix,
        max_concurrent_cold_starts: 1,
        min_memory_headroom_gib: 1,
        memory_gib: std::rc::Rc::new(std::cell::Cell::new(8)),
        on_wait: Box::new(on_wait),
    }));
}

fn saturated_host() -> std::os::unix::net::UnixDatagram {
    let prefix = crate::lane_admission::TestHost::prefix();
    let holder = crate::lane_admission::TestHost::hold(&prefix, 0);
    cold_host(prefix, || {
        panic!("ineligible pickup waited for a cold-start slot")
    });
    holder
}

// trace:BUG-2740.AC1 | ai:codex
#[test]
fn bug_2740_full_host_reports_branch_owner_before_wait() {
    with_cold_pickup(|fx, storage| {
        story_2768_snapshot(&fx.main, 0);
        let _host = saturated_host();
        let occupied = fx.root.join("occupied");
        git_ok(
            &fx.main,
            &[
                "worktree",
                "add",
                "-b",
                "occupied",
                occupied.to_str().unwrap(),
            ],
        );
        let error = headless_pickup_on_branch(storage, Some("occupied")).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("held by worktree") && message.contains(occupied.to_str().unwrap()),
            "{message}"
        );
    });
}

// trace:BUG-2740 | ai:codex
#[test]
fn bug_2740_full_host_preserves_wip_and_cap_refusals() {
    with_cold_pickup(|fx, storage| {
        let _host = saturated_host();
        story_2768_snapshot(&fx.main, 10);
        let refusal = headless_pickup(storage).unwrap_err();
        assert!(format!("{refusal:#}").contains("--over-wip"), "{refusal:#}");
        story_2768_snapshot(&fx.main, 0);
        let state = crate::test_home::home_dir().unwrap().join(".aida");
        let slots = state.join("standalone-implementers");
        std::fs::create_dir_all(&slots).unwrap();
        std::fs::write(
            state.join("host.toml"),
            "[queue]\nstandalone_implementer_cap = 1\n",
        )
        .unwrap();
        let pid = std::os::unix::process::parent_id();
        std::fs::write(
            slots.join(format!("{pid}.json")),
            format!(r#"{{"pid":{pid},"spec":"OTHER"}}"#),
        )
        .unwrap();
        let refusal = headless_pickup(storage).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&refusal), 34, "{refusal:#}");
        assert!(crate::list_leases(&fx.main).is_empty());
    });
}

// trace:BUG-2740 | ai:codex
#[test]
fn bug_2740_writer_completes_during_wait_and_pickup_spawns() {
    pickup_after_concurrent_write(false);
}

// trace:BUG-2740 | ai:codex
#[test]
fn bug_2740_claim_refusal_after_wait_returns_slot() {
    pickup_after_concurrent_write(true);
}

fn pickup_after_concurrent_write(claim: bool) {
    use crate::lane_admission::TestHost;
    with_cold_pickup(|fx, storage| {
        story_2768_snapshot(&fx.main, 0);
        let _disk = crate::machine_readiness::test_lane_available_bytes(u64::MAX);
        let prefix = TestHost::prefix();
        let mut held = Some(TestHost::hold(&prefix, 0));
        let path = storage.path().to_owned();
        let models = fx.main.join(".aida/agents.toml");
        let original = std::fs::read_to_string(&models).unwrap_or_default();
        let model_config = move |model: &str| {
            let mut config: toml::Table = toml::from_str(&original).unwrap();
            let agents = config
                .entry("agents")
                .or_insert_with(|| toml::Value::Table(Default::default()));
            let vendor = agents
                .as_table_mut()
                .unwrap()
                .entry("claude")
                .or_insert_with(|| toml::Value::Table(Default::default()));
            vendor
                .as_table_mut()
                .unwrap()
                .insert("model".into(), model.into());
            std::fs::write(&models, toml::to_string(&config).unwrap()).unwrap();
        };
        model_config("before-wait");
        cold_host(prefix.clone(), move || {
            model_config("after-wait");
            let writer = crate::Storage::new(&path);
            let write = move || {
                writer.update_atomically(|store| {
                    let req = &mut store.requirements[0];
                    req.tags.insert("concurrent-write".into());
                    if claim {
                        req.status = aida_core::RequirementStatus::InProgress;
                    }
                })
            };
            std::thread::spawn(write).join().unwrap().unwrap();
            assert!(held.take().is_some());
        });
        let error = headless_pickup(storage).unwrap_err();
        let store = storage.load().unwrap();
        assert!(store.requirements[0].tags.contains("concurrent-write"));
        if claim {
            let reason = format!("{error:#}");
            assert!(reason.contains("InProgress but no local lease"), "{reason}");
            assert!(crate::list_leases(&fx.main).is_empty());
        } else {
            assert_eq!(
                aida_core::exec_context::Environment::capture()
                    .var("AIDA_AGENT_MODEL")
                    .ok(),
                Some("after-wait")
            );
            assert_eq!(crate::exit_code_for_error(&error), 47, "{error:#}");
        }
        drop(TestHost::hold(&prefix, 0));
    });
}

// trace:BUG-2740 | ai:codex
#[test]
fn bug_2740_killed_waiter_leaves_holder_and_lease_untouched() {
    let env = aida_core::exec_context::Environment::capture();
    if let Ok(prefix) = env.var("AIDA_TEST_COLD_WAITER") {
        let _disk = crate::machine_readiness::test_lane_available_bytes(u64::MAX);
        cold_host(prefix.into(), || {
            // SAFETY: raise signals only this isolated test process.
            assert_eq!(unsafe { libc::raise(libc::SIGKILL) }, 0);
        });
        return headless_pickup(&crate::Storage::new(".aida-store")).unwrap();
    }
    with_cold_pickup(|fx, _| {
        let prefix = crate::lane_admission::TestHost::prefix();
        let holder = crate::lane_admission::TestHost::hold(&prefix, 0);
        let name = std::thread::current().name().unwrap().to_owned();
        let result =
            std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .current_dir(&fx.main)
                .env("AIDA_TEST_COLD_WAITER", &prefix)
                .status()
                .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(result.signal(), Some(libc::SIGKILL));
        assert!(crate::list_leases(&fx.main).is_empty());
        let address = holder.local_addr().unwrap();
        let busy = std::os::unix::net::UnixDatagram::bind_addr(&address).unwrap_err();
        assert_eq!(busy.kind(), std::io::ErrorKind::AddrInUse);
    });
}
// A foreign clone seat leased on `branch`, dirty when asked.
// trace:BUG-2607 | ai:claude
fn foreign_clone_on(fx: &super::tests::Fixture, branch: &str, dirty: bool) -> std::path::PathBuf {
    let clone = super::s4_host_git_tests::leased_clone_on(fx, branch, "c0ffee260702", branch);
    if dirty {
        std::fs::write(clone.join("unfinished.txt"), "unfinished work\n").unwrap();
    }
    clone
}

// Without --branch, an occupied canonical branch refuses pickup before any
// branch is chosen; the refusal still names the dirty clone on that branch.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_occupied_canonical_refusal_reports_only_a_dirty_clone() {
    if crate::test_env::run_path_isolated_test() || !super::seat_publish_tests::bwrap_live_or_skip()
    {
        return;
    }
    for dirty in [true, false] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = recovery_forge_fixture(&fx.main, &fx.root);
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
        let clone = foreign_clone_on(&fx, "bug-2451", dirty);
        git_ok(&fx.main, &["branch", "-f", "bug-2451", "main"]);
        crate::lane_result::take_emitted_lines();
        let error = headless_pickup(&storage).unwrap_err();
        assert!(
            format!("{error:#}").contains("still has a lease"),
            "{error:#}"
        );
        super::seat_publish_tests::assert_retention_notice(
            &crate::lane_result::take_emitted_lines(),
            "refused-before-start",
            &clone,
            dirty,
        );
    }
}

// A waiting review refuses rework pickup of an open PR; the inferred PR
// branch is recorded first, so the refusal names its dirty clone.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_waiting_rework_refusal_reports_only_a_dirty_clone() {
    if crate::test_env::run_path_isolated_test() || !super::seat_publish_tests::bwrap_live_or_skip()
    {
        return;
    }
    for dirty in [true, false] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(
            &fx.main,
            &fx.root,
            "42\tfix BUG-2451\thttps://example.invalid/42\tbug-2451-rework",
        );
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        let (storage, _) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
        let clone = foreign_clone_on(&fx, "bug-2451-rework", dirty);
        let head = git_ok(&clone, &["rev-parse", "HEAD"]);
        for key in ["PR-42", "BUG-2451"] {
            let record = serde_json::json!({
                "verdict": "waiting",
                "summary": "operator must supply probe evidence; resume with a fresh review",
                "reviewed_sha": head,
                "recorded_at": "2026-11-18T00:00:00Z",
                "recorded_by": "reviewer",
            });
            crate::gate::review_verdict::write_verdict_object_for_spec(
                &crate::gate::review_verdict::verdict_path(&fx.main, key),
                record.as_object().unwrap(),
                Some("BUG-2451"),
            )
            .unwrap();
        }
        crate::lane_result::take_emitted_lines();
        let error = headless_pickup(&storage).unwrap_err();
        assert!(format!("{error:#}").contains("WAITING"), "{error:#}");
        super::seat_publish_tests::assert_retention_notice(
            &crate::lane_result::take_emitted_lines(),
            "refused-before-start",
            &clone,
            dirty,
        );
    }
}

/// STORY-2690: `queue work <Done spec> --role implementer` reaches real session
/// admission on the open change's branch, queued or dequeued, without editing
/// the spec's status; session start alone still refuses Done.
// trace:STORY-2690 | ai:claude
#[test]
fn story_2690_queue_work_admits_a_done_spec_onto_its_open_change() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for dequeued in [false, true] {
        let fx = fixture();
        let mut ambient =
            crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
        let gh = forge_fixture(&fx.main, &fx.root, "");
        let metadata = serde_json::json!({
            "state": "OPEN",
            "title": "fix (BUG-2451)",
            "baseRefName": "main",
            "headRefName": "original-pr",
            "headRefOid": "0123456789012345678901234567890123456789",
            "isCrossRepository": false,
        });
        crate::test_exec::write_executable(
            &gh,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh test'; exit 0; fi\n\
                 if [ \"$1 $2\" = 'pr list' ]; then printf '%s\\n' \
                 '42\tfix (BUG-2451)\thttps://example.invalid/42\toriginal-pr'; exit 0; fi\n\
                 if [ \"$1 $2\" = 'pr view' ]; then printf '%s\\n' '{metadata}'; exit 0; fi\n\
                 exit 1\n"
            ),
        );
        ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
        // The open change's head exists on origin only.
        let old = fx.root.join("old-seat");
        git_ok(
            &fx.main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "original-pr",
                old.to_str().unwrap(),
            ],
        );
        std::fs::write(old.join("original-work"), "must survive\n").unwrap();
        git_ok(&old, &["add", "original-work"]);
        git_ok(
            &old,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit",
                "-qm",
                "fix (BUG-2451)",
            ],
        );
        let head = git_ok(&old, &["rev-parse", "HEAD"]);
        git_ok(
            &old,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "push",
                "-q",
                "origin",
                "HEAD:original-pr",
            ],
        );
        git_ok(&fx.main, &["worktree", "remove", old.to_str().unwrap()]);
        git_ok(&fx.main, &["branch", "-D", "original-pr"]);

        let (storage, set_status) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
        set_status(aida_core::RequirementStatus::Done);
        let req = storage.load().unwrap().requirements.remove(0);
        if dequeued {
            storage
                .queue_remove(crate::test_env::HERMETIC_TEST_USER, &req.id)
                .unwrap();
        }

        // Session start without queue work's verified admission keeps refusing Done.
        let refused = start(
            "BUG-2451",
            &fx.root.join("direct-seat"),
            false,
            Some(Some((42, "original-pr".into()))),
        )
        .err()
        .expect("bare session start must refuse a Done spec")
        .to_string();
        assert!(refused.contains("Done"), "{refused}");
        assert!(crate::list_leases(&fx.main).is_empty());

        queue_work(&storage, false).unwrap_or_else(|e| panic!("dequeued={dequeued}: {e:#}"));
        let leases = crate::list_leases(&fx.main);
        assert_eq!(leases.len(), 1, "dequeued={dequeued}");
        assert_eq!(leases[0].branch, "original-pr", "dequeued={dequeued}");
        assert_eq!(
            git_ok(&leases[0].worktree_path, &["rev-parse", "HEAD"]),
            head
        );
        assert_eq!(
            storage.load().unwrap().requirements[0].status,
            aida_core::RequirementStatus::Done,
            "no status edit is needed or made"
        );
    }
}

// trace:BUG-2736 | ai:codex
#[test]
fn bug_2736_open_lane_pr_into_integration_prevents_prless_recovery() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let mut ambient =
        crate::test_env::AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
    let gh = recovery_forge_fixture(&fx.main, &fx.root);
    ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
    // Spec discovery misses the PR. Only the open-head query can find it.
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh test'; exit 0; fi
[ "$1 $2" = 'pr list' ] || exit 1
head= base= state=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --head|-H) shift; head=$1 ;;
        --base|-B) shift; base=$1 ;;
        --state|-s) shift; state=$1 ;;
    esac
    shift
done
if [ "$head" = bundle-lane ] && [ "$state" = open ] &&
   { [ -z "$base" ] || [ "$base" = integration ]; }; then
    printf '4455\tLane fix\thttps://example.invalid/pull/4455\tbundle-lane\n'
fi
"#,
    );
    let (storage, set_status) = super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
    set_status(aida_core::RequirementStatus::InProgress);
    crate::lane_recovery::reconcile_observed(&fx.main, "BUG-2451", "bundle-lane", Some("abc"))
        .unwrap();
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert_eq!(req.status, aida_core::RequirementStatus::InProgress);
    assert!(!req
        .comments
        .iter()
        .any(|c| c.content.contains("no open PR")));

    crate::lane_recovery::reconcile_observed(&fx.main, "BUG-2451", "other-lane", Some("abc"))
        .unwrap();
    let store = storage.load().unwrap();
    let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
    assert!(req.comments.iter().any(|c| c
        .content
        .contains("no open PR; retained branch `other-lane`")));
}

// trace:STORY-4658 | ai:codex
mod story_4658 {
    use super::*;
    use crate::project_pause::{read, State};
    use crate::test_env::{write_project_config_fixture, AmbientGuard, HERMETIC_TEST_USER};
    use std::fs;
    use std::path::PathBuf;

    const PAUSED: &str = r#"{"schema_version":1,"paused":true,"since":"yesterday","by":"Sam"}"#;
    const RUNNING: &str = r#"{"schema_version":1,"paused":false}"#;
    // trace:STORY-4658 | ai:codex
    use crate::auto_complete::{self as ac, BatchDriver, OrchestrationResult};

    #[test]
    fn story_4658_names() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for (first, next) in [("bug-2451", "BUG-02451"), ("BUG-02451", "bug-2451")] {
            let (answer, _) = answer("queue", Some(first), next, &[], Some(PAUSED));
            assert_ne!(answer.err().as_deref(), Some("paused"));
        }
    }

    #[test]
    fn story_4658_plan() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        story_2768_snapshot(&p.fx.main, 0);
        let before = p.snapshot();
        let plan = || p.run("queue", "BUG-2451", &["--plan-only"]);
        for pause in [PAUSED, "broken"] {
            fs::write(&p.file, pause).unwrap();
            refused(plan());
            assert_eq!(p.snapshot(), before);
        }
        fs::remove_file(&p.file).unwrap();
        plan().unwrap();
        p.leased("bug-2451");
    }

    #[test]
    fn story_4658_date() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        p.tree(&p.lane(), "bug-2451");
        refused(p.run("session", "BUG-2451", &["--branch-style", "date"]));
        drop(p);
        let mut p = Project::new(None);
        let base = format!("bug-2451-{}", chrono::Local::now().format("%Y-%m-%d"));
        git_ok(&p.fx.main, &["branch", &base]);
        for n in 2..=10 {
            git_ok(&p.fx.main, &["branch", &format!("{base}-{n}")]);
        }
        git_ok(&p.fx.main, &["branch", "custom"]);
        p.forge("printf '42\\twork (BUG-2451)\\thttps://example.invalid/42\\tcustom\\tmain\\n'");
        let log = p.fx.root.join("branches");
        crate::test_exec::write_executable(
            &p.fx.root.join("git"),
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nexec /usr/bin/git \"$@\"\n",
                log.display()
            ),
        );
        let env = aida_core::exec_context::Environment::capture();
        p._ambient.set_key(
            "PATH",
            format!("{}:{}", p.fx.root.display(), env.var("PATH").unwrap()),
        );
        p.run("session", "BUG-2451", &["--branch-style", "date"])
            .unwrap();
        p.leased("custom");
        let calls = fs::read_to_string(&p.calls).unwrap();
        assert_eq!(
            calls.lines().filter(|s| s.starts_with("pr list ")).count(),
            4
        );
        let branches = fs::read_to_string(log).unwrap();
        let probe = "rev-parse --verify --quiet refs/heads/";
        assert_eq!(branches.matches(probe).count(), 2, "{branches}");
    }

    impl Project {
        fn admit(&self, spec: &str, resumed: bool) -> anyhow::Result<()> {
            crate::ensure_queued_for_implementer(
                &self.storage,
                &self.fx.main,
                HERMETIC_TEST_USER,
                spec,
                resumed,
                None,
                false,
            )
            .map(drop)
        }

        fn drain(&self, spec: &str, standalone: bool) -> OrchestrationResult {
            crate::run_auto_complete(
                &self.storage,
                HERMETIC_TEST_USER,
                spec,
                ac::AutoCompleteVariant::ThroughCi,
                false,
                None,
                None,
                ac::EscalateMode::Blocks,
                standalone,
                false,
                false,
                false,
                false,
                false,
                None,
            )
        }

        fn queue(&self, count: usize) {
            story_2768_snapshot(&self.fx.main, 0);
            let mut store = self.storage.load().unwrap();
            for i in 1..count {
                let mut req = aida_core::Requirement::new(format!("change {i}"), String::new());
                req.spec_id = Some(format!("BUG-{}", 2451 + i));
                req.status = aida_core::RequirementStatus::Approved;
                store.requirements.push(req);
            }
            for req in &mut store.requirements {
                req.execution_mode = Some(aida_core::ExecutionMode::Drain);
                req.tags.insert("batch:round".into());
            }
            self.storage.save(&store).unwrap();
            let mut entry = self
                .storage
                .queue_list(HERMETIC_TEST_USER, false)
                .unwrap()
                .remove(0);
            self.storage
                .queue_remove(HERMETIC_TEST_USER, &entry.requirement_id)
                .unwrap();
            entry.for_role = Some("implementer".into());
            for req in &store.requirements {
                entry.requirement_id = req.id;
                entry.position += 1;
                self.storage.queue_add(entry.clone()).unwrap();
            }
        }
    }

    #[test]
    fn story_4658_four_doors() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use crate::gate::dispatch_authority::story_4658_dispatch_row;
        for pause in [Some(PAUSED), None, Some("broken")] {
            for door in ["queue", "drain", "scheduled tick", "dispatch run"] {
                if matches!(door, "scheduled tick" | "dispatch run") {
                    story_4658_dispatch_row(pause, door == "scheduled tick");
                    continue;
                }
                let p = Project::new(pause);
                story_2768_snapshot(&p.fx.main, 0);
                let before = p.snapshot();
                let result = if door == "queue" {
                    p.work()
                } else {
                    p.admit("BUG-2451", false)
                };
                if let Some(data) = pause {
                    let text = refused(result);
                    assert!(text.contains(if data == PAUSED {
                        "since yesterday by Sam"
                    } else {
                        "paused.json"
                    }));
                    assert_eq!(before, p.snapshot());
                } else {
                    result.unwrap();
                }
            }
        }
    }

    struct Round<'a> {
        p: &'a Project,
        batch: bool,
        seen: Vec<String>,
        ran: Vec<String>,
        lift: bool,
        child: bool,
        open: Option<String>,
    }
    impl BatchDriver for Round<'_> {
        fn next_head(&mut self) -> Option<String> {
            self.next_head_excluding(&[])
        }
        fn next_head_excluding(&mut self, excluded: &[String]) -> Option<String> {
            if self.child {
                return ["BUG-2451", "BUG-2452"]
                    .into_iter()
                    .map(String::from)
                    .find(|id| !excluded.contains(id));
            }
            let mut omit = excluded.to_vec();
            omit.extend(self.ran.clone());
            if self.batch {
                crate::resolve_batch_members(&self.p.storage, HERMETIC_TEST_USER, "round", None)
                    .unwrap()
                    .into_iter()
                    .map(|m| m.1)
                    .find(|id| !omit.contains(id))
            } else {
                crate::drain_next_n::resolve_next_n_head_excluding(
                    &self.p.storage,
                    HERMETIC_TEST_USER,
                    None,
                    &omit,
                )
                .0
                .map(|p| p.spec)
            }
        }
        fn stop_requested(&mut self) -> bool {
            false
        }
        fn run_spec(&mut self, spec: &str) -> OrchestrationResult {
            assert!(
                self.seen.len() < 3 && !self.seen.iter().any(|s| s == spec),
                "repeated {spec}"
            );
            self.seen.push(spec.into());
            if self.child {
                let result = self.p.drain(spec, true);
                assert_eq!(result.exit_code, 0, "{result:?}");
                let path = self.p.fx.root.join("sidecar");
                return crate::drain_batch::read_pipelined_child_result_sidecar(&path).unwrap();
            }
            if self.open.as_deref() == Some(spec) || (self.lift && self.seen.len() > 1) {
                self.p.admit(spec, false).unwrap();
                self.ran.push(spec.into());
                return OrchestrationResult::ok();
            }
            let result = self.p.drain(spec, false);
            if self.lift {
                fs::remove_file(&self.p.file).unwrap();
            }
            result
        }
    }

    impl Project {
        fn round(&self, batch: bool) -> Round<'_> {
            Round {
                p: self,
                batch,
                seen: vec![],
                ran: vec![],
                lift: false,
                child: false,
                open: None,
            }
        }
    }

    fn drive(round: &mut Round<'_>) -> ac::BatchDrainResult {
        let mut stop = None;
        let caps = crate::drain_caps::DrainCaps {
            max_iterations: Some(1),
            ..Default::default()
        };
        let result = ac::drain_batch_with_caps(
            round,
            None,
            Some(0),
            &caps,
            std::time::Instant::now(),
            &mut stop,
        );
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert!(result.shelved.is_empty() && result.skipped.is_empty());
        assert!(result.stopped_at.is_none());
        assert!(crate::drain_state::DrainState::read(&round.p.fx.main).is_none());
        result
    }

    #[test]
    fn story_4658_three() {
        if let Some(output) = crate::test_env::run_path_isolated_test_output() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.matches("wait for the end of the pause").count(),
                1,
                "{stderr}"
            );
            assert!(
                stderr.trim_end().ends_with(
                    "3 new changes wait for the end of the pause on this computer (since yesterday, by Sam)"
                ),
                "{stderr}"
            );
            return;
        }
        let p = Project::new(Some(PAUSED));
        p.queue(3);
        let before = p.snapshot();
        let mut round = p.round(false);
        let result = drive(&mut round);
        assert_eq!(round.seen, ["BUG-2451", "BUG-2452", "BUG-2453"]);
        assert_eq!(result.paused.ids, round.seen);
        assert!(round.ran.is_empty());
        assert_eq!(
            result.paused.line(),
            "3 new changes wait for the end of the pause on this computer (since yesterday, by Sam)"
        );
        let mut obj = serde_json::Map::new();
        result.paused.add_json(&mut obj);
        assert_eq!(obj["paused_count"], 3);
        assert_eq!(obj["paused_ids"], serde_json::json!(round.seen));
        assert_eq!(p.snapshot(), before);
        let id = p.storage.queue_list(HERMETIC_TEST_USER, false).unwrap()[0].requirement_id;
        p.storage.queue_remove(HERMETIC_TEST_USER, &id).unwrap();
        let fake = p.fx.root.join("queue-add");
        crate::test_exec::write_executable(&fake, "#!/bin/sh\nexit 1\n");
        let _exe = crate::kernel::test_aida_exe::set(fake);
        refused(p.admit("BUG-2451", false));
        result.paused.report(false);
    }

    #[test]
    fn story_4658_resumed() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        refused(p.admit("BUG-2451", true));
        refused(
            crate::prepare_registered_auto_complete_phase1(
                &p.storage, &p.fx.main, "BUG-2451", "unused", false, true, true, false, None,
            )
            .map(drop),
        );
    }

    #[test]
    fn story_4658_mixed() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        p.queue(2);
        let before = p.snapshot();
        for batch in [false, true] {
            for (open, new) in [("BUG-2451", "BUG-2452"), ("BUG-2452", "BUG-2451")] {
                p.forge(&format!("printf '42\\twork ({open})\\thttps://example.invalid/42\\topen-lane\\tmain\\n'"));
                let mut round = p.round(batch);
                round.open = Some(open.into());
                let result = ac::drain_batch(&mut round, None, Some(0));
                assert_eq!(result.exit_code, 0);
                assert_eq!(round.ran, [open]);
                assert_eq!(result.paused.ids, [new]);
                assert_eq!(p.snapshot(), before);
            }
        }
    }

    #[test]
    fn story_4658_lift() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        p.queue(2);
        let mut round = p.round(false);
        round.lift = true;
        let result = drive(&mut round);
        assert_eq!(result.paused.ids, ["BUG-2451"]);
        assert_eq!(round.ran, ["BUG-2452"]);
    }

    // trace:STORY-4658 | ai:codex
    #[test]
    fn story_4658_sender() {
        let env = aida_core::exec_context::Environment::capture();
        let Ok(input) = env.var("AIDA_TEST_PICKUP_ARGS") else {
            return;
        };
        let mut lines = input.lines();
        let mode = lines.next().unwrap();
        let storage = crate::Storage::new(".aida-store");
        if mode == "replace" {
            let store = storage.load().unwrap();
            let id = store.get_requirement_by_spec_id("BUG-2451").unwrap().id;
            let rows = storage.queue_list(OWNER, true).unwrap();
            let mut row = rows.into_iter().find(|r| r.requirement_id == id).unwrap();
            row.position += 500;
            row.note = Some("moved".into());
            storage.queue_add(row.clone()).unwrap();
            fs::write(".aida/replacement", serde_json::to_vec(&row).unwrap()).unwrap();
            let store = storage.load().unwrap();
            let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
            storage
                .update_spec_atomically(req, |r| {
                    r.status = aida_core::RequirementStatus::InProgress;
                    r.modified_at = chrono::Utc::now();
                    r.title = "independent pickup".into();
                })
                .unwrap();
        }
        if mode == "publish" {
            fs::write(".aida/seen", remote_row(Path::new("../remote"))).unwrap();
        }
        if matches!(mode, "pause" | "replace" | "publish") {
            fs::write(".aida/paused.json", PAUSED).unwrap();
        }
        use clap::Parser;
        let args = crate::queue_cmd::QueueArgs::try_parse_from(lines.chain(["--no-pull"])).unwrap();
        let _disk = crate::machine_readiness::test_lane_available_bytes(u64::MAX);
        let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
        if let Err(e) =
            crate::queue_cmd::handle_queue_command(&args.inner, &storage, storage.path())
        {
            eprintln!("{e:#}");
            std::process::exit(crate::exit_code_for_error(&e));
        }
    }

    // trace:STORY-4658 | ai:codex
    fn remote_row(remote: &Path) -> String {
        let branch = git_ok(
            remote,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        );
        let path = "registry/queues/role%3Aimplementer.yaml";
        if git_ok(remote, &["ls-tree", &branch, "--", path]).is_empty() {
            return String::new();
        }
        git_ok(remote, &["show", &format!("{branch}:{path}")])
    }

    fn publication(mode: &str, enabled: bool, existing: bool) {
        let (p, _exe) = Project::child(mode, false);
        let store = p.storage.path();
        let id = p
            .storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-2451")
            .unwrap()
            .id;
        let old = existing.then(|| p.routed());
        let order = p.rows();
        let remote = p.fx.root.join("remote");
        let flags = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"];
        let git = |dir: &Path, args: &[&str]| git_ok(dir, &[&flags[..], args].concat());
        git(
            store,
            &["clone", "-q", "--bare", ".", remote.to_str().unwrap()],
        );
        git(
            store,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let log = remote.join("pushes");
        crate::test_exec::write_executable(
            &remote.join("hooks/post-receive"),
            "#!/bin/sh\necho push >> pushes\n",
        );
        let setting = if enabled { "per-write" } else { "manual" };
        write_project_config_fixture(&p.fx.main, &format!("store_path = \".aida-store\"\n[store.sync]\nauto_push = \"{setting}\"\n[forge]\nprovider = \"github\"\n"));
        let result = p.drain("BUG-2451", true);
        assert!(result.pause_reason().is_some(), "{result:?}");
        let seen = fs::read_to_string(p.fx.main.join(".aida/seen")).unwrap();
        assert_eq!(
            seen.contains(&id.to_string()),
            enabled || existing,
            "{seen}"
        );
        // The agent saw the row the queue command wrote, without the old scope.
        assert_eq!(seen.contains("for_scope"), existing && !enabled, "{seen}");
        assert_eq!(p.rows(), order);
        assert_eq!(p.rows().into_iter().find(|r| r.requirement_id == id), old);
        let remote = remote_row(&remote);
        let there: Vec<aida_core::QueueEntry> = if remote.is_empty() {
            Vec::new()
        } else {
            serde_yaml::from_str(&remote).unwrap()
        };
        assert_eq!(there, order);
        let pushes = fs::read_to_string(log).unwrap_or_default();
        assert_eq!(pushes.lines().count(), if enabled { 2 } else { 0 });
    }

    #[test]
    fn story_4658_publish() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        publication("publish", true, false);
        publication("publish", false, false);
    }

    #[test]
    fn story_4658_existing() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        publication("publish", true, true);
        publication("publish", false, true);
    }

    /// Without a pause the start takes the row another person routed for
    /// itself, as the queue command always did, and not its foreign scope.
    // trace:STORY-4658 | ai:claude
    #[test]
    fn story_4658_foreign_scope() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use super::super::orphan_reentry_tests as orphan;
        let (p, _exe) = Project::child("agent", true);
        let lease = orphan::orphaned_worktree(&p.fx.main, "BUG-2452");
        orphan::set_owner(&p.fx.main, &lease, std::process::id());
        let old = p.routed();
        let result = p.drain("BUG-2451", true);
        assert!(p.fx.main.join("ran").exists(), "{result:?}");
        let row = |r: &aida_core::QueueEntry| r.requirement_id == old.requirement_id;
        assert_eq!(p.rows().into_iter().find(row).unwrap().for_scope, None);
        assert!(crate::list_leases(&p.fx.main)
            .iter()
            .any(|l| l.id == lease.id));
    }

    /// The person's own row is enough: no command runs and nothing is pushed.
    // trace:STORY-4658 | ai:claude
    #[test]
    fn story_4658_own_row() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (p, _exe) = Project::child("agent", false);
        let old = p.routed();
        let mut own = old.clone();
        own.user_id = HERMETIC_TEST_USER.into();
        p.storage.queue_add(own).unwrap();
        p.admit("BUG-2451", false).unwrap();
        assert!(p.rows().contains(&old));
    }

    const OWNER: &str = "role:implementer";
    impl Project {
        fn rows(&self) -> Vec<aida_core::QueueEntry> {
            self.storage.queue_list(OWNER, true).unwrap()
        }
        /// BUG-2451 as another person routed it: a scope, a note, a place.
        fn routed(&self) -> aida_core::QueueEntry {
            self.admit("BUG-2451", false).unwrap();
            let mut row = self.rows().remove(0);
            let mut other = row.clone();
            let store = self.storage.load().unwrap();
            other.requirement_id = store.get_requirement_by_spec_id("BUG-2452").unwrap().id;
            other.position = 9000;
            self.storage.queue_add(other).unwrap();
            row.position = 500;
            row.added_by = "sam".into();
            row.note = Some("first".into());
            row.for_scope = Some("BUG-2452".into());
            self.storage.queue_add(row.clone()).unwrap();
            row
        }
        fn child(mode: &str, plan: bool) -> (Self, crate::kernel::test_aida_exe::Guard) {
            let mut p = Project::new(None);
            p.queue(2);
            let rows = p.storage.queue_list(HERMETIC_TEST_USER, true).unwrap();
            let id = rows[0].requirement_id;
            p.storage.queue_remove(HERMETIC_TEST_USER, &id).unwrap();
            drop(p._ambient);
            p._ambient = AmbientGuard::hermetic_with_seat(&p.fx.main, "advisor", &["implementer"]);
            p._ambient.set_key("AIDA_TEST_GH_BINARY", &p.gh);
            if plan {
                p._ambient.set_key("AIDA_WITH_PLAN", "1");
            }
            let exe = p.fx.root.join("pickup");
            let bin = crate::aida_bin::current_executable_path().unwrap();
            let main = p.fx.main.display();
            let script = format!(
                r#"#!/bin/sh
cd '{main}'
export AIDA_TEST_PICKUP_ARGS="$(printf '%s\n' '{mode}' "$@")"
exec '{}' story_4658_sender --nocapture
"#,
                bin.display()
            );
            crate::test_exec::write_executable(&exe, script);
            let agent = p.fx.root.join("claude");
            let pause = if mode == "late" {
                format!("echo '{PAUSED}' > '{}'", p.file.display())
            } else {
                String::new()
            };
            let body = format!("touch '{}/ran'\n{pause}\nexit 45", p.fx.main.display());
            crate::test_exec::write_executable(&agent, format!("#!/bin/sh\n{body}\n"));
            let env = aida_core::exec_context::Environment::capture();
            let path = env.var("PATH").unwrap();
            p._ambient
                .set_key("PATH", format!("{}:{path}", p.fx.root.display()));
            p._ambient.set_key("AIDA_RETRY_TRANSIENT", "0");
            (p, crate::kernel::test_aida_exe::set(exe))
        }
    }

    #[test]
    fn story_4658_child() {
        late_pause("replace");
    }

    #[test]
    fn story_4658_rollback() {
        late_pause("pause");
    }

    fn late_pause(mode: &str) {
        if crate::test_env::run_path_isolated_test() {
            return;
        }

        let (p, _exe) = Project::child(mode, false);
        if mode == "replace" {
            p.routed();
        }
        let result = p.drain("BUG-2451", true);
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert!(result.pause_reason().is_some());
        let rows = p.rows();
        let store = p.storage.load().unwrap();
        let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
        if mode == "pause" {
            assert!(rows.is_empty());
            assert_eq!(req.status, aida_core::RequirementStatus::Approved);
        } else {
            let row = rows.iter().find(|r| r.requirement_id == req.id).unwrap();
            assert_eq!(
                serde_json::to_vec(row).unwrap(),
                fs::read(p.fx.main.join(".aida/replacement")).unwrap()
            );
            assert_eq!(req.status, aida_core::RequirementStatus::InProgress);
            assert_eq!(req.title, "independent pickup");
        }
        assert!(req.failure_reason.is_none());
    }

    #[test]
    fn story_4658_agent_exit() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for mode in ["agent", "late"] {
            let (p, _exe) = Project::child(mode, false);
            let result = p.drain("BUG-2451", true);
            assert!(p.fx.main.join("ran").exists(), "{result:?}");
            assert_eq!(result.failed_phase, Some(ac::Phase::Implementer));
            assert_eq!(p.rows().len(), 1);
            assert_eq!(result.failure.unwrap().kind, ac::FailureKind::NoPr);
            let store = p.storage.load().unwrap();
            let req = store.get_requirement_by_spec_id("BUG-2451").unwrap();
            assert_eq!(req.status, aida_core::RequirementStatus::NeedsAttention);
        }
    }

    #[test]
    fn story_4658_plan_child() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (p, _exe) = Project::child("agent", true);
        let failure = p.drain("BUG-2451", true);
        assert!(p.fx.main.join("ran").exists());
        assert_eq!(failure.failed_phase, Some(ac::Phase::Implementer));
        assert_eq!(p.rows().len(), 1);
        drop(p);
        let (mut p, _exe) = Project::child("pause", true);
        let path = p.fx.root.join("sidecar");
        p._ambient.set_key("AIDA_PIPELINED_RESULT_PATH", &path);
        let mut round = p.round(true);
        round.child = true;
        let result = drive(&mut round);
        assert_eq!(result.paused.ids, ["BUG-2451", "BUG-2452"]);
        assert!(result.paused.line().starts_with("2 new changes wait"));
        assert!(p.rows().is_empty());
    }

    #[test]
    fn story_4658_claim() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(None);
        use super::super::orphan_reentry_tests as orphan;
        let mut lease = orphan::orphaned_worktree(&p.fx.main, "BUG-2451");
        lease.claim_verb = true;
        lease.worktree_path = p.fx.main.clone();
        orphan::write_lease(&p.fx.main, &lease);
        fs::write(&p.file, PAUSED).unwrap();
        refused(crate::project_pause::check_start(
            "BUG-2451",
            None,
            (Some("other"), None),
            None,
        ));
    }

    #[test]
    fn story_4658_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(".aida/paused.json");
        fs::create_dir(root.join(".aida")).unwrap();
        assert_eq!(read(root), State::Running);
        fs::write(&path, RUNNING).unwrap();
        assert_eq!(read(root), State::Running);
        for (input, since, by) in [
            (PAUSED, "yesterday", "Sam".to_owned()),
            (
                r#"{"schema_version":1,"paused":true,"future":42}"#,
                "unknown",
                "unknown".to_owned(),
            ),
            (
                r#"{"schema_version":1,"paused":true,"since":"a\tb","by":"A\nb"}"#,
                "ab",
                "Ab".to_owned(),
            ),
        ] {
            fs::write(&path, input).unwrap();
            assert_eq!(
                read(root),
                State::Paused {
                    since: since.into(),
                    by
                }
            );
        }
        let name = "é".repeat(81);
        let input = PAUSED.replace("Sam", &name);
        let input = format!("{input}{}", " ".repeat(65536 - input.len()));
        fs::write(&path, &input).unwrap();
        assert_eq!(
            read(root),
            State::Paused {
                since: "yesterday".into(),
                by: "é".repeat(80)
            }
        );
        for input in [
            format!("{input} "),
            "broken".into(),
            r#"{"schema_version":2,"paused":false}"#.into(),
            r#"{"schema_version":1,"paused":"true"}"#.into(),
            r#"{"schema_version":1}"#.into(),
        ] {
            fs::write(&path, input).unwrap();
            assert!(matches!(read(root), State::Unreadable(_)));
        }
        fs::remove_file(&path).unwrap();
        let target = root.join("target");
        fs::write(&target, RUNNING).unwrap();
        std::os::unix::fs::symlink(target, &path).unwrap();
        assert!(matches!(read(root), State::Unreadable(_)));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(read(root), State::Unreadable(_)));
        fs::remove_dir(&path).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        assert!(matches!(read(root), State::Unreadable(_)));
    }

    struct Project {
        fx: super::super::tests::Fixture,
        _ambient: AmbientGuard,
        storage: crate::Storage,
        file: PathBuf,
        gh: PathBuf,
        calls: PathBuf,
    }

    impl Project {
        fn new(pause: Option<&str>) -> Self {
            Self::with_done(pause, false)
        }

        fn with_done(pause: Option<&str>, done: bool) -> Self {
            let fx = fixture();
            let mut ambient = AmbientGuard::hermetic_with_seat(&fx.main, "implementer", &[]);
            let gh = forge_fixture(&fx.main, &fx.root, "");
            ambient.set_key("AIDA_TEST_GH_BINARY", &gh);
            story_2768_snapshot(&fx.main, 10);
            let config = "store_path = \".aida-store\"\n[forge]\nprovider = \"github\"\n";
            write_project_config_fixture(&fx.main, config);
            let (storage, set_status) =
                super::super::orphan_reentry_tests::queued_scope(&fx.main, "BUG-2451");
            if done {
                set_status(aida_core::RequirementStatus::Done);
            }
            let file = fx.main.join(".aida/paused.json");
            if let Some(data) = pause {
                fs::write(&file, data).unwrap();
            }
            let calls = fx.root.join("calls");
            let project = Self {
                fx,
                _ambient: ambient,
                storage,
                file,
                gh,
                calls,
            };
            project.forge("exit 0");
            project
        }

        fn forge(&self, reply: &str) {
            crate::test_exec::write_executable(&self.gh, format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nif [ \"$1\" = --version ]; then echo 'gh test'; exit 0; fi\n{reply}\n",
                self.calls.display()
            ));
        }

        fn work(&self) -> anyhow::Result<()> {
            queue_work(&self.storage, false)
        }

        fn lane(&self) -> PathBuf {
            crate::session_start::pickup_worktree_path(&self.fx.main, "bug-2451").unwrap()
        }

        fn tree(&self, path: &Path, branch: &str) {
            git_ok(
                &self.fx.main,
                &["worktree", "add", "-B", branch, path.to_str().unwrap()],
            );
        }

        fn run(&self, door: &str, id: &str, flags: &[&str]) -> anyhow::Result<()> {
            use crate::agent_launch::{AgentArgs, LaneBranch, SessionArgs};
            use crate::queue_cmd::QueueArgs;
            let args = match door {
                "session" => vec!["aida", "session", "start", "--owns", id],
                "agent" => vec!["aida", "agent", "new", "codex", "--spec", id],
                _ => vec!["aida", "queue", "work", id, "--no-launch", "--no-pull"],
            };
            let cli = crate::TEST_CLI
                .try_parse_from(args.into_iter().chain(flags.iter().copied()))
                .unwrap();
            match door {
                "session" => crate::agent_launch::handle_session_command(
                    &cli.command.registered::<SessionArgs>().inner,
                ),
                "agent" => {
                    let crate::cli::AgentCommand::New {
                        command: Some(command),
                        ..
                    } = cli.command.registered::<AgentArgs>().inner
                    else {
                        panic!("expected agent new");
                    };
                    let o = command.options();
                    crate::agent_launch::prepare_agent_launch_attempt_on_branch(
                        &self.fx.main,
                        o.role.clone(),
                        o.spec.clone(),
                        "codex",
                        None,
                        o.cwd.as_deref(),
                        false,
                        LaneBranch {
                            branch: o.branch.clone(),
                            base: o.base.clone(),
                        },
                    )
                    // Dropping the receipt would take the session back.
                    .map(|(_, receipt)| {
                        if let Some(mut receipt) = receipt {
                            receipt.disarm();
                        }
                    })
                }
                _ => crate::queue_cmd::handle_queue_command(
                    &cli.command.registered::<QueueArgs>().inner,
                    &self.storage,
                    self.storage.path(),
                ),
            }
        }

        fn leased(&self, branch: &str) {
            let leases = crate::list_leases(&self.fx.main);
            assert_eq!(leases.len(), 1);
            assert_eq!(leases[0].branch, branch);
        }

        fn snapshot(&self) -> (String, String, String, String, String) {
            let main = &self.fx.main;
            let queue = self.storage.queue_list(HERMETIC_TEST_USER, true).unwrap();
            let req = self.storage.load().unwrap().requirements;

            (
                format!("{queue:?}"),
                format!("{req:?}"),
                format!("{:?}", crate::list_leases(main)),
                git_ok(main, &["worktree", "list", "--porcelain"]),
                git_ok(main, &["branch", "--list"]),
            )
        }
    }

    fn refused(result: anyhow::Result<()>) -> String {
        let error = result.unwrap_err();
        assert_eq!(
            crate::orchestrator_leases::exit_code_for_error(&error),
            45,
            "{error:#}"
        );
        error.to_string()
    }

    fn passed(result: anyhow::Result<()>) {
        if let Err(error) = result {
            assert_ne!(
                crate::orchestrator_leases::exit_code_for_error(&error),
                45,
                "{error:#}"
            );
        }
    }

    #[test]
    fn story_4658_queue_unchanged() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        story_2768_snapshot(&p.fx.main, 0);
        let before = p.snapshot();
        assert_eq!(refused(p.work()), "BUG-2451 was not started: this project is paused on this computer since yesterday by Sam. Work under way goes on. The change keeps its status and its place in the queue. Other computers are not affected.");
        assert_eq!(p.snapshot(), before);
        queue_work(&p.storage, true).unwrap();
        refused(queue_work_with(&p.storage, false, true, None, true));
        assert_eq!(p.snapshot(), before);
    }

    #[test]
    fn story_4658_under_way() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        refused(super::super::orphan_reentry_tests::queue_work(
            &p.storage,
            "BUG-2451",
            None,
            None,
            Some(""),
        ));
        git_ok(&p.fx.main, &["branch", "bug-2451"]);
        refused(p.work());
        drop(p);
        let p = Project::new(Some(PAUSED));
        p.forge("printf '42\\twork (BUG-2451)\\thttps://example.invalid/42\\topen-lane\\tmain\\n'");
        git_ok(&p.fx.main, &["branch", "open-lane"]);
        p.work().unwrap();
        p.leased("open-lane");
    }

    // trace:STORY-4658 | ai:codex
    fn paused_uuid(door: &str, reply: &str, expected: &str) {
        let p = Project::new(Some(PAUSED));
        p.forge(reply);
        let id = p.storage.load().unwrap().requirements[0].id.to_string();
        assert!(!p.lane().exists());
        assert!(crate::list_leases(&p.fx.main).is_empty());
        let flags = if door == "agent" {
            &["--bg", "--branch", "custom"][..]
        } else {
            &["--branch", "custom"]
        };
        let result = p.run(door, &id, flags);
        let calls = fs::read_to_string(&p.calls).unwrap_or_default();
        assert!(calls.contains("--search BUG-2451 "), "{door}: {calls}");
        if expected.is_empty() {
            result.unwrap();
            p.leased("custom");
        } else {
            let text = refused(result);
            assert!(text.contains(expected), "{door}: {text}");
        }
    }

    #[test]
    fn story_4658_uuid_open() {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        for door in ["session", "agent"] {
            paused_uuid(
                door,
                "printf '42\\twork (BUG-2451)\\thttps://example.invalid/42\\tcustom\\tmain\\n'",
                "",
            );
        }
    }

    /// The first of these UUIDs has the form of a spec ID, the second has not.
    /// The request is found by the spec ID only.
    // trace:STORY-4658 | ai:claude
    #[test]
    fn story_4658_uuid_like_an_id() {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        for (id, like) in [
            ("a1234567-1234-4123-8123-123456789012", true),
            ("a1234567-1234-4123-8123-12345678901f", false),
        ] {
            assert_eq!(
                aida_core::id_identity::IdKey::parse(id).is_some(),
                like,
                "{id}"
            );
            for door in ["session", "agent"] {
                for open in [true, false] {
                    let p = Project::new(Some(PAUSED));
                    let mut store = p.storage.load().unwrap();
                    store.requirements[0].id = id.parse().unwrap();
                    p.storage.save(&store).unwrap();
                    let found = p.storage.load().unwrap();
                    assert_eq!(found.requirements.len(), 1, "{id}");
                    let row =
                        "42\\twork (BUG-2451)\\thttps://example.invalid/42\\tcustom\\tmain\\n";
                    let reply = if open {
                        format!("printf '{row}'")
                    } else {
                        ":".into()
                    };
                    p.forge(&format!(
                        "case \"$*\" in *'--search BUG-2451 '*) {reply};; esac; exit 0"
                    ));
                    let flags = ["--bg", "--branch", "custom"];
                    let flags = &flags[usize::from(door != "agent")..];
                    let result = p.run(door, id, flags);
                    let calls = fs::read_to_string(&p.calls).unwrap_or_default();
                    assert!(calls.contains("--search BUG-2451 "), "{door} {id}: {calls}");
                    if open {
                        result.unwrap_or_else(|e| panic!("{door} {id}: {e:#}"));
                        p.leased("custom");
                    } else {
                        let text = refused(result);
                        assert!(
                            text.contains("paused on this computer"),
                            "{door} {id}: {text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn story_4658_uuid_refused() {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        for door in ["session", "agent"] {
            paused_uuid(door, "exit 0", "paused on this computer");
            paused_uuid(
                door,
                "echo /offline >&2; exit 1",
                "The forge could not be asked.",
            );
        }
    }

    #[test]
    fn story_4658_counts() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for uuid in [true, false] {
            let p = Project::new(None);
            let id = p.storage.load().unwrap().requirements[0].id.to_string();
            let name = if uuid { &id } else { "BUG-2451" };
            p.run("session", name, &["--branch", "custom"]).unwrap();
            let calls = fs::read_to_string(&p.calls).unwrap_or_default();
            assert_eq!(calls.lines().count(), if uuid { 0 } else { 2 }, "{calls}");
            assert_eq!(calls.contains("--search BUG-2451 "), !uuid);
        }
    }

    #[test]
    fn story_4658_forge_count() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for pause in [None, Some(RUNNING)] {
            let p = Project::new(pause);
            let error = p.work().unwrap_err();
            assert!(
                error.to_string().contains("10 changes are open"),
                "{error:#}"
            );
            p.forge("echo unavailable >&2; exit 1");
            let error = p.run("session", "BUG-2451", &[]).unwrap_err();
            assert!(error.to_string().contains("unavailable"), "{error:#}");
            let calls = fs::read_to_string(&p.calls).unwrap();
            assert_eq!(calls.lines().count(), 5, "{calls}");
            drop(p);
            for door in ["session", "agent"] {
                let p = Project::new(pause);
                p.run(door, "BUG-2451", &[]).unwrap();
                let calls = fs::read_to_string(&p.calls).unwrap();
                assert_eq!(calls.lines().count(), 2, "{door}: {calls}");
            }
        }
    }

    #[test]
    fn story_4658_forge_failure() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(None);
        p.forge("echo unavailable >&2; exit 1");
        let error = p.work().unwrap_err().to_string();
        assert!(error.contains("unavailable"), "{error}");
        fs::write(&p.file, PAUSED).unwrap();
        let message = refused(p.work());
        assert!(
            message.contains("paused on this computer") && message.contains(&error),
            "{message}"
        );
        p.tree(&p.lane(), "bug-2451");
        assert_eq!(p.work().unwrap_err().to_string(), error);
    }

    #[test]
    fn story_4658_unreadable() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some("broken"));
        let error = refused(p.work());
        assert!(
            error.contains(".aida/paused.json") && !error.contains(p.fx.main.to_str().unwrap()),
            "{error}"
        );
    }

    #[test]
    fn story_4658_linked_checkout() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        let tree = p.fx.root.join("linked");
        git_ok(
            &p.fx.main,
            &["worktree", "add", "--detach", tree.to_str().unwrap()],
        );
        fs::create_dir(tree.join(".aida")).unwrap();
        drop(p._ambient);
        let mut guard = AmbientGuard::hermetic_with_seat(&tree, "implementer", &[]);
        guard.set_key("AIDA_TEST_GH_BINARY", &p.gh);
        refused(queue_work(&p.storage, false));
        fs::remove_file(&p.file).unwrap();
        fs::write(tree.join(".aida/paused.json"), PAUSED).unwrap();
        passed(queue_work(&p.storage, false));
    }

    #[test]
    fn story_4658_review() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        drop(p._ambient);
        let mut guard = AmbientGuard::hermetic_with_seat(&p.fx.main, "reviewer", &[]);
        guard.set_key("AIDA_TEST_GH_BINARY", &p.gh);
        passed(pickup_as(
            &p.storage, "PR-42", "reviewer", false, true, None, false,
        ));
        passed(pickup_as(
            &p.storage, "BUG-2451", "reviewer", false, true, None, false,
        ));
    }

    const TWO: &str = "printf '42\\twork (BUG-2451)\\thttps://example.invalid/42\\tfix-a\\tmain\\n43\\twork (BUG-2451)\\thttps://example.invalid/43\\tfix-b\\tmain\\n'";

    #[test]
    fn story_4658_multiple() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for door in ["session", "agent"] {
            let p = Project::new(Some(PAUSED));
            git_ok(&p.fx.main, &["branch", "fix-a"]);
            p.forge(TWO);
            let error = p.run(door, "BUG-2451", &[]).unwrap_err();
            assert!(
                format!("{error:#}")
                    .contains("multiple open changes: #42 on `fix-a`, #43 on `fix-b`"),
                "{error:#}"
            );
            let flags = match door {
                "agent" => &["--bg", "--branch", "fix-a"][..],
                _ => &["--branch", "fix-a"],
            };
            p.run(door, "BUG-2451", flags).unwrap();
            p.leased("fix-a");
        }
    }

    #[test]
    fn story_4658_custom() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        let tree = p.fx.root.join("custom");
        p.tree(&tree, "bug-2451");
        p.run(
            "session",
            "BUG-2451",
            &[
                "--path",
                tree.to_str().unwrap(),
                "--branch",
                "bug-2451",
                "--force-claim",
            ],
        )
        .unwrap();
        p.leased("bug-2451");
        assert_eq!(crate::list_leases(&p.fx.main)[0].worktree_path, tree);
    }

    #[test]
    fn story_4658_folders() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for kind in ["empty", "foreign", "wrong"] {
            let p = Project::new(Some(PAUSED));
            match kind {
                "empty" => fs::create_dir(p.lane()).unwrap(),
                "foreign" => {
                    git_ok(&p.fx.root, &["init", p.lane().to_str().unwrap()]);
                }
                _ => p.tree(&p.lane(), "wrong"),
            }
            let before = p.snapshot();
            let sibling = p.fx.root.join("unused");
            for pause in [PAUSED, "broken"] {
                fs::write(&p.file, pause).unwrap();
                for door in ["session", "agent", "queue"] {
                    refused(p.run(door, "BUG-2451", &[]));
                    let flag = if door == "agent" { "--cwd" } else { "--path" };
                    refused(p.run(door, "BUG-2451", &[flag, sibling.to_str().unwrap()]));
                    assert_eq!(p.snapshot(), before);
                    assert!(!sibling.exists());
                }
            }
        }
    }

    #[test]
    fn story_4658_roles() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        for door in ["session", "queue"] {
            for role in ["Implementer", "implementer"] {
                refused(p.run(door, "BUG-2451", &["--role", role]));
            }
        }
    }

    #[test]
    fn story_4658_early() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for done in [true, false] {
            let p = Project::with_done(Some(PAUSED), done);
            if done {
                p.forge("echo unavailable >&2; exit 1");
            } else {
                git_ok(&p.fx.main, &["branch", "bug-2451"]);
                p.forge("case \"$*\" in *merged*) echo unavailable >&2; exit 1;; esac");
            }
            let message = refused(p.work());
            assert!(
                message.find("paused on this computer").unwrap()
                    < message.find("unavailable").unwrap(),
                "{message}"
            );
            p.tree(&p.lane(), "bug-2451");
            let error = p.work().unwrap_err();
            assert!(!error.is::<crate::project_pause::ProjectPaused>());
            assert!(
                error.to_string().contains(if done {
                    "unavailable"
                } else {
                    "cannot establish merged change evidence"
                }),
                "{error:#}"
            );
            if done {
                p.forge(TWO);
                let error = p.work().unwrap_err();
                assert!(
                    error.to_string().contains("multiple open changes"),
                    "{error:#}"
                );
            }
        }
    }

    fn reentry_flags<'a>(door: &str, tree: &'a Path) -> Vec<&'a str> {
        let path = tree.to_str().unwrap();
        if door == "agent" {
            vec!["--bg", "--cwd", path, "--branch", "bug-2451"]
        } else {
            vec!["--path", path, "--branch", "bug-2451", "--force-claim"]
        }
    }

    fn retained(p: &mut Project, failure: &str) {
        git_ok(&p.fx.main, &["branch", "bug-2451"]);
        let reply = format!("case \"$*\" in *--head*) echo '{failure}' >&2; exit 1;; esac");
        if failure != "CliMissing" {
            return p.forge(&reply);
        }
        let root = &p.fx.root;
        p.gh = root.join("gh");
        std::os::unix::fs::symlink("/usr/bin/git", root.join("git")).unwrap();
        p._ambient.set_key("PATH", root);
        p._ambient.set_key("AIDA_TEST_FORGE_FALLBACK_DIRS", root);
        p._ambient.unset_key("AIDA_TEST_GH_BINARY");
        p.forge("case \"$*\" in *--search*) ;; *) /bin/rm \"$0\";; esac");
    }

    // trace:STORY-4658 | ai:codex
    #[test]
    fn story_4658_table_session_1() {
        table(0, 0, 2);
    }

    #[test]
    fn story_4658_table_session_2() {
        table(0, 1, 2);
    }

    #[test]
    fn story_4658_table_agent_1() {
        table(1, 0, 2);
    }

    #[test]
    fn story_4658_table_agent_2() {
        table(1, 1, 2);
    }

    #[test]
    fn story_4658_table_queue_1() {
        table(2, 0, 3);
    }

    #[test]
    fn story_4658_table_queue_2() {
        table(2, 1, 3);
    }

    #[test]
    fn story_4658_table_queue_3() {
        table(2, 2, 3);
    }

    /// Every row of one door, dealt out in turn to `parts` tests: all rows
    /// in one test come too close to the time limit of a test in CI.
    // trace:STORY-4658 | ai:claude
    fn table(index: usize, part: usize, parts: usize) {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let held =
            "all 1 candidate branch names are taken (slug `bug-2451`); pass --branch explicitly";
        let multiple = "BUG-2451 has multiple open changes: #42 on `fix-a`, #43 on `fix-b`; select a rework branch:\n  #42: aida queue work BUG-2451 --role implementer --branch fix-a --force-claim\n  #43: aida queue work BUG-2451 --role implementer --branch fix-b --force-claim";
        let errors = "cannot establish open changes for BUG-2451: CliFailed(\"unavailable\")";
        let door = ["session", "agent", "queue"][index];
        let occupied = "branch `bug-2451` is held by worktree {tree} before pickup setup. It is idle, clean, and unleased. To retire it, run `git worktree remove {tree}` then retry pickup.";
        let tree = [(0, "bug-2451"), (1, held), (1, occupied)][index];
        let failed =
            "cannot establish open change evidence for `bug-2451`: CliFailed(\"unavailable\")";
        // How often main asks for open changes (`pr list`), in door order, then
        // (exit, message or branch). Other questions do not count: the default
        // branch is asked for only without a local origin/HEAD, and a fetch by
        // git 2.48 or later writes that. trace:STORY-4658 | ai:claude
        let rows = [
            ("empty", [2, 2, 6], (0, "bug-2451"), (45, "")),
            ("one", [4, 4, 4], (0, "fix-a"), (0, "fix-a")),
            ("two", [2, 2, 2], (1, multiple), (1, multiple)),
            ("tree", [2, 3, 5], tree, tree),
            ("error", [2, 2, 2], (1, errors), (45, errors)),
            ("unavailable", [3, 3, 9], (1, held), (45, ["", "", failed][index])),
            ("network is unreachable", [0, 0, 9], (1, held), (45, "cannot establish open change evidence for `bug-2451`: Unreachable(\"network is unreachable\")")),
            ("CliMissing", [0, 0, 2], (1, held), (45, "cannot establish open change evidence for `bug-2451`: CliMissing")),
            ("chosen", [0, 0, 4], (0, "fix-a"), (0, "fix-a")),
        ];
        let rows = rows.into_iter().filter(|r| r.1[index] != 0);
        for (case, counts, running, paused) in rows.skip(part).step_by(parts) {
            for pause in [None, Some(PAUSED), Some("broken")] {
                let mut p = Project::new(pause);
                story_2768_snapshot(&p.fx.main, 0);
                let lane = p.lane();
                let flags = match case {
                    "tree" if door == "session" => reentry_flags(door, &lane),
                    "chosen" => vec!["--branch", "fix-a"],
                    _ => vec![],
                };
                match case {
                    "one" => p.forge("printf '42\\twork (BUG-2451)\\thttps://example.invalid/42\\tfix-a\\tmain\\n'"),
                    "two" | "chosen" => p.forge(TWO),
                    "error" => p.forge("echo unavailable >&2; exit 1"),
                    "tree" => p.tree(&lane, "bug-2451"),
                    "empty" => {}
                    failure => retained(&mut p, failure),
                }
                let (code, message) = if pause.is_some() { paused } else { running };
                if matches!(case, "one" | "chosen") {
                    git_ok(&p.fx.main, &["branch", "fix-a"]);
                }
                let before = (code != 0).then(|| p.snapshot());
                let result = p.run(door, "BUG-2451", &flags);
                if let Some(before) = before {
                    let error = result.unwrap_err();
                    let exit = crate::orchestrator_leases::exit_code_for_error(&error);
                    assert_eq!(exit, code, "{door} {case}: {error:#}");
                    let expected = match code {
                        45 => format!("{} {message}", pause_message(&p, pause.unwrap())).trim_end().to_owned(),
                        _ if door == "agent" => format!("failed to create session worktree for `BUG-2451` under {}: {message}. Inspect `aida session leases --all` and `git worktree list`; re-enter the recorded owning worktree with `aida agent new codex --spec BUG-2451 --cwd <owning-worktree> --no-resume`, or fix the reported git/path error before retrying.", p.fx.main.display()),
                        _ => message.replace("{tree}", lane.to_str().unwrap()),
                    };
                    assert_eq!(format!("{error:#}"), expected, "{door} {case}");
                    assert_eq!(p.snapshot(), before, "{door} {case}");
                } else {
                    result.unwrap();
                    p.leased(message);
                }
                if pause.is_none() {
                    let calls = fs::read_to_string(&p.calls).unwrap();
                    let asked = calls.lines().filter(|c| c.starts_with("pr list "));
                    assert_eq!(asked.count(), counts[index], "{door} {case}: {calls}");
                }
            }
        }
    }

    fn pause_message(_p: &Project, pause: &str) -> String {
        let file = ".aida/paused.json";
        let reason = match pause {
            PAUSED => "since yesterday by Sam".to_owned(),
            _ => format!("because {file} cannot be read (expected value at line 1 column 1)"),
        };
        format!("BUG-2451 was not started: this project is paused on this computer {reason}. Work under way goes on. The change keeps its status and its place in the queue. Other computers are not affected.")
    }

    // trace:STORY-4658 | ai:codex
    #[test]
    fn story_4658_reentry() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(None);
        let tree = p.lane();
        p.tree(&tree, "bug-2451");
        git_ok(&p.fx.main, &["branch", "other"]);
        let flags = reentry_flags("session", &tree);
        let before = p.snapshot();
        crate::session_start::BEFORE_REENTRY.set(Some(|path| {
            git_ok(path, &["checkout", "other"]);
        }));
        let error = p.run("session", "BUG-2451", &flags).unwrap_err();
        assert_eq!(crate::orchestrator_leases::exit_code_for_error(&error), 1);
        let path = tree.display();
        let expected = format!("{path} exists but is on branch `other`; retry expected `bug-2451`");
        assert_eq!(error.to_string(), expected);
        git_ok(&tree, &["checkout", "bug-2451"]);
        assert_eq!(p.snapshot(), before);
        p.run("session", "BUG-2451", &flags).unwrap();
        p.leased("bug-2451");
        assert_eq!(crate::list_leases(&p.fx.main)[0].worktree_path, tree);
    }

    #[test]
    fn story_4658_ids() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for door in ["session", "agent"] {
            let id = "BUG-02451";
            for pause in [PAUSED, "broken"] {
                let p = Project::new(Some(pause));
                let before = p.snapshot();
                assert_eq!(refused(p.run(door, id, &[])), pause_message(&p, pause));
                assert_eq!(p.snapshot(), before);
                let lane = p.lane();
                p.tree(&lane, "bug-2451");
                p.run(door, id, &reentry_flags(door, &lane)).unwrap();
                p.leased("bug-2451");
            }
            for spelling in ["BUG-2451", "bug-2451", "uuid"] {
                let p = Project::new(Some(PAUSED));
                let uuid = p.storage.load().unwrap().requirements[0].id.to_string();
                let id = if spelling == "uuid" { &uuid } else { spelling };
                refused(p.run(door, id, &[]));
                p.tree(&p.lane(), "bug-2451");
                let flag = if door == "session" { "--path" } else { "--cwd" };
                let error = p
                    .run(door, id, &[flag, p.lane().to_str().unwrap()])
                    .unwrap_err();
                if door == "session" && spelling == "uuid" {
                    assert_eq!(crate::exit_code_for_error(&error), 45, "{error:#}");
                    continue;
                }
                let expected = match spelling {
                    "uuid" => "already exists — pick a different --path",
                    _ => "all 1 candidate branch names are taken (slug `bug-2451`)",
                };
                assert!(format!("{error:#}").contains(expected), "{error:#}");
            }
        }
    }

    /// What a start answers, and how many leases there are after it. `first`
    /// is started before the pause.
    fn answer(
        door: &str,
        first: Option<&str>,
        id: &str,
        flags: &[&str],
        pause: Option<&str>,
    ) -> (Result<(), String>, usize) {
        let p = Project::new(None);
        if let Some(first) = first {
            let tree = p.fx.root.join("own");
            let own = ["--branch", "fix-a", "--path", tree.to_str().unwrap()];
            p.run("session", first, &own).unwrap();
        }
        if let Some(data) = pause {
            fs::write(&p.file, data).unwrap();
        }
        let result = p.run(door, id, flags).map_err(|e| {
            if crate::orchestrator_leases::exit_code_for_error(&e) == 45 {
                return "paused".to_owned();
            }
            let mut text = format!("{e:#}").replace(p.fx.root.to_str().unwrap(), "ROOT");
            for lease in crate::list_leases(&p.fx.main) {
                text = text.replace(&lease.id, "LEASE");
            }
            text
        });
        (result, crate::list_leases(&p.fx.main).len())
    }

    /// The start itself says which case this is: where it makes a new lane
    /// without a pause, the pause refuses; everywhere else its own answer stays.
    fn only_new_lanes_are_refused(door: &str, first: Option<&str>, id: &str) {
        let (result, leases) = answer(door, first, id, &[], None);
        let before = usize::from(first.is_some());
        for pause in [PAUSED, "broken"] {
            let expected = if leases > before {
                (Err("paused".to_owned()), before)
            } else {
                (result.clone(), leases)
            };
            let paused = answer(door, first, id, &[], Some(pause));
            assert_eq!(paused, expected, "{door} {first:?} {id} {pause}");
        }
    }

    #[test]
    fn story_4658_typed_session() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for id in ["BUG-02451", "bug-02451", "BUG-2451"] {
            only_new_lanes_are_refused("session", Some("BUG-02451"), id);
        }
        // The re-entry the first case stands for really is one.
        let again = answer("session", Some("BUG-02451"), "bug-02451", &[], Some(PAUSED));
        assert_eq!(again, (Ok(()), 1));
        only_new_lanes_are_refused("session", Some("BUG-2451"), "BUG-02451");
    }

    #[test]
    fn story_4658_typed_agent() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for id in ["BUG-02451", "bug-02451", "BUG-2451"] {
            only_new_lanes_are_refused("agent", Some("BUG-02451"), id);
        }
    }

    #[test]
    fn story_4658_typed_tree() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        let tree = crate::session_start::pickup_worktree_path(&p.fx.main, "bug-02451").unwrap();
        p.tree(&tree, "bug-02451");
        passed(p.run("session", "BUG-02451", &[]));
    }

    #[test]
    fn story_4658_no_spec_agent() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        no_spec("agent");
    }

    fn no_spec(door: &str) {
        for scope in ["feature:auth", "BUG-9999"] {
            only_new_lanes_are_refused(door, None, scope);
        }
        only_new_lanes_are_refused(door, Some("feature:auth"), "Feature:auth");
        let reviewer = ["--role", "reviewer"];
        let started = answer(door, None, "feature:auth", &reviewer, Some(PAUSED));
        assert_eq!(started, (Ok(()), 1), "{door}");
    }

    #[test]
    fn story_4658_no_spec_session() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        no_spec("session");
        // Without a role a free scope is recorded as an implementer's.
        let p = Project::new(None);
        p.run("session", "feature:auth", &[]).unwrap();
        let leases = crate::list_leases(&p.fx.main);
        assert_eq!(leases[0].role.as_deref(), Some("implementer"));
    }

    #[test]
    fn story_4658_local() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        for lease in [false, true] {
            let p = Project::new(None);
            if lease {
                super::super::orphan_reentry_tests::orphaned_worktree(&p.fx.main, "BUG-2451");
                fs::write(&p.calls, "").unwrap();
            } else {
                p.tree(&p.lane(), "bug-2451");
            }
            p.forge("echo unavailable >&2; exit 1");
            fs::write(&p.file, PAUSED).unwrap();
            let branch = lease.then_some("other");
            crate::project_pause::check_start("BUG-2451", None, (branch, None), None).unwrap();
            assert!(fs::read_to_string(&p.calls).unwrap_or_default().is_empty());
        }
    }

    #[test]
    fn story_4658_clone_binding() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let p = Project::new(Some(PAUSED));
        let clone = p.fx.root.join("aida-seat-aida-z");
        super::super::create(&p.fx.main, &clone, "feat", "origin/main").unwrap();
        drop(p._ambient);
        let _guard = AmbientGuard::hermetic(&clone, None);
        assert_eq!(crate::project_pause::for_pickup(), State::Running);
        super::super::tests::write_lease(&p.fx.main, &clone, "clone");
        assert_eq!(crate::project_pause::for_pickup(), read(&p.fx.main));
    }
}
