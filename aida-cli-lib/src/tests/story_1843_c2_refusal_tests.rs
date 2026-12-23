//! STORY-1843 C2 (C SKETCH section 6, rework F5): every CLI destructive
//! entry that meets a refused mail retirement keeps the tree, lease, claim
//! and mail, takes the recovery-ownership ending (grant revoked, lease
//! stamped ending-retained) where it ends a session, and reopens a retirement
//! it could not consume.
//!
//! The refusal used throughout is missing canonical preservation. The failure used for "the step did not happen" is
//! a held `index.lock`, which makes the reuse's `git checkout` / reset fail.
//! trace:STORY-1843 | ai:claude

use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository on `main` with one commit.
fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(dir.path().join("README.md"), "seed\n").unwrap();
    git(dir.path(), &["add", "README.md"]);
    git(dir.path(), &["commit", "-qm", "seed"]);
    // Teardown fixtures represent pushed work; the mailbox fence is the
    // refusal being exercised, not the unpushed-commit guard.
    // trace:BUG-2450 | ai:codex
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    dir
}

/// A linked worktree of `root` on a new `branch`, with an `.aida/` of its
/// own.
fn worktree(root: &Path, branch: &str) -> PathBuf {
    let wt = root.join(format!("wt-{branch}"));
    git(
        root,
        &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
    );
    std::fs::create_dir_all(wt.join(".aida")).unwrap();
    aida_core::git_ops::ensure_aida_runtime_excluded(&wt).unwrap();
    wt.canonicalize().unwrap()
}

fn mailbox(tree: &Path) -> PathBuf {
    tree.join(".aida").join("mailbox")
}

fn put_mail(tree: &Path, name: &str) {
    std::fs::create_dir_all(mailbox(tree)).unwrap();
    let id = name.trim_end_matches(".json");
    let msg = serde_json::json!({"id": id, "thread_id": id, "from": "alice",
        "to": {"kind": "agent", "agent": "bob"}, "timestamp": 1, "body": "mail"});
    std::fs::write(mailbox(tree).join(name), serde_json::to_vec(&msg).unwrap()).unwrap();
}

fn mail_in(tree: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(mailbox(tree))
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                // The creation nonce is not mail.
                // trace:BUG-b6b1278890774ef993d2ebc327862470-011 | ai:claude
                .filter(|name| name != aida_core::mailbox_lifecycle::SOURCE_ID_FILE)
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Hold the worktree's `index.lock`, so `git checkout` / `reset` fail.
fn hold_index_lock(tree: &Path) -> PathBuf {
    let git_dir = PathBuf::from(git(tree, &["rev-parse", "--absolute-git-dir"]));
    let lock = git_dir.join("index.lock");
    std::fs::write(&lock, "").unwrap();
    lock
}

/// Write a worktree lease for `wt` and return its file.
fn write_lease(root: &Path, id: &str, wt: &Path, branch: &str, extra: &str) -> PathBuf {
    let file = crate::lease_path(root, id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        format!(
            "id = \"{id}\"\nscope = \"TASK-1843\"\nslug = \"task-1843\"\nowner = \"t\"\n\
             worktree_path = {}\nbranch = \"{branch}\"\nstarted_at = \"2026-10-27T00:00:00Z\"\n\
             hostname = \"h\"\n{extra}",
            aida_core::toml_quote::toml_string(&wt.display().to_string())
        ),
    )
    .unwrap();
    file
}

fn read_lease(file: &Path) -> crate::SessionLease {
    toml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

fn assert_ending_retained(file: &Path) {
    assert!(file.exists(), "the lease is kept");
    let lease = read_lease(file);
    assert!(
        crate::leases::is_ending_retained(&lease),
        "the lease is stamped ending-retained"
    );
    assert!(lease
        .ending_retained_reason
        .as_deref()
        .is_some_and(|r| r.contains("canonical preservation")));
}

#[test]
fn a_refused_force_cleanup_keeps_the_session_and_its_grant_stays_revoked() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let _trust = crate::test_env::EnvVarGuard::set("AIDA_TRUST_PID_NAMESPACE", "1");
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "force");
    put_mail(&wt, "m.json");
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        root,
        "test-subject",
        "advisor",
        &["implementer"],
    );
    let file = write_lease(
        root,
        "0019f1843a01",
        &wt,
        "force",
        &format!("child_grant_id = \"{grant}\"\n"),
    );
    let lease = read_lease(&file);

    assert!(!crate::leases::force_cleanup_lease(root, &lease));
    assert_ending_retained(&file);
    assert!(wt.exists(), "the tree is kept");
    assert_eq!(mail_in(&wt), ["m.json"]);
    assert!(
        !crate::gate::seat_authority::revoke_by_id(&grant).unwrap(),
        "the child grant was revoked"
    );
    assert_eq!(
        read_lease(&file).child_grant_id.as_deref(),
        Some(grant.as_str()),
        "the stamp keeps every other lease key"
    );

    // A retry refuses the same way, and the grant stays revoked.
    assert!(!crate::leases::force_cleanup_lease(
        root,
        &read_lease(&file)
    ));
    assert_ending_retained(&file);
    assert!(!crate::gate::seat_authority::revoke_by_id(&grant).unwrap());
}

#[test]
fn a_refused_reap_keeps_the_session_ending_retained() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let _trust = crate::test_env::EnvVarGuard::set("AIDA_TRUST_PID_NAMESPACE", "1");
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "reaped");
    put_mail(&wt, "m.json");
    let file = write_lease(root, "0019f1843a02", &wt, "reaped", "");
    let tip = git(root, &["rev-parse", "reaped"]);

    let outcome = crate::session_reap::reap_one(root, &read_lease(&file), Some(&tip));
    assert!(
        outcome.starts_with("skipped") && outcome.contains("mail retention refused"),
        "{outcome}"
    );
    assert_ending_retained(&file);
    assert!(wt.exists());
    assert_eq!(mail_in(&wt), ["m.json"]);
    assert_eq!(
        git(root, &["rev-parse", "reaped"]),
        tip,
        "the branch is kept"
    );
}

#[test]
fn a_refused_doctor_heal_keeps_the_orphan_tree() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let _trust = crate::test_env::EnvVarGuard::set("AIDA_TRUST_PID_NAMESPACE", "1");
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "orphan");
    put_mail(&wt, "m.json");
    let finding = crate::DoctorFinding {
        category: "orphan-worktrees".into(),
        id: wt.display().to_string(),
        summary: String::new(),
        action: String::new(),
        safe_heal: true,
    };
    let healed = crate::doctor_cmd::heal_doctor_orphan_worktree(root, &finding).unwrap();
    assert_ne!(healed.status, "healed");
    assert!(wt.exists(), "the tree is kept");
    assert_eq!(mail_in(&wt), ["m.json"]);
}

#[test]
fn a_lane_reuse_keeps_a_refused_tree_and_reopens_after_a_failed_checkout() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "lane-old");
    put_mail(&wt, "m.json");

    // Refused: the tree is untouched and the lane branch was never made.
    let err =
        crate::dispatch::prepare_lane_worktree(root, &wt, "lane-new", "main", "main").unwrap_err();
    assert!(format!("{err:#}").contains("refusing to reuse"), "{err:#}");
    assert_eq!(mail_in(&wt), ["m.json"]);
    assert_eq!(git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), "lane-old");

    // Retired, then the checkout fails: the mail is copied back.
    crate::mail_retention::preserve_fixture_mail(root, &wt);
    let lock = hold_index_lock(&wt);
    let err =
        crate::dispatch::prepare_lane_worktree(root, &wt, "lane-new", "main", "main").unwrap_err();
    assert!(format!("{err:#}").contains("checkout"), "{err:#}");
    assert_eq!(
        mail_in(&wt),
        ["m.json"],
        "the failed reuse reopened the mail"
    );
    std::fs::remove_file(lock).unwrap();

    // The retry goes through and the next occupant starts with no mail.
    crate::dispatch::prepare_lane_worktree(root, &wt, "lane-new", "main", "main").unwrap();
    assert!(mail_in(&wt).is_empty());
}

/// A lane never resets a branch that holds commits kept nowhere else: `impl`
/// starts from the default branch, `take` from the pull request's own.
// trace:BUG-2990 | ai:claude
#[test]
fn a_lane_never_resets_a_branch_with_unpublished_commits() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    // Git's trace output on stderr is no reason to refuse.
    let _trace = crate::test_env::EnvVarsGuard::apply(&[("GIT_TRACE", Some("1"))]);
    for (reuse, take) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("reuse={reuse} take={take}");
        let repo = repo();
        let root = repo.path();
        let origin = tempfile::tempdir().unwrap();
        let url = origin.path().to_str().unwrap();
        git(origin.path(), &["init", "-q", "--bare"]);
        git(root, &["remote", "add", "origin", url]);
        git(root, &["push", "-q", "origin", "main", "main:lane"]);
        git(root, &["branch", "lane"]);
        let no_private_ref = || assert_eq!(git(root, &["for-each-ref", "refs/aida/"]), "");
        let work = worktree(root, "work");
        let commit = |name: &str| {
            git(&work, &["commit", "-qm", name, "--allow-empty"]);
            git(&work, &["rev-parse", "HEAD"])
        };
        let tip = commit("only here");
        git(root, &["branch", "-f", "lane", &tip]);
        let wt = if reuse {
            let wt = worktree(root, "lane-old");
            put_mail(&wt, "m.json");
            crate::mail_retention::preserve_fixture_mail(root, &wt);
            wt
        } else {
            root.join("wt-lane")
        };
        let start = if take { "origin/lane" } else { "origin/main" };
        if take {
            git(root, &["fetch", "-q", "origin"]);
        }
        let prepare = || crate::dispatch::prepare_lane_worktree(root, &wt, "lane", "main", start);

        let err = format!("{:#}", prepare().unwrap_err());
        assert!(err.contains("`lane`: 1 commit(s)"), "{case}: {err}");
        assert_eq!(git(root, &["rev-parse", "lane"]), tip, "{case}");
        if reuse {
            assert_eq!(git(&wt, &["branch", "--show-current"]), "lane-old");
            assert_eq!(mail_in(&wt), ["m.json"], "{case}");
        } else {
            assert!(!wt.exists(), "{case}");
        }

        no_private_ref();
        // Origin's copy that cannot be fetched is a refusal too, and nothing moves.
        // trace:BUG-2990 | ai:claude
        // A valid ref below the private ref's name makes only that fetch fail.
        let blocker = "refs/aida/lane-fetch/lane/held";
        git(root, &["update-ref", blocker, &tip]);
        let err = format!("{:#}", prepare().unwrap_err());
        assert!(err.contains("could not be fetched"), "{case}: {err}");
        assert_eq!(git(root, &["rev-parse", "lane"]), tip, "{case}");
        git(root, &["update-ref", "-d", blocker]);

        // Pushed work is no obstacle.
        git(root, &["push", "-q", "origin", "lane"]);
        prepare().unwrap();
        no_private_ref();
        assert_eq!(
            git(&wt, &["rev-parse", "lane"]),
            git(root, &["rev-parse", start])
        );
        // A new lane (beside a non-UTF-8 ref under its name) and a lane at the start go ahead.
        prepare().unwrap();
        let odd = root.join(".git/refs/remotes/origin/new");
        std::fs::create_dir_all(&odd).unwrap();
        let name = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff");
        std::fs::write(odd.join(name), format!("{tip}\n")).unwrap();
        let fresh = root.join("wt-fresh");
        crate::dispatch::prepare_lane_worktree(root, &fresh, "new", "main", start).unwrap();
    }
}

#[test]
fn a_failed_comparison_names_the_exit_status() {
    use std::os::unix::process::ExitStatusExt;
    let out = std::process::Output {
        status: std::process::ExitStatus::from_raw(1 << 8),
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    let err = crate::dispatch::git_answer("rev-list", out).unwrap_err();
    assert_eq!(format!("{err:#}"), "git rev-list failed (exit status: 1)");
}

#[test]
fn an_integrator_reuse_keeps_a_refused_tree_and_reopens_after_a_failed_reset() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let tree = aida_core::worktree_pool::acquire(
        root,
        &aida_core::worktree_pool::AcquireOptions {
            lease_holder: Some(crate::integrate_checkout::INTEGRATOR_LEASE_SCOPE.to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::create_dir_all(tree.join(".aida")).unwrap();
    put_mail(&tree, "m.json");

    let err = crate::integrate_checkout::ensure_integrator_checkout(root).unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to reuse the integrator worktree"),
        "{err:#}"
    );
    assert_eq!(mail_in(&tree), ["m.json"]);

    crate::mail_retention::preserve_fixture_mail(root, &tree);
    let lock = hold_index_lock(&tree);
    assert!(crate::integrate_checkout::ensure_integrator_checkout(root).is_err());
    assert_eq!(
        mail_in(&tree),
        ["m.json"],
        "the failed reset reopened the mail"
    );
    std::fs::remove_file(lock).unwrap();

    assert_eq!(
        crate::integrate_checkout::ensure_integrator_checkout(root).unwrap(),
        tree
    );
    assert!(mail_in(&tree).is_empty());
}

#[test]
fn a_refused_retirement_revokes_the_grant_and_a_second_stamp_keeps_it_revoked() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    // The s6 fixture for session end's ending, at the seam session end
    // calls: the lease and its keys stay, the grant is revoked and stays so.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        root,
        "test-subject",
        "advisor",
        &["implementer"],
    );
    let file = write_lease(
        root,
        "0019f1843a03",
        Path::new("/w"),
        "b",
        &format!("child_grant_id = \"{grant}\"\nunmodelled = \"kept\"\n"),
    );
    let refusal = aida_core::mailbox_lifecycle::guard::RetentionRefusal {
        checkout: "/w".into(),
        reason: "canonical preservation not verified".into(),
        needs_activation: false,
        transient_admission: false,
        retained_dir: None,
    };
    crate::mail_retention::keep_ending_retained(&file, &refusal);
    crate::mail_retention::keep_ending_retained(&file, &refusal);
    assert_ending_retained(&file);
    let table: toml::Table = std::fs::read_to_string(&file).unwrap().parse().unwrap();
    assert_eq!(table["unmodelled"].as_str(), Some("kept"));
    assert!(!crate::gate::seat_authority::revoke_by_id(&grant).unwrap());
}

/// The ending-retained stamp a refusal after the commit leaves: kept, and
/// naming the late write rather than a missing activation.
fn assert_late_retained(file: &Path) {
    assert!(file.exists(), "the lease is kept");
    let lease = read_lease(file);
    assert!(
        crate::leases::is_ending_retained(&lease),
        "the lease is stamped ending-retained"
    );
    assert!(lease
        .ending_retained_reason
        .as_deref()
        .is_some_and(|r| !r.is_empty()));
}

/// Land `name` in `tree`'s mailbox right before the next guarded removal:
/// a writer that took no permit, after the retirement committed.
fn late_mail_before_removal(tree: &Path, name: &'static str) {
    let tree = tree.to_path_buf();
    crate::mail_retention::on_before_guarded_removal(move || put_mail(&tree, name));
}

#[test]
fn r3_f1_late_mail_before_a_force_cleanup_removal_keeps_the_lease_and_manifest() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let _trust = crate::test_env::EnvVarGuard::set("AIDA_TRUST_PID_NAMESPACE", "1");
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "late-cleanup");
    let id = "0019f1843a04";
    let file = write_lease(root, id, &wt, "late-cleanup", "");
    let manifest = crate::session_manifest::manifest_path(root, id);
    std::fs::write(&manifest, "kept\n").unwrap();
    late_mail_before_removal(&wt, "late.json");

    assert!(!crate::leases::force_cleanup_lease(
        root,
        &read_lease(&file)
    ));
    assert_late_retained(&file);
    assert!(manifest.exists(), "the manifest is kept");
    assert!(wt.exists(), "the tree is kept");
    assert_eq!(mail_in(&wt), ["late.json"], "the late mail is kept");
    // The runtime links the cleanup stripped are put back.
    assert!(wt.join(".aida").join("sessions").is_symlink());
}

#[test]
fn r3_f1_late_mail_before_a_session_end_removal_keeps_the_session() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "late-end");
    let id = "0019f1843a05";
    let file = write_lease(root, id, &wt, "late-end", "");
    let manifest = crate::session_manifest::manifest_path(root, id);
    std::fs::write(&manifest, "kept\n").unwrap();
    // One guard for the ambient and the trust pin: the env lock is not
    // reentrant.
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[("AIDA_TRUST_PID_NAMESPACE", Some("1"))],
    );
    late_mail_before_removal(&wt, "late.json");

    let refused = end_removing(id, true).unwrap_err();
    let text = format!("{refused:#}");
    assert!(text.contains("NOT ended"), "{text}");
    // R3-F2: the refusal never suggests an unfenced raw removal.
    assert!(!text.contains("--force"), "{text}");
    assert_late_retained(&file);
    assert!(manifest.exists(), "the manifest is kept");
    assert!(wt.exists(), "the tree is kept");
    assert_eq!(mail_in(&wt), ["late.json"], "the late mail is kept");
}

#[test]
fn r4_f3_a_locked_rebase_worktree_is_removed_through_the_guard() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    // An empty mailbox and a locked worktree: main removed it, so the guarded
    // removal does too (unlocked under the fence), never `remove_dir_all`.
    let wt = worktree(root, "rebase-locked");
    std::fs::create_dir_all(mailbox(&wt)).unwrap();
    git(root, &["worktree", "lock", wt.to_str().unwrap()]);
    crate::pr_cmd::remove_rebase_worktree(root, &wt).unwrap();
    assert!(!wt.exists(), "the locked leftover is removed");

    // A refusal keeps a tree, with its mail.
    let wt = worktree(root, "rebase-mail");
    put_mail(&wt, "m.json");
    let refused = crate::pr_cmd::remove_rebase_worktree(root, &wt).unwrap_err();
    assert!(crate::mail_retention::retention_refusal(&refused).is_some());
    assert!(wt.exists());
    assert_eq!(mail_in(&wt), ["m.json"]);
}

/// R4-F3: a leftover directory Git no longer knows (an interrupted run, a
/// prune) never blocks later rebases. With no mail source it is removed; one
/// with a `.aida/` cannot be fenced, so it is kept with its mail, and the run
/// steps around it to a fresh path.
#[test]
fn r4_f3_a_leftover_directory_git_no_longer_knows_never_blocks_the_next_rebase() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let wt = crate::pr_rebase::temp_worktree_path(root, 77);
    std::fs::create_dir_all(wt.join("src")).unwrap();
    std::fs::write(wt.join("src").join("half.rs"), "x").unwrap();
    assert_eq!(crate::pr_cmd::rebase_worktree_for_run(root, 77), wt);
    assert!(!wt.exists(), "the mail-less leftover is removed");

    put_mail(&wt, "m.json");
    let refused = crate::pr_cmd::remove_rebase_worktree(root, &wt).unwrap_err();
    assert!(crate::mail_retention::retention_refusal(&refused).is_some());
    let fresh = crate::pr_cmd::rebase_worktree_for_run(root, 77);
    assert_ne!(fresh, wt, "the run steps around the kept leftover");
    assert!(!fresh.exists());
    assert_eq!(mail_in(&wt), ["m.json"], "the kept leftover keeps its mail");

    // The recovery it prints works: with its `.aida/` moved out, the next run
    // removes it.
    let moved = root.join("moved-aida");
    std::fs::rename(wt.join(".aida"), &moved).unwrap();
    assert_eq!(crate::pr_cmd::rebase_worktree_for_run(root, 77), wt);
    assert!(!wt.exists());
    assert!(crate::pr_cmd::REBASE_LEFTOVER_RECOVERY.contains(".aida/"));
}

/// A pool tree leased to a session, as `aida session end --return` finds it.
fn pooled_session(root: &Path, id: &str) -> (PathBuf, PathBuf) {
    let tree = aida_core::worktree_pool::acquire(
        root,
        &aida_core::worktree_pool::AcquireOptions {
            lease_holder: Some(id.to_string()),
            ..Default::default()
        },
    )
    .unwrap()
    .canonicalize()
    .unwrap();
    std::fs::create_dir_all(tree.join(".aida")).unwrap();
    let file = write_lease(root, id, &tree, "HEAD", "");
    (tree, file)
}

fn end_returning(id: &str) -> anyhow::Result<()> {
    crate::session_end::session_end(
        Some(id),
        None,
        None,
        true,
        true,
        false,
        false,
        false,
        true,
        true,
        false,
        false,
    )
}

fn pool_entry_leased(root: &Path, tree: &Path) -> bool {
    aida_core::worktree_pool::read_state(root)
        .unwrap()
        .entries
        .iter()
        .any(|e| e.path.canonicalize().ok().as_deref() == Some(tree) && e.leased)
}

/// R4-F1: the default session end of a pooled tree (TASK-985 return). Mail
/// that lands after the retirement committed is caught before the salvage
/// and reset, and the session does not end: the lease, manifest and pool
/// lease stay, the tree is not reset, and no punt record is written (R4-F2).
#[test]
fn r4_f1_late_mail_before_a_session_end_pool_return_keeps_the_session() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let id = "0019f1843a06";
    let (tree, file) = pooled_session(root, id);
    let manifest = crate::session_manifest::manifest_path(root, id);
    std::fs::write(&manifest, "kept\n").unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[("AIDA_TRUST_PID_NAMESPACE", Some("1"))],
    );
    late_mail_before_removal(&tree, "late.json");

    let text = format!("{:#}", end_returning(id).unwrap_err());
    assert!(text.contains("NOT ended"), "{text}");
    assert_late_retained(&file);
    assert!(manifest.exists(), "the manifest is kept");
    assert_eq!(mail_in(&tree), ["late.json"], "the late mail is kept");
    assert!(
        pool_entry_leased(root, &tree),
        "the pool entry stays leased"
    );
    assert!(
        !root.join(".aida").join("punts.jsonl").exists()
            && !root.join(".aida").join("salvage").exists(),
        "a kept session records no ending and salvages nothing"
    );
}

/// R4-F1 (advisor round 5): a pool return that fails for another reason (a
/// held `index.lock` fails the reset) also keeps the lease, claim and
/// manifest, since its mail was reopened into the tree.
#[test]
fn r4_f1_a_failed_pool_reset_at_session_end_keeps_the_session() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let id = "0019f1843a07";
    let (tree, file) = pooled_session(root, id);
    put_mail(&tree, "m.json");
    crate::mail_retention::preserve_fixture_mail(root, &tree);
    let manifest = crate::session_manifest::manifest_path(root, id);
    std::fs::write(&manifest, "kept\n").unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[("AIDA_TRUST_PID_NAMESPACE", Some("1"))],
    );
    let lock = hold_index_lock(&tree);

    let text = format!("{:#}", end_returning(id).unwrap_err());
    assert!(text.contains("NOT ended"), "{text}");
    assert!(text.contains("aida session end"), "{text}");
    assert!(!text.contains("worktree dismiss"), "{text}");
    assert_late_retained(&file);
    assert!(manifest.exists());
    assert_eq!(
        mail_in(&tree),
        ["m.json"],
        "the failed reset reopened the mail"
    );
    assert!(pool_entry_leased(root, &tree));
    std::fs::remove_file(lock).unwrap();
}

/// R5-F3: mail that lands during a reuse's reset (after the quiet check)
/// fails `complete_reuse` with a [`RetentionRefusal`] that `settle` keeps
/// typed, so session end and pool return read it as a late refusal and keep
/// the session, never as an ordinary failed step.
///
/// [`RetentionRefusal`]: aida_core::mailbox_lifecycle::guard::RetentionRefusal
#[test]
fn r5_f3_a_late_reuse_failure_stays_a_typed_retention_refusal() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    use aida_core::mailbox_lifecycle::guard;
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "reuse");
    put_mail(&wt, "m.json");
    crate::mail_retention::preserve_fixture_mail(root, &wt);
    let retirement = guard::retire_checkout(&wt, "test")
        .unwrap()
        .expect("retired");
    // The reset ran; a writer that took no permit landed mail meanwhile.
    let err = guard::settle(
        {
            put_mail(&wt, "late.json");
            Ok(())
        },
        Some(retirement),
        guard::Retirement::complete_reuse,
    )
    .unwrap_err();
    let refusal = crate::mail_retention::retention_refusal(&err)
        .unwrap_or_else(|| panic!("a typed retention refusal: {err:#}"));
    assert_eq!(refusal.checkout, wt);
    assert!(refusal.reason.contains("not empty"), "{refusal}");
    assert_eq!(
        mail_in(&wt),
        ["late.json", "m.json"],
        "the mail was put back"
    );
}

#[test]
fn r3_f4_the_report_says_an_activation_was_recorded_by_another_build() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    use aida_core::mailbox_lifecycle::activation::ActivationReport;
    let report = |recorded, other: Option<&str>| ActivationReport {
        dry_run: true,
        recorded,
        recorded_by_other_build: other.map(str::to_string),
        this_build: Some("0.16.0+abc1234".into()),
        hosts: Vec::new(),
        scan_incomplete: None,
        would_record: true,
        leftovers: Default::default(),
    };
    let other =
        crate::mailbox_cmd::retention_record_lines(&report(false, Some("0.16.0+0ld"))).join("\n");
    assert!(
        other.contains("by a different build: 0.16.0+0ld") && other.contains("0.16.0+abc1234"),
        "{other}"
    );
    assert!(
        other.contains("re-run `aida mailbox retention activate`"),
        "{other}"
    );
    assert_eq!(
        crate::mailbox_cmd::retention_record_lines(&report(false, None)),
        ["recorded activation: no"]
    );
    assert!(crate::mailbox_cmd::retention_record_lines(&report(true, None))[0].contains("yes"));
}

/// The retention dry run and `aida agent gc` render mailbox leftovers.
// trace:TASK-b6b1278890774ef993d2ebc327862470-059 | ai:claude
#[cfg(unix)]
#[test]
fn leftovers_render_in_the_retention_report_and_agent_gc() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    use aida_core::mailbox_lifecycle::leftovers::Leftovers;
    let leftovers = Leftovers {
        stranded_tombs: vec!["/w/.aida/.mailbox-tomb-a".into()],
        reapable: vec![
            "/w/.aida/.mailbox-tomb-b".into(),
            "/w/.aida/.mailbox.creating.c".into(),
        ],
        ..Default::default()
    };
    let report = crate::mailbox_cmd::retention_leftover_lines(&leftovers);
    assert_eq!(report.len(), 2, "{report:?}");
    assert!(
        report[0].starts_with("stranded mail: /w/.aida/.mailbox-tomb-a holds entries"),
        "{report:?}"
    );
    assert!(report[1].starts_with("2 leftover(s)"), "{report:?}");
    assert!(crate::mailbox_cmd::retention_leftover_lines(&Leftovers::default()).is_empty());

    let gc = crate::agent_registry_root::gc_leftover_lines(&leftovers, true);
    assert_eq!(
        gc[..2],
        [
            "Mailbox leftover: would remove /w/.aida/.mailbox-tomb-b (owner dead)",
            "Mailbox leftover: would remove /w/.aida/.mailbox.creating.c (owner dead)",
        ]
    );
    assert!(
        gc[2].starts_with("Mailbox tomb kept: /w/.aida/.mailbox-tomb-a"),
        "{gc:?}"
    );
    // trace:TASK-b6b1278890774ef993d2ebc327862470-075 | ai:claude
    let torn = Leftovers {
        corrupt: vec!["/a/nonce-era/.x.drop.1".into()],
        ..Default::default()
    };
    let lines = crate::mailbox_cmd::retention_leftover_lines(&torn);
    assert!(
        lines[0].starts_with("damaged era-marker aside: /a/nonce-era/.x.drop.1"),
        "{lines:?}"
    );
    let gc_torn = crate::agent_registry_root::gc_leftover_lines(&torn, false);
    assert!(
        gc_torn[0].starts_with("Mailbox era-marker aside kept: /a/nonce-era/.x.drop.1"),
        "{gc_torn:?}"
    );
    let reaped = crate::agent_registry_root::gc_leftover_lines(&leftovers, false);
    assert_eq!(
        reaped[0],
        "Mailbox leftover: removed /w/.aida/.mailbox-tomb-b (owner dead)"
    );
}

/// The retention dry run names leftovers its owner scope held as kept, never
/// as something `aida agent gc` would remove.
// trace:TASK-3918 | ai:claude
#[cfg(unix)]
#[test]
fn task3918_retention_report_keeps_held_leftovers_out_of_the_reapable_count() {
    use aida_core::mailbox_lifecycle::leftovers::{HeldLeftover, Leftovers, OwnerLiveness};
    let held = Leftovers {
        held: vec![
            HeldLeftover {
                path: "/w/.aida/.mailbox-tomb-a".into(),
                owner: OwnerLiveness::Live,
            },
            HeldLeftover {
                path: "/w/.aida/.mailbox.creating.b".into(),
                owner: OwnerLiveness::Unknown,
            },
        ],
        ..Default::default()
    };
    let lines = crate::mailbox_cmd::retention_leftover_lines(&held);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("2 leftover(s) kept: their owner is live"),
        "{lines:?}"
    );
}

/// `aida agent gc` judges each leftover's owner: a live or dormant lease, or a
/// live process inside the checkout, keeps it; an unjudgeable lease, an
/// unattributed leftover or an incomplete view is unknown and kept; only an
/// owner with nothing holding it is dead. Each kept line names its verdict.
// trace:BUG-2770 trace:BUG-2770.AC1 trace:BUG-2770.AC3 trace:BUG-2770.AC4 | ai:claude
#[cfg(unix)]
#[test]
fn agent_gc_judges_leftover_owners_fail_safe() {
    use crate::agent_registry_root::{gc_leftover_lines, LeftoverOwners};
    use aida_core::liveness::LeaseState;
    use aida_core::mailbox_lifecycle::leftovers::{HeldLeftover, Leftovers, Owner, OwnerLiveness};
    let owners = LeftoverOwners {
        leases: vec![
            ("/w/live".into(), LeaseState::Live),
            ("/w/dormant".into(), LeaseState::Dormant),
            ("/w/foreign".into(), LeaseState::Unknown),
            ("/w/stale".into(), LeaseState::Stale),
        ],
        session_cwds: vec!["/w/busy/sub".into()],
        complete: true,
    };
    let checkout = |p: &str| Owner::Checkout(p.into());
    assert_eq!(owners.judge(&checkout("/w/live")), OwnerLiveness::Live);
    assert_eq!(owners.judge(&checkout("/w/dormant")), OwnerLiveness::Live);
    assert_eq!(owners.judge(&checkout("/w/busy")), OwnerLiveness::Live);
    assert_eq!(
        owners.judge(&Owner::Worktree("live".into())),
        OwnerLiveness::Live
    );
    assert_eq!(
        owners.judge(&checkout("/w/foreign")),
        OwnerLiveness::Unknown
    );
    assert_eq!(owners.judge(&Owner::Unattributed), OwnerLiveness::Unknown);
    assert_eq!(owners.judge(&checkout("/w/stale")), OwnerLiveness::Dead);
    assert_eq!(
        owners.judge(&Owner::Worktree("gone".into())),
        OwnerLiveness::Dead
    );
    let blind = LeftoverOwners {
        complete: false,
        ..owners
    };
    assert_eq!(blind.judge(&checkout("/w/stale")), OwnerLiveness::Unknown);
    assert_eq!(blind.judge(&checkout("/w/live")), OwnerLiveness::Live);

    let report = Leftovers {
        held: vec![
            HeldLeftover {
                path: "/w/live/.aida/.mailbox-tomb-a".into(),
                owner: OwnerLiveness::Live,
            },
            HeldLeftover {
                path: "/a/nonce-era/x".into(),
                owner: OwnerLiveness::Unknown,
            },
        ],
        ..Default::default()
    };
    let lines = gc_leftover_lines(&report, true);
    assert!(
        lines[0].contains("kept: /w/live/.aida/.mailbox-tomb-a (owner live"),
        "{lines:?}"
    );
    assert!(
        lines[1].contains("kept: /a/nonce-era/x (owner unknown"),
        "{lines:?}"
    );
}

/// A pruned worktree's admin name is held by any checkout whose basename git
/// could have suffixed into it, and by nothing else.
// trace:TASK-3574 | ai:claude
#[cfg(unix)]
#[test]
fn agent_gc_matches_a_collision_suffixed_leftover_owner() {
    use crate::agent_registry_root::LeftoverOwners;
    use aida_core::liveness::LeaseState;
    use aida_core::mailbox_lifecycle::leftovers::{Owner, OwnerLiveness};
    let judge = |lease: Option<(&str, LeaseState)>, cwd: Option<&str>, admin: &str| {
        LeftoverOwners {
            leases: lease.into_iter().map(|(p, s)| (p.into(), s)).collect(),
            session_cwds: cwd.into_iter().map(PathBuf::from).collect(),
            complete: true,
        }
        .judge(&Owner::Worktree(admin.into()))
    };
    let live = |path, admin| judge(Some((path, LeaseState::Live)), None, admin);
    for admin in ["lane", "lane1", "lane12"] {
        assert_eq!(live("/w/lane", admin), OwnerLiveness::Live, "{admin}");
    }
    for admin in ["lane2x", "1lane", "lane-1", "lan"] {
        assert_eq!(live("/w/lane", admin), OwnerLiveness::Dead, "{admin}");
    }
    assert_eq!(live("/w/other", "lane1"), OwnerLiveness::Dead);
    assert_eq!(live("/", "1"), OwnerLiveness::Dead);
    let nested = judge(None, Some("/w/lane/sub"), "lane1");
    assert_eq!(nested, OwnerLiveness::Live);
    let leased = |state| judge(Some(("/w/lane", state)), None, "lane1");
    assert_eq!(leased(LeaseState::Dormant), OwnerLiveness::Live);
    assert_eq!(leased(LeaseState::Unknown), OwnerLiveness::Unknown);
}

/// A reaping scan keeps the era marker of pruned `lane1` while `lane` is
/// held, and still removes an unheld worktree's marker.
// trace:TASK-3574 | ai:claude
#[cfg(unix)]
#[test]
fn agent_gc_reap_keeps_a_collision_suffixed_leftover_marker() {
    use crate::agent_registry_root::LeftoverOwners;
    use aida_core::mailbox_lifecycle::leftovers::{scan_scoped, OwnerLiveness, Scope};
    use std::os::unix::fs::PermissionsExt;
    let repo = repo();
    let root = repo.path().canonicalize().unwrap();
    let owners = LeftoverOwners {
        leases: vec![("/w/lane".into(), aida_core::liveness::LeaseState::Live)],
        session_cwds: vec![],
        complete: true,
    };
    let judge = |owner: &_| owners.judge(owner);
    let scope = Scope {
        min_age: None,
        owner: &judge,
    };
    // The first scan creates the anchor.
    scan_scoped(&root, false, &scope);
    let era = root.join(".git/aida/mail-lifecycle/nonce-era");
    std::fs::create_dir_all(&era).unwrap();
    let marker = |admin: &str| {
        let path = era.join(admin);
        let admin_dir = root.join(".git/worktrees").join(admin);
        let record =
            serde_json::json!({"admin": admin, "admin_dir": admin_dir, "dev": 1, "ino": 2});
        std::fs::write(&path, record.to_string()).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
        path
    };
    let (kept, gone) = (marker("lane1"), marker("gone1"));
    let report = scan_scoped(&root, true, &scope);
    assert_eq!(report.reapable, [gone.clone()], "{report:?}");
    assert_eq!(report.held.len(), 1, "{report:?}");
    assert_eq!(report.held[0].path, kept);
    assert_eq!(report.held[0].owner, OwnerLiveness::Live);
    assert!(kept.is_file() && !gone.exists());
}

fn end_removing(id: &str, force: bool) -> anyhow::Result<()> {
    crate::session_end::session_end(
        Some(id),
        None,
        None,
        true,
        force,
        false,
        false,
        false,
        true,
        false,
        true,
        false,
    )
}

#[test]
fn bug_2760_session_end_keeps_late_work() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let trust = &[("AIDA_TRUST_PID_NAMESPACE", Some("1"))];
    let rows = ["untracked", "changed", "staged", "config-no"];
    for (mail, row) in [false, true]
        .into_iter()
        .flat_map(|mail| rows.map(|row| (mail, row)))
    {
        let repo = repo();
        let root = repo.path();
        let wt = worktree(root, row);
        let id = "0019f2760001";
        let lease = write_lease(root, id, &wt, row, "");
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(root, None, trust);
        let claim = crate::coordination::claim_path(&root.join(".aida-store"), "TASK-1843");
        std::fs::create_dir_all(claim.parent().unwrap()).unwrap();
        let bytes = b"scope = \"TASK-1843\"\nlease_id = \"0019f2760001\"\n";
        std::fs::write(&claim, bytes).unwrap();
        crate::worktree_gc::link_worktree_runtime_state(root, &wt).unwrap();
        if mail {
            put_mail(&wt, "kept.json");
            crate::mail_retention::preserve_fixture_mail(root, &wt);
        }
        if row == "config-no" {
            git(root, &["config", "status.showUntrackedFiles", "no"]);
        }
        let name = match row {
            "changed" => "README.md",
            _ => "late",
        };
        let path = wt.join(name);
        let tree = wt.clone();
        let late = path.clone();
        crate::mail_retention::on_before_guarded_removal(move || {
            std::fs::write(late, "late work\n").unwrap();
            if row == "staged" {
                git(&tree, &["add", "late"]);
            }
        });
        let err = end_removing(id, false).expect_err(row).to_string();
        assert!(err.contains("--force"), "{err}");
        assert_late_retained(&lease);
        assert_eq!(std::fs::read(&claim).unwrap(), bytes);
        assert!(wt.join(".aida/sessions").is_symlink());
        assert!(wt.join(".aida-store").is_symlink());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "late work\n");
        if mail {
            assert_eq!(mail_in(&wt), ["kept.json"]);
        } else {
            git(&wt, &["reset", "--hard", "HEAD"]);
            git(&wt, &["clean", "-f", "--", "late"]);
        }
        end_removing(id, mail).unwrap();
        assert!(!wt.exists() && !lease.exists());
    }
}

#[test]
fn bug_2760_session_end_removal_controls_and_pushed_index() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    for row in ["clean", "ignored", "gone", "pushed", "untracked", "staged"] {
        let repo = repo();
        let root = repo.path();
        let wt = worktree(root, "pushed");
        let id = "0019f2760002";
        let lease = write_lease(root, id, &wt, "pushed", "");
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        if row == "ignored" {
            std::fs::write(root.join(".git/info/exclude"), "build\n").unwrap();
            aida_core::git_ops::ensure_aida_runtime_excluded(&wt).unwrap();
            std::fs::write(wt.join("build"), "ignored\n").unwrap();
        } else if row == "gone" {
            std::fs::remove_dir_all(&wt).unwrap();
        } else if row != "clean" {
            std::fs::write(wt.join("already-pushed"), "pushed\n").unwrap();
            git(&wt, &["add", "already-pushed"]);
            let tree = git(&wt, &["write-tree"]);
            let commit = git(&wt, &["commit-tree", &tree, "-p", "HEAD", "-m", "pushed"]);
            git(root, &["update-ref", "refs/remotes/origin/pushed", &commit]);
        }
        if matches!(row, "untracked" | "staged") {
            let tree = wt.clone();
            crate::mail_retention::on_before_guarded_removal(move || {
                std::fs::write(tree.join("late"), "new work").unwrap();
                if row == "staged" {
                    git(&tree, &["add", "late"]);
                }
            });
            let err = end_removing(id, false).expect_err(row).to_string();
            assert!(err.contains("--force"), "{err}");
            assert_late_retained(&lease);
            assert_eq!(std::fs::read(wt.join("late")).unwrap(), b"new work");
        } else {
            end_removing(id, false).unwrap();
            assert!(!wt.exists() && !lease.exists());
        }
    }
}

#[test]
fn bug_2760_session_end_reports_untracked_work_with_status_config_no() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let project = repo();
    let root = project.path();
    let wt = repo();
    let id = "0019f2760004";
    let lease = write_lease(root, id, wt.path(), "main", "");
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
    git(wt.path(), &["config", "status.showUntrackedFiles", "no"]);
    let untracked = wt.path().join("preexisting-untracked");
    std::fs::write(&untracked, "keep\n").unwrap();
    let err = end_removing(id, false).unwrap_err().to_string();
    assert!(
        err.contains("has uncommitted changes") && err.contains("preexisting-untracked"),
        "{err}"
    );
    assert!(lease.is_file() && untracked.is_file());
}

#[test]
fn bug_2760_escalated_cleanup_saves_work_or_keeps_the_tree() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    use std::os::unix::fs::PermissionsExt as _;
    let rows = ["unreadable", "blocked", "held", "saved"];
    for (prune, row) in [false, true]
        .into_iter()
        .flat_map(|prune| rows.map(|row| (prune, row)))
    {
        let repo = repo();
        let root = repo.path();
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(
            root,
            None,
            &[("AIDA_TRUST_PID_NAMESPACE", Some("1"))],
        );
        let wt = worktree(root, "escalated");
        let extra = "escalated_to_human = \"2026-10-27T00:00:00Z\"\n";
        let lease = write_lease(root, "0019f2760003", &wt, "escalated", extra);
        let new = wt.join("new");
        std::fs::write(wt.join("README.md"), "tracked change\n").unwrap();
        std::fs::write(&new, "untracked content\n").unwrap();
        let salvage = root.join(".aida/salvage");
        let no_patch =
            || !salvage.exists() || std::fs::read_dir(&salvage).unwrap().next().is_none();
        let cleanup = || {
            if prune {
                crate::session_misc::session_prune_escalations(false, true).unwrap();
            } else {
                crate::leases::cleanup_escalated_leases_for_spec(root, "TASK-1843");
            }
        };
        if row == "blocked" {
            std::fs::write(&salvage, "blocks patch creation").unwrap();
            cleanup();
            assert!(wt.is_dir() && lease.is_file());
            continue;
        }
        if row == "unreadable" {
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&new).is_ok() {
                continue;
            }
            cleanup();
            assert!(
                lease.is_file() && wt.is_dir(),
                "unreadable work was removed"
            );
            assert!(wt.join("README.md").is_file() && new.is_file() && no_patch());
            continue;
        }
        if row == "held" {
            let mut child = std::process::Command::new("sleep")
                .arg("60")
                .current_dir(&wt)
                .spawn()
                .unwrap();
            cleanup();
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(no_patch(), "salvage wrote a patch while the tree was held");
            assert!(wt.is_dir() && lease.is_file());
        }
        cleanup();
        assert!(!wt.exists() && !lease.exists());
        let mut patches = std::fs::read_dir(salvage).unwrap();
        let patch = patches.next().unwrap().unwrap().path();
        assert_eq!(patch.metadata().unwrap().permissions().mode() & 0o077, 0);
        let diff = std::fs::read_to_string(patch).unwrap();
        assert!(diff.contains("+tracked change") && diff.contains("+untracked content"));
    }
}

// trace:BUG-2749 | ai:codex
#[test]
fn bug_2749_session_end_retains_missing_checkout_with_staged_work() {
    let repo = repo();
    let root = repo.path();
    let wt = worktree(root, "staged-end");
    let id = "0019f1843a05";
    let lease = write_lease(root, id, &wt, "staged-end", "");
    std::fs::write(wt.join("only"), "staged").unwrap();
    git(&wt, &["add", "only"]);
    let index = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])).join("index");
    let staged = std::fs::read(&index).unwrap();
    std::fs::remove_dir_all(wt).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[("AIDA_TRUST_PID_NAMESPACE", Some("1"))],
    );
    let err = end_removing(id, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("retained worktree registration"),
        "{err:#}"
    );
    assert!(lease.exists());
    assert_eq!(std::fs::read(index).unwrap(), staged);
}

// BUG-2990 s1b: the fetch never writes through a symbolic tracking ref.
// trace:BUG-2990 | ai:claude
#[test]
fn a_symbolic_tracking_ref_is_not_followed() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let (repo, origin) = (repo(), tempfile::tempdir().unwrap());
    let root = repo.path();
    git(origin.path(), &["init", "-q", "--bare"]);
    git(
        root,
        &["remote", "add", "origin", origin.path().to_str().unwrap()],
    );
    git(root, &["push", "-q", "origin", "main", "main:lane"]);
    git(root, &["config", "--unset-all", "remote.origin.fetch"]);
    let work = worktree(root, "work");
    git(&work, &["commit", "-qm", "local", "--allow-empty"]);
    let tip = git(&work, &["rev-parse", "HEAD"]);
    git(root, &["branch", "lane", &tip]);
    git(root, &["update-ref", "-d", "refs/remotes/origin/lane"]);
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/lane",
            "refs/heads/lane",
        ],
    );
    let err = crate::dispatch::prepare_lane_worktree(
        root,
        &root.join("fresh"),
        "lane",
        "main",
        "origin/main",
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("`lane`: 1 commit(s)"),
        "{err:#}"
    );
    assert_eq!(git(root, &["rev-parse", "lane"]), tip);
    assert_eq!(
        git(root, &["symbolic-ref", "refs/remotes/origin/lane"]),
        "refs/heads/lane"
    );
}

// BUG-2990 s1b: a tag named like the start cannot shadow it.
// trace:BUG-2990 | ai:claude
#[test]
fn a_tag_cannot_shadow_the_start() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let seed = git(root, &["rev-parse", "HEAD"]);
    git(root, &["commit", "-qm", "other", "--allow-empty"]);
    git(root, &["tag", "origin/main", "HEAD"]);
    let fresh = root.join("wt-shadow");
    crate::dispatch::prepare_lane_worktree(root, &fresh, "lane", "main", "origin/main").unwrap();
    assert_eq!(git(&fresh, &["rev-parse", "HEAD"]), seed);
}

// BUG-2990 s1b: Git's own -B still refuses a branch a paused rebase holds.
// trace:BUG-2990 | ai:claude
#[test]
fn a_paused_rebase_elsewhere_keeps_its_branch() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let repo = repo();
    let root = repo.path();
    let other = worktree(root, "lane");
    std::fs::write(other.join("README.md"), "lane\n").unwrap();
    git(&other, &["commit", "-qam", "lane work"]);
    git(root, &["merge", "-q", "--ff-only", "lane"]);
    git(root, &["commit", "-qm", "start", "--allow-empty"]);
    let tip = git(&other, &["rev-parse", "HEAD"]);
    let edit = "sequence.editor=sed -i s/^pick/edit/";
    git(
        &other,
        &["-c", edit, "rebase", "-qi", "--force-rebase", "HEAD~1"],
    );
    let fresh = root.join("wt-rebase");
    assert!(crate::dispatch::prepare_lane_worktree(root, &fresh, "lane", "main", "main").is_err());
    assert_eq!(git(root, &["rev-parse", "lane"]), tip);
}

// BUG-2990 s1b: a branch origin never had compares against the start only.
// trace:BUG-2990 | ai:claude
#[test]
fn a_never_pushed_branch_compares_against_the_start() {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let (repo, origin) = (repo(), tempfile::tempdir().unwrap());
    let root = repo.path();
    git(origin.path(), &["init", "-q", "--bare"]);
    git(
        root,
        &["remote", "add", "origin", origin.path().to_str().unwrap()],
    );
    git(root, &["push", "-q", "origin", "main"]);
    git(root, &["branch", "lane"]);
    let fresh = root.join("wt-never");
    crate::dispatch::prepare_lane_worktree(root, &fresh, "lane", "main", "origin/main").unwrap();
    // The lane is checked out there now, so its next commit is made there.
    git(&fresh, &["commit", "-qm", "only here", "--allow-empty"]);
    let tip = git(&fresh, &["rev-parse", "HEAD"]);
    let other = root.join("wt-never-2");
    let err = crate::dispatch::prepare_lane_worktree(root, &other, "lane", "main", "origin/main");
    assert!(format!("{:#}", err.unwrap_err()).contains("1 commit(s)"));
    assert_eq!(git(root, &["rev-parse", "lane"]), tip);
}
