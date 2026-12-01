//! TASK-2053 (BUG-2169 slice S4): the host paths that read a session's tree
//! (`aida status`/`ps`/statusbar, burndown status, lane liveness, doctor's
//! lease heal, `agent new` re-entry, the drain's implementer push) never run
//! git in a contained seat's private clone. Each is run against a clone with a
//! logging `git` first on PATH; every invocation inside the clone must be the
//! sandboxed accessor's own (tagged), and a negative control shows the check
//! flags an untagged one.
//! trace:TASK-2053 | ai:claude
// trace:BUG-2476 | ai:codex

use super::tests::{clone_invocations, fixture, Fixture};
use super::*;
use std::path::{Path, PathBuf};

/// A logging `git` shim first on PATH; returns (shim dir, log, real git).
pub(super) fn git_shim(fx: &Fixture) -> (PathBuf, PathBuf, String) {
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git on PATH")
        .display()
        .to_string();
    let shim_dir = fx.root.join("shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let log = fx.root.join("git.log");
    std::fs::write(&log, "").unwrap();
    crate::test_exec::write_executable(
        &shim_dir.join("git"),
        format!(
            "#!/bin/sh\n{{ printf '%s\\t%s\\t' \"${{{ACCESSOR_ENV}:-0}}\" \"$PWD\"; \
             for a in \"$@\"; do printf '%s\\037' \"$a\"; done; printf '\\n'; }} >> '{}'\n\
             exec '{real_git}' \"$@\"\n",
            log.display()
        ),
    );
    (shim_dir, log, real_git)
}

/// A seat clone at its real location (a sibling of main) and its `clone`
/// lease.
pub(super) fn leased_clone(fx: &Fixture, name: &str, id: &str) -> PathBuf {
    leased_clone_on(fx, name, id, "feat")
}

/// [`leased_clone`] on `branch`.
pub(super) fn leased_clone_on(fx: &Fixture, name: &str, id: &str, branch: &str) -> PathBuf {
    leased_at(fx, name, id, branch, "origin/main")
}

pub(super) fn leased_at(fx: &Fixture, name: &str, id: &str, branch: &str, base: &str) -> PathBuf {
    let clone = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-{name}"));
    create(&fx.main, &clone, branch, base).unwrap();
    let path = crate::lease_path(&fx.main, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut body = format!(
        "id = \"{id}\"\nscope = \"TASK-2053\"\nslug = \"task-2053\"\nowner = \"test\"\n\
         worktree_path = {}\nbranch = \"{branch}\"\nstarted_at = \"2026-10-21T00:00:00Z\"\n\
         hostname = \"h\"\ntree_kind = \"clone\"\n",
        aida_core::toml_quote::toml_string(&clone.display().to_string())
    );
    if let Some(namespace) = aida_core::pid_observer::current_pid_namespace() {
        body.push_str(&format!("pid_namespace = {namespace}\n"));
    }
    std::fs::write(path, body).unwrap();
    clone.canonicalize().unwrap()
}

pub(super) fn untagged_in(log: &Path, clone: &Path) -> Vec<String> {
    let body = std::fs::read_to_string(log).unwrap();
    clone_invocations(&body, clone)
        .into_iter()
        .filter(|(tagged, _)| !tagged)
        .map(|(_, line)| line)
        .collect()
}

#[cfg(unix)]
#[test]
fn routine_status_and_drain_paths_run_no_host_git_in_a_seat_clone() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "s4", "c0ffee000041");
    let (shim_dir, log, real_git) = git_shim(&fx);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&shim_dir);

    let _ = crate::dispatch_health_ps::probe_worktree(&clone);
    assert_eq!(crate::dispatch_health_ps::current_branch_at(&clone), None);
    let _ = crate::dispatch_health_ps::is_protected_branch_at(&clone, "feat");
    assert_eq!(crate::worktree_gc::current_branch_at(&clone), None);
    // The completion gate must retain the real refusal, not turn None into
    // a warning and mark the spec done. No host Git may run in the clone.
    // trace:TASK-2887 | ai:codex
    let expected = aida_core::seat_clone_detect::host_git_refusal(&clone);
    // Ownership still refuses when the caller skips the separate PR check.
    let error = crate::workflow_hints::queue_done_ownership_branch(
        &clone,
        false,
        crate::gate::kernel_deps::current_branch_at_checked,
    )
    .unwrap_err();
    assert!(error.to_string().contains(&expected), "{error:#}");
    assert_eq!(
        crate::workflow_hints::queue_done_ownership_branch(
            &clone,
            true,
            crate::gate::kernel_deps::current_branch_at_checked,
        )
        .unwrap(),
        None
    );
    let result = crate::workflow_hints::queue_done_precheck_diagnose(
        "TASK-2887",
        Ok(clone.clone()),
        crate::gate::kernel_deps::current_branch_at_checked,
        |_, _| panic!("branch refusal must stop before commits-ahead"),
        |_, _| panic!("branch refusal must stop before forge lookup"),
    );
    match result {
        crate::workflow_hints::QueueDoneGateDiagnose::Refuse(lines) => {
            assert!(lines.join("\n").contains(&expected), "{lines:?}");
        }
        other => panic!("expected branch refusal, got {other:?}"),
    }

    assert_eq!(crate::worktree_gc::detect_default_branch_ref(&clone), None);
    assert!(crate::worktree_gc::git_output_lossy(&clone, &["diff", "HEAD"]).is_empty());
    let _ = crate::burndown_run::worktree_last_activity(&clone);
    assert!(crate::lane_liveness::branch_latest_commit_ts(&clone, "feat").is_none());
    assert!(crate::orchestrator_leases::git_output_checked(&clone, &["log", "-1"]).is_err());
    assert!(
        crate::orchestrator_leases::push_branch_from_implementer_worktree(&clone, "feat").is_err()
    );
    assert!(!aida_core::git_ops::is_git_repo(&clone));

    let violations = untagged_in(&log, &clone);
    assert!(
        violations.is_empty(),
        "host git ran in a seat clone: {violations:#?}"
    );
    // Negative control: an untagged host git in the clone is flagged.
    let _ = std::process::Command::new(&real_git)
        .arg("-C")
        .arg(&clone)
        .args(["status", "--porcelain"])
        .output();
    let _ = std::process::Command::new(shim_dir.join("git"))
        .arg("-C")
        .arg(&clone)
        .args(["status", "--porcelain"])
        .output();
    assert!(!untagged_in(&log, &clone).is_empty());
}

/// Doctor's lease heal and the other bulk lease cleanups go through
/// `force_cleanup_lease`: for a clone lease it is `seat_clone::destroy`
/// (salvage first), never `git worktree remove`. Dirty clones and their leases
/// remain recoverable; automatic cleanup does not authorize discard.
/// trace:BUG-2606 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bulk_lease_cleanup_retains_a_dirty_seat_clone_salvage_first() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let inputs = aida_core::exec_context::Environment::capture();
    let live = std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "--dev", "/dev"])
        .args(["--proc", "/proc", "true"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !live {
        assert!(
            inputs.get("AIDA_REQUIRE_BWRAP_LIVE").is_none(),
            "AIDA_REQUIRE_BWRAP_LIVE=1 but bwrap cannot run here"
        );
        eprintln!("SKIP (bwrap unavailable)");
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = leased_clone(&fx, "heal", "c0ffee000042");
    std::fs::write(clone.join("wip.txt"), "unsaved\n").unwrap();
    let (shim_dir, log, _) = git_shim(&fx);
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&["PATH", "AIDA_TRUST_PID_NAMESPACE"]);
    let path = std::env::join_paths(std::iter::once(shim_dir).chain(std::env::split_paths(
        inputs.get("PATH").unwrap_or_default(),
    )))
    .unwrap();
    env.set_key("PATH", path);
    // This isolated fixture owns every clone and process it creates.
    env.set_key("AIDA_TRUST_PID_NAMESPACE", "1");

    let patch = crate::worktree_gc::salvage_worktree_patch(&fx.main, "TASK-2053", None, &clone)
        .unwrap()
        .expect("unshipped work is salvaged");
    assert!(std::fs::read_to_string(patch).unwrap().contains("+unsaved"));

    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|l| l.id == "c0ffee000042")
        .unwrap();
    assert!(!crate::leases::force_cleanup_lease(&fx.main, &lease));
    assert_eq!(
        std::fs::read_to_string(clone.join("wip.txt")).unwrap(),
        "unsaved\n"
    );
    assert!(crate::list_leases(&fx.main)
        .iter()
        .any(|l| l.id == lease.id));
    let violations = untagged_in(&log, &clone);
    assert!(
        violations.is_empty(),
        "host git ran in a seat clone: {violations:#?}"
    );
}

/// Review round 1, item 3: the fail-closed paths for a seat clone the probe
/// cannot read (its `.git` rewired to a `gitdir:` file reads as Unknown with
/// no bwrap run). Agent re-entry refuses; salvage errors, its caller (doctor's
/// orphan heal) stops on that error, and nothing is written or removed.
#[cfg(unix)]
#[test]
fn an_unreadable_seat_clone_fails_reentry_and_salvage_closed() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "unreadable", "c0ffee000043");
    std::fs::rename(clone.join(".git"), clone.join("real-git")).unwrap();
    std::fs::write(clone.join(".git"), "gitdir: real-git\n").unwrap();
    let (shim_dir, log, _) = git_shim(&fx);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&shim_dir);

    // trace:STORY-2325 | ai:codex — reach the tree probe with proven-dead ownership.
    crate::test_env::write_project_config_fixture(&fx.main, "store_path = \".aida-store\"\n");
    let mut store = aida_core::RequirementsStore::default();
    let mut req = aida_core::Requirement::new("host git fixture".into(), "".into());
    req.spec_id = Some("TASK-2053".into());
    let key = crate::ownership::WorkKey::Spec {
        spec: crate::gate::canon::SpecKey(req.id),
    };
    store.requirements.push(req);
    crate::test_env::home_fixture_storage(fx.main.join(".aida-store"))
        .save(&store)
        .unwrap();
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|l| l.worktree_path == clone)
        .unwrap();
    crate::ownership::reader::seed_lease_heartbeat(&fx.main, &lease, key, false);
    let error = crate::agent_launch::preflight_agent_launch_lease(
        &fx.main,
        None,
        Some("TASK-2053"),
        Some(&clone),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("could not verify the owning seat clone's branch"),
        "{error}"
    );
    let error = crate::worktree_gc::salvage_worktree_patch(&fx.main, "TASK-2053", None, &clone)
        .unwrap_err()
        .to_string();
    assert!(error.contains("nothing was salvaged or removed"), "{error}");
    let finding = crate::doctor_root::DoctorFinding {
        category: "orphan-worktree".into(),
        id: clone.display().to_string(),
        summary: String::new(),
        action: String::new(),
        safe_heal: true,
    };
    let error = crate::doctor_cmd::heal_doctor_orphan_worktree(&fx.main, &finding)
        .unwrap_err()
        .to_string();
    assert!(error.contains("nothing was salvaged or removed"), "{error}");
    assert!(clone.join("real-git").is_dir());
    assert!(!fx.main.join(".aida/salvage").exists());
    let violations = untagged_in(&log, &clone);
    assert!(
        violations.is_empty(),
        "host git ran in a seat clone: {violations:#?}"
    );
}

/// Review round 1, item 3: a seat clone with a submodule (HasSubmodules)
/// fails agent re-entry and salvage the same way.
// trace:BUG-b6b1278890774ef993d2ebc327862470-047.ac60d381 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_a_submodule_clone_fails_reentry_and_salvage_closed() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let live = std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "--dev", "/dev"])
        .args(["--proc", "/proc", "true"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !live {
        assert!(
            std::env::var_os("AIDA_REQUIRE_BWRAP_LIVE").is_none(),
            "AIDA_REQUIRE_BWRAP_LIVE=1 but bwrap cannot run here"
        );
        eprintln!("SKIP (bwrap unavailable)");
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "submodule", "c0ffee000044");
    // Submodule evidence is a `.gitmodules` the probe finds; it need not be
    // a working submodule.
    std::fs::write(
        clone.join(".gitmodules"),
        "[submodule \"sm\"]\n\tpath = sm\n\turl = ../nowhere\n",
    )
    .unwrap();

    // trace:STORY-2325 | ai:codex — reach the tree probe with proven-dead ownership.
    crate::test_env::write_project_config_fixture(&fx.main, "store_path = \".aida-store\"\n");
    let mut store = aida_core::RequirementsStore::default();
    let mut req = aida_core::Requirement::new("host git fixture".into(), "".into());
    req.spec_id = Some("TASK-2053".into());
    let key = crate::ownership::WorkKey::Spec {
        spec: crate::gate::canon::SpecKey(req.id),
    };
    store.requirements.push(req);
    crate::test_env::home_fixture_storage(fx.main.join(".aida-store"))
        .save(&store)
        .unwrap();
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|l| l.worktree_path == clone)
        .unwrap();
    crate::ownership::reader::seed_lease_heartbeat(&fx.main, &lease, key, false);
    let error = crate::agent_launch::preflight_agent_launch_lease(
        &fx.main,
        None,
        Some("TASK-2053"),
        Some(&clone),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("submodules"), "{error}");
    let error = crate::worktree_gc::salvage_worktree_patch(&fx.main, "TASK-2053", None, &clone)
        .unwrap_err()
        .to_string();
    assert!(error.contains("has submodules"), "{error}");
    assert!(clone.join(".gitmodules").is_file());
    assert!(!fx.main.join(".aida/salvage").exists());
}

/// BUG-B6B1278890774EF993D2EBC327862470-047: the Claude Code sandbox leaves
/// an empty, read-only, untracked `.gitmodules` placeholder in a seat. It is
/// not submodule evidence and not unsaved work: a clean, pushed seat holding
/// one is dismissed and its lease released. An untracked `.gitmodules` that
/// defines no submodule is not evidence either (it is salvaged as a file).
// trace:BUG-B6B1278890774EF993D2EBC327862470-047 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-047.ac3d3c87 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-047.acb6fd87 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_an_empty_gitmodules_placeholder_does_not_block_salvage() {
    use std::os::unix::fs::PermissionsExt;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let live = std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "--dev", "/dev"])
        .args(["--proc", "/proc", "true"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !live {
        assert!(
            std::env::var_os("AIDA_REQUIRE_BWRAP_LIVE").is_none(),
            "AIDA_REQUIRE_BWRAP_LIVE=1 but bwrap cannot run here"
        );
        eprintln!("SKIP (bwrap unavailable)");
        return;
    }
    // Supply writer admission for the fixture mailbox independently of host processes.
    // trace:TASK-3133 | ai:codex
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let _namespace = crate::test_env::EnvVarGuard::set("AIDA_TRUST_PID_NAMESPACE", "1");

    // An untracked `.gitmodules` with no submodule section: not evidence.
    let other = leased_clone(&fx, "nosub", "c0ffee000046");
    std::fs::write(other.join(".gitmodules"), "[core]\n\tx = 1\n").unwrap();
    // It must read as a readable clone whose `.gitmodules` is ordinary
    // untracked work (salvageable), not as submodules and not as Unknown.
    match crate::seat_clone::probe(&fx.main, &other) {
        crate::seat_clone::Probe::Known(facts) => assert!(
            facts.dirty.iter().any(|line| line == "? .gitmodules"),
            "a .gitmodules defining no submodule is salvageable work: {facts:?}"
        ),
        other => panic!("expected a readable clone with untracked .gitmodules, got {other:?}"),
    }

    let clone = leased_clone(&fx, "placeholder", "c0ffee000047");
    let placeholder = clone.join(".gitmodules");
    std::fs::write(&placeholder, "").unwrap();
    std::fs::set_permissions(&placeholder, std::fs::Permissions::from_mode(0o444)).unwrap();
    match crate::seat_clone::probe(&fx.main, &clone) {
        crate::seat_clone::Probe::Known(facts) => {
            assert!(!facts.unshipped(), "placeholder read as work: {facts:?}")
        }
        other => panic!("expected a readable, clean clone, got {other:?}"),
    }
    assert!(
        crate::worktree_gc::salvage_worktree_patch(&fx.main, "TASK-2053", None, &clone)
            .unwrap()
            .is_none(),
        "nothing to salvage"
    );
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|l| l.id == "c0ffee000047")
        .unwrap();
    assert!(crate::leases::force_cleanup_lease(&fx.main, &lease));
    assert!(!clone.exists());
    assert!(crate::list_leases(&fx.main)
        .iter()
        .all(|l| l.id != lease.id));
}

// trace:BUG-2536 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2536_clone_launch_head_allows_published_result() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let _namespace = crate::test_env::EnvVarGuard::set("AIDA_TRUST_PID_NAMESPACE", "1");
    let clone = leased_clone(&fx, "published", "c0ffee002536");
    let expected = super::tests::git_ok(&fx.main, &["rev-parse", "origin/main"]);
    // Negative control: the former launch read deliberately refuses this tree.
    assert_eq!(crate::headless_background::seat_head(&clone), None);
    let head = crate::standalone_implementer::implementer_launch_head(&fx.main, &clone);
    assert_eq!(head.as_deref(), Some(expected.as_str()));
    assert_eq!(
        crate::standalone_implementer::implementer_launch_head(&fx.main, &fx.main),
        Some(super::tests::git_ok(&fx.main, &["rev-parse", "HEAD"]))
    );
    let attempt = crate::lane_result::Attempt::begin(&fx.main, "BUG-2536", Some("feat")).unwrap();
    attempt
        .bind("BUG-2536", "feat", None, head.as_deref())
        .unwrap();
    attempt.started(123);
    super::tests::git_ok(&clone, &["config", "user.email", "test@example.com"]);
    super::tests::git_ok(&clone, &["config", "user.name", "AIDA Test"]);
    for args in [
        ["commit", "--allow-empty", "-qm", "lane work"],
        ["push", "-q", "origin", "HEAD:feat"],
    ] {
        let output = crate::test_git::git_command()
            .current_dir(&clone)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let published = crate::headless_background::SeatState::read(&clone, "feat");
    let new_head = published.pushed_head().expect("published clone head");
    assert_ne!(head.as_deref(), Some(new_head));
    assert_eq!(
        attempt
            .finish_outcome(
                &crate::standalone_implementer::Outcome::PrOpened {
                    pr: 42,
                    head: Some(new_head.into()),
                },
                true,
                false,
                false,
            )
            .unwrap(),
        crate::lane_result::Kind::Pushed
    );
    let line = attempt.line().unwrap();
    assert!(
        line.contains(&format!("reason=new-published-head pr=42 head={new_head}")),
        "{line}"
    );
}

// trace:BUG-2549 | ai:codex
#[test]
fn bug_2549_exit_head_uses_contained_clone_accessor() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "recovery", "c0ffee254901");
    let expected = match probe(&fx.main, &clone) {
        Probe::Known(facts) => facts.head,
        _ => None,
    };
    let leases = crate::leases::list_leases_strict_all(&fx.main).unwrap();
    let (shim_dir, log, _) = git_shim(&fx);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&shim_dir);
    // Positive control: the recorder detects ordinary host Git in this clone.
    std::process::Command::new("git")
        .current_dir(&clone)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(!untagged_in(&log, &clone).is_empty());
    std::fs::write(&log, "").unwrap();
    let head = crate::lane_recovery::exit_head(&fx.main, "feat", &leases).unwrap();
    assert_eq!(head, expected);
    assert!(
        untagged_in(&log, &clone).is_empty(),
        "host Git ran in the seat clone"
    );
}
