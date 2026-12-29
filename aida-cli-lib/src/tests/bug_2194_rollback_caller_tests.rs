//! Non-node CLI CAS callers keep a failed rollback observable and stop.
//! A local pre-push hook commits a peer and dirties a tracked file before the
//! push fails, so `rollback_commit_if_head_matches` must refuse the rebase.
//! trace:BUG-2194 | ai:claude
//! trace:BUG-2194.ac498808 BUG-2194.ac67e854 BUG-2194.ac0ab426 BUG-2194.ac727a60 | ai:claude
use super::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn git_test(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Fixture {
    _dir: tempfile::TempDir,
    project: PathBuf,
    store: PathBuf,
    bare: PathBuf,
    branch: String,
}

// The store directory is deliberately not named `.aida-store`: only a
// non-store fixture runs the test's own hooks (store trees pin hooksPath).
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    let store = project.join("store");
    let bare = dir.path().join("origin.git");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "[id_format]\ncounter_scope = \"per_type\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(&bare).unwrap();
    git_test(&bare, &["init", "--bare", "-q"]);
    aida_core::git_ops::init(&store).unwrap();
    aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
    for target in [&store, &bare] {
        for (key, value) in [
            ("maintenance.auto", "false"),
            ("gc.auto", "0"),
            ("commit.gpgSign", "false"),
            ("rebase.autoStash", "false"),
        ] {
            git_test(target, &["config", key, value]);
        }
    }
    git_test(&store, &["remote", "add", "origin", bare.to_str().unwrap()]);
    // This fixture explicitly models the allocation root (HOME).
    let common = aida_core::allocation_authority::common_dir(&store).unwrap();
    std::fs::write(
        common.join(aida_core::allocation_authority::CONFIG_FILE),
        "version=1\nauthoritative=true\n",
    )
    .unwrap();
    // trace:BUG-2501 | ai:codex — synthetic authority must satisfy the real trust check.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            common.join(aida_core::allocation_authority::CONFIG_FILE),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let mut nodes = aida_core::NodeRegistry::default();
    nodes.nodes.push(aida_core::node::NodeRegistryEntry {
        id: "n1".into(),
        user_id: 1,
        hostname: "host".into(),
        email: None,
        clone_path: None,
        name: Some("node-1".into()),
        user: Some("tester".into()),
        registered: chrono::Utc::now(),
        retired_at: None,
    });
    nodes.save(&store.join("registry/nodes.toml")).unwrap();
    aida_core::NodeConfig {
        node_id: "n1".into(),
        user_id: 1,
        hostname: "host".into(),
        email: None,
        name: Some("node-1".into()),
        user: Some("tester".into()),
        registered_at: chrono::Utc::now(),
    }
    .save(&store.join(".aida/node.toml"))
    .unwrap();
    std::fs::write(store.join("seed.txt"), "seed\n").unwrap();
    aida_core::git_ops::add(&store, &["registry", "seed.txt"]).unwrap();
    aida_core::git_ops::commit(&store, "seed store").unwrap();
    let branch = aida_core::git_ops::current_branch(&store).unwrap();
    assert!(aida_core::git_ops::push(&store, "origin", &branch).unwrap());
    Fixture {
        _dir: dir,
        project,
        store,
        bare,
        branch,
    }
}

#[derive(Clone, Copy)]
enum Failure {
    /// The remote rejects the push (`push_exact` → `Ok(false)`).
    Rejected,
    /// The local pre-push hook fails (`push_exact` → `Err`).
    Errored,
}

/// Arm the hooks and return the remote tip before the caller runs.
fn arm(fx: &Fixture, failure: Failure) -> String {
    let exit = match failure {
        Failure::Rejected => "",
        Failure::Errored => "exit 1\n",
    };
    let pre_push = fx.store.join(".git/hooks/pre-push");
    crate::test_exec::write_executable(
        &pre_push,
        format!(
            "#!/bin/sh\nset -eu\necho peer > peer.txt\n\
             git -c maintenance.auto=false -c gc.auto=0 -c commit.gpgSign=false add peer.txt\n\
             git -c maintenance.auto=false -c gc.auto=0 -c commit.gpgSign=false commit -q -m peer\n\
             echo dirty > seed.txt\ngit rev-parse HEAD > .git/peer-head\n\
             echo reached >> .git/push-count\n{exit}"
        ),
    );
    if matches!(failure, Failure::Rejected) {
        let reject = fx.bare.join("hooks/pre-receive");
        crate::test_exec::write_executable(
            &reject,
            "#!/bin/sh\necho bug-2194-refusal >&2\nexit 1\n",
        );
    }
    git_test(
        &fx.bare,
        &["rev-parse", &format!("refs/heads/{}", fx.branch)],
    )
}

fn assert_preserved(fx: &Fixture, remote_before: &str, error: anyhow::Error, what: &str) {
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("failed without conflict"),
        "{what}: {rendered}"
    );
    assert!(rendered.contains("rollback failed"), "{what}: {rendered}");
    let peer = std::fs::read_to_string(fx.store.join(".git/peer-head")).unwrap();
    assert_eq!(
        aida_core::git_ops::head_sha(&fx.store).unwrap(),
        peer.trim(),
        "{what}: peer HEAD must survive"
    );
    assert_eq!(git_test(&fx.store, &["show", "HEAD:peer.txt"]), "peer");
    assert_eq!(
        std::fs::read_to_string(fx.store.join("seed.txt")).unwrap(),
        "dirty\n",
        "{what}: dirty tracked file must survive"
    );
    assert_eq!(
        git_test(
            &fx.bare,
            &["rev-parse", &format!("refs/heads/{}", fx.branch)]
        ),
        remote_before,
        "{what}: origin must be unchanged"
    );
    assert_eq!(
        std::fs::read_to_string(fx.store.join(".git/push-count")).unwrap(),
        "reached\n",
        "{what}: must stop rather than retry after the rollback error"
    );
    assert!(!fx.store.join(".git/rebase-merge").exists());
    assert!(!fx.store.join(".git/rebase-apply").exists());
}

#[test]
fn bug_2194_block_claim_stops_on_rollback_error() {
    let fx = fixture();
    let before = arm(&fx, Failure::Rejected);
    let error = handle_block_command(
        &BlockCommand::Claim {
            r#type: "FR".into(),
            size: 50,
        },
        &fx.store,
    )
    .unwrap_err();
    assert_preserved(&fx, &before, error, "block claim");
}

#[test]
fn bug_2194_auto_allocate_stops_on_rollback_error() {
    let fx = fixture();
    let before = arm(&fx, Failure::Rejected);
    let error = auto_allocate_block_inner(
        &fx.store,
        "n1",
        "host",
        None,
        "FR",
        50,
        BlockClaimReason::OnAcquire,
        &mut false,
    )
    .unwrap_err();
    assert_preserved(&fx, &before, error, "auto allocate");
}

#[test]
fn bug_2194_schedule_ledger_write_stops_on_rollback_error() {
    let fx = fixture();
    let before = arm(&fx, Failure::Rejected);
    let error = crate::schedule_ledger::write_cas_opts(&fx.store, "bug-2194-job", true, |l| {
        l.note = Some("tick".into())
    })
    .unwrap_err();
    assert_preserved(&fx, &before, error, "schedule ledger write");
}

#[test]
fn bug_2194_schedule_ledger_batch_stops_on_rollback_error() {
    let fx = fixture();
    let before = arm(&fx, Failure::Rejected);
    let mut ledger = crate::schedule_ledger::JobLedger::new("bug-2194-job");
    ledger.note = Some("tick".into());
    let next = BTreeMap::from([("bug-2194-job".to_string(), ledger)]);
    let error =
        crate::schedule_ledger::write_batch_cas_opts(&fx.store, &BTreeMap::new(), &next, true)
            .unwrap_err();
    assert_preserved(&fx, &before, error, "schedule ledger batch");
}

fn acquire_lock(fx: &Fixture) -> Result<crate::coordination::LockAcquireOutcome> {
    crate::coordination::acquire_lock_claim(
        &fx.store,
        crate::coordination::LockKind::Drain,
        &fx.project,
        "bug-2194",
        60,
        false,
    )
}

#[test]
fn bug_2194_lock_claim_rejected_push_stops_on_rollback_error() {
    let fx = fixture();
    let before = arm(&fx, Failure::Rejected);
    let error = acquire_lock(&fx).unwrap_err();
    assert_preserved(&fx, &before, error, "lock claim (rejected)");
}

// A push error normally degrades to Unavailable (proceed local-only); with a
// failed rollback the claim commit is still local, so it must be an error.
#[test]
fn bug_2194_lock_claim_push_error_is_not_unavailable_after_rollback_error() {
    let fx = fixture();
    let before = arm(&fx, Failure::Errored);
    let error = acquire_lock(&fx).unwrap_err();
    assert_preserved(&fx, &before, error, "lock claim (push error)");
}

// trace:BUG-3085 | ai:codex
#[test]
fn bug_3085_own_refused_push_keeps_foreign_edit() {
    use aida_core::{advisor_goal, alias, allocation_lineage, git_ops, node_alias, team};
    type Writer = fn(&Fixture) -> anyhow::Result<()>;
    let cases: &[(&str, Writer)] = &[
        ("git_ops", |f| {
            git_ops::set_node_identity_field(
                &f.store,
                "n1",
                git_ops::NodeIdentityField::Owner,
                "new",
            )?;
            Ok(())
        }),
        ("db_block", |f| {
            handle_block_command(
                &BlockCommand::Claim {
                    r#type: "FR".into(),
                    size: 50,
                },
                &f.store,
            )
        }),
        ("schedule_ledger", |f| {
            crate::schedule_ledger::write_cas_opts(&f.store, "job", true, |l| {
                l.note = Some("tick".into())
            })?;
            Ok(())
        }),
        ("coordination", |f| {
            crate::coordination::acquire_claim(
                &f.store,
                "TASK-3085",
                &f.project,
                "implementer",
                false,
                false,
            )?;
            Ok(())
        }),
        ("team", |f| {
            team::set_role_cas(&f.store, "alice", "advisor")?;
            Ok(())
        }),
        ("alias", |f| {
            alias::link_cas(&f.store, "alice", "alice@example.com")?;
            Ok(())
        }),
        ("allocation_lineage", |f| {
            allocation_lineage::enroll_root(&f.store, "n1")?;
            Ok(())
        }),
        ("node_alias", |f| {
            node_alias::mutate_cas(&f.store, "label", |map| {
                map.set("LAB", "12345678901234567890123456789012")
            })?;
            Ok(())
        }),
        ("advisor_goal", |f| {
            advisor_goal::set_cas(
                &f.store,
                advisor_goal::AdvisorGoal {
                    text: "goal".into(),
                    clauses: vec![],
                    set_by: "alice".into(),
                    set_at: chrono::Utc::now(),
                    scope: "main".into(),
                },
            )
        }),
    ];
    for &(name, write) in cases {
        let fx = fixture();
        let edit = b"foreign edit\n\x00\xff";
        if name == "coordination" {
            // Admission drains the index before refresh. Stage the foreign edit
            // after the lease is added, before the writer asks Git to commit.
            std::fs::write(fx.store.join(".git/edit"), edit).unwrap();
            crate::test_exec::write_executable(
                &fx.store.join(".git/hooks/post-index-change"),
                "#!/bin/sh\nset -eu\nif test -d coordination/leases && test -f .git/edit; then\n  mv .git/edit seed.txt\n  git add seed.txt\nfi\n",
            );
        } else {
            std::fs::write(fx.store.join("seed.txt"), edit).unwrap();
            git_test(&fx.store, &["add", "seed.txt"]);
        }
        bug_3085_change_on_push(&fx, ":");
        let result = write(&fx);
        let sha = std::fs::read_to_string(fx.store.join(".git/claim-head"))
            .unwrap_or_else(|e| panic!("{name}: no push ({e}), {result:?}"));
        assert_eq!(
            std::fs::read(fx.store.join("seed.txt")).unwrap(),
            edit,
            "{name}: {result:?}"
        );
        let changed = git_test(
            &fx.store,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                sha.trim(),
            ],
        );
        assert!(
            !changed.is_empty() && !changed.contains("seed.txt"),
            "{name}: {changed}"
        );
        let head = git_test(&fx.store, &["rev-parse", "HEAD"]);
        if name == "coordination" {
            // A lease is never taken back over other uncommitted changes:
            // the claim commit and the edit both stay.
            let error = format!("{:#}", result.expect_err("the lease rollback refuses"));
            assert!(error.contains("other uncommitted changes"), "{error}");
            assert_eq!(head, sha.trim(), "{name}");
        } else if name == "node_alias" {
            // Only a non-fast-forward is taken back; a hook refusal keeps the
            // label committed and reports origin as unreached.
            assert!(result.is_ok(), "{name}: {result:?}");
            assert_eq!(head, sha.trim(), "{name}");
        } else {
            assert_ne!(head, sha.trim(), "{name}: {result:?}");
        }
    }
}

fn bug_3085_edit_on_push(fx: &Fixture) {
    bug_3085_change_on_push(fx, "printf '\\n# pending edit\\n' >> \"$file\"");
}

fn bug_3085_change_on_push(fx: &Fixture, change: &str) {
    // Keep the local node identity out of the lease admission commit.
    std::fs::write(fx.store.join(".git/info/exclude"), "/.aida/\n").unwrap();
    crate::test_exec::write_executable(
        &fx.store.join(".git/hooks/pre-push"),
        format!(
            "#!/bin/sh\nset -eu\necho reached >> .git/push-count\n\
         git rev-parse HEAD > .git/claim-head\n\
         file=$(git diff --name-only HEAD~1 HEAD)\n\
         {change}\n"
        ),
    );
    crate::test_exec::write_executable(&fx.bare.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n");
}

fn bug_3085_assert_stopped(fx: &Fixture, file: &Path, error: anyhow::Error, message: &str) {
    let rendered = format!("{error:#}");
    let rel = file.strip_prefix(&fx.store).unwrap().to_str().unwrap();
    assert!(rendered.contains(message), "{rendered}");
    assert!(rendered.contains(rel), "{rendered}");
    let head = git_test(&fx.store, &["rev-parse", "HEAD"]);
    assert!(rendered.contains(&head[..10]), "{rendered}");
    if message.contains("as held") {
        assert!(
            rendered.contains(&format!("revert --no-edit {head}")),
            "{rendered}"
        );
    }
    assert_eq!(
        head,
        std::fs::read_to_string(fx.store.join(".git/claim-head"))
            .unwrap()
            .trim()
    );
    assert_eq!(
        std::fs::read_to_string(fx.store.join(".git/push-count")).unwrap(),
        "reached\n"
    );
    assert!(std::fs::read_to_string(file)
        .unwrap()
        .ends_with("# pending edit\n"));
    assert_eq!(
        git_test(
            &fx.bare,
            &["rev-parse", &format!("refs/heads/{}", fx.branch)]
        ),
        git_test(&fx.store, &["rev-parse", "HEAD~1"])
    );
}

#[test]
fn bug_3085_block_claim_stops_on_own_edit() {
    let fx = fixture();
    bug_3085_edit_on_push(&fx);
    let error = handle_block_command(
        &BlockCommand::Claim {
            r#type: "FR".into(),
            size: 50,
        },
        &fx.store,
    )
    .unwrap_err();
    bug_3085_assert_stopped(
        &fx,
        &fx.store.join("registry/blocks.yaml"),
        error,
        "unknown whether the block is published",
    );
}

#[test]
fn bug_3085_schedule_stops_on_own_edit() {
    let fx = fixture();
    bug_3085_edit_on_push(&fx);
    let job = "bug-3085-job";
    let error = crate::schedule_ledger::write_cas_opts(&fx.store, job, true, |l| {
        l.note = Some("tick".into())
    })
    .unwrap_err();
    bug_3085_assert_stopped(
        &fx,
        &crate::schedule_ledger::ledger_path(&fx.store, job),
        error,
        "rollback failed",
    );
}

#[test]
fn bug_3085_lease_claim_stops_on_own_edit() {
    let fx = fixture();
    bug_3085_edit_on_push(&fx);
    let scope = "TASK-3085";
    let error = crate::coordination::acquire_claim(
        &fx.store,
        scope,
        &fx.project,
        "implementer",
        false,
        false,
    )
    .unwrap_err();
    bug_3085_assert_stopped(
        &fx,
        &crate::coordination::claim_path(&fx.store, scope),
        error,
        "lease TASK-3085 as held",
    );
}

#[test]
fn bug_3085_lock_claim_stops_on_own_edit() {
    let fx = fixture();
    bug_3085_edit_on_push(&fx);
    let error = acquire_lock(&fx).unwrap_err();
    bug_3085_assert_stopped(
        &fx,
        &crate::coordination::lock_claim_path(&fx.store, crate::coordination::LockKind::Drain),
        error,
        "drain lock as held",
    );
}

// trace:BUG-3085 | ai:codex
#[test]
fn bug_3085_r2_lease_deleted_or_replaced() {
    bug_3085_r2_changed_claim(false);
}

#[test]
fn bug_3085_r2_lock_deleted_or_replaced() {
    bug_3085_r2_changed_claim(true);
}

fn bug_3085_r2_changed_claim(lock: bool) {
    use crate::coordination::{self, LockKind};
    // The last one ends the push itself, without an answer from the hub.
    for change in [
        "rm \"$file\"",
        "sed -i 's/^host = .*/host = \"peer\"/' \"$file\"",
        "rm \"$file\"; exit 1",
    ] {
        let failed = change.ends_with("exit 1");
        if failed && !lock {
            continue; // a lease goes on locally and only warns
        }
        let fx = fixture();
        bug_3085_change_on_push(&fx, change);
        let (file, error, diagnostic) = if lock {
            (
                coordination::lock_claim_path(&fx.store, LockKind::Drain),
                acquire_lock(&fx).unwrap_err(),
                "rollback failed without conflict",
            )
        } else {
            let scope = "TASK-3085";
            (
                coordination::claim_path(&fx.store, scope),
                coordination::acquire_claim(
                    &fx.store,
                    scope,
                    &fx.project,
                    "implementer",
                    false,
                    false,
                )
                .unwrap_err(),
                "claim rollback identity changed",
            )
        };
        let rendered = format!("{error:#}");
        assert!(rendered.contains(diagnostic), "{rendered}");
        if lock {
            let cause = if failed {
                "could not push drain claim (git push failed"
            } else {
                "drain claim push was rejected and its rollback failed"
            };
            assert!(rendered.starts_with(cause), "{rendered}");
        }
        assert!(
            rendered.contains(file.strip_prefix(&fx.store).unwrap().to_str().unwrap()),
            "{rendered}"
        );
        assert!(
            !rendered.contains("held") && !rendered.contains("revert"),
            "{rendered}"
        );
        if change.starts_with("rm") {
            assert!(!file.exists());
        } else {
            assert_eq!(coordination::read_claim(&file).unwrap().host, "peer");
        }
        assert_eq!(
            std::fs::read_to_string(fx.store.join(".git/push-count")).unwrap(),
            "reached\n"
        );
    }
}

// trace:BUG-3085 | ai:claude
#[test]
fn bug_3085_r3_lock_replaced_by_a_pipe_answers_promptly() {
    const CHILD: &str = "AIDA_BUG_3085_LOCK_PIPE_CHILD";
    if aida_core::exec_context::Environment::capture()
        .get(CHILD)
        .is_none()
    {
        let module = module_path!().split_once("::").unwrap().1;
        let test = format!("{module}::bug_3085_r3_lock_replaced_by_a_pipe_answers_promptly");
        return crate::gate::review_marker::tests::run_test_child_with_deadline(
            &test,
            CHILD,
            std::time::Duration::from_secs(60),
        );
    }
    let fx = fixture();
    let before = arm(&fx, Failure::Rejected);
    let file =
        crate::coordination::lock_claim_path(&fx.store, crate::coordination::LockKind::Drain);
    let hook = fx.store.join(".git/hooks/pre-push");
    let script = std::fs::read_to_string(&hook).unwrap();
    let path = file.display();
    crate::test_exec::write_executable(
        &hook,
        format!("{script}rm \"{path}\"\nmkfifo \"{path}\"\n"),
    );
    let error = acquire_lock(&fx).unwrap_err();
    let rendered = format!("{error:#}");
    assert!(
        rendered.starts_with("drain claim push was rejected and its rollback failed"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("held") && !rendered.contains("revert"),
        "{rendered}"
    );
    use std::os::unix::fs::FileTypeExt;
    assert!(std::fs::symlink_metadata(&file)
        .unwrap()
        .file_type()
        .is_fifo());
    assert_preserved(&fx, &before, error, "lock claim (pipe)");
}

#[test]
fn bug_3085_r3_lease_refusal_points_to_the_other_edit() {
    let fx = fixture();
    bug_3085_change_on_push(&fx, "echo pending >> seed.txt");
    let scope = "TASK-3085";
    let error = crate::coordination::acquire_claim(
        &fx.store,
        scope,
        &fx.project,
        "implementer",
        false,
        false,
    )
    .unwrap_err();
    let rendered = format!("{error:#}");
    let file = crate::coordination::claim_path(&fx.store, scope);
    let rel = file.strip_prefix(&fx.store).unwrap().to_str().unwrap();
    assert!(
        rendered.contains("has other uncommitted changes; `git -C ")
            && rendered.contains(" status` shows them")
            && rendered.contains(&format!("The claim file is {rel}")),
        "{rendered}"
    );
    assert!(!rendered.contains("changes at"), "{rendered}");
    assert!(rendered.contains("lease TASK-3085 as held"), "{rendered}");
    assert_eq!(
        std::fs::read_to_string(fx.store.join("seed.txt")).unwrap(),
        "seed\npending\n"
    );
    assert_eq!(
        aida_core::git_ops::head_sha(&fx.store).unwrap(),
        std::fs::read_to_string(fx.store.join(".git/claim-head"))
            .unwrap()
            .trim()
    );
}
