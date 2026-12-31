//! BUG-HOME-038: a seat clone's host-git refusal is not uncommitted work; a
//! seat proven contained runs git in its own clone with no hook; and
//! `aida ship --from-seat` accepts only a recorded clone and a one-ref bundle.
//! trace:BUG-HOME-038 | ai:claude

use super::s4_host_git_tests::leased_clone;
use super::tests::{fixture, ref_exists, Fixture};
use super::*;
use std::path::{Path, PathBuf};

// trace:BUG-2865 | ai:codex
#[test]
fn bug_2865_rework_base_is_checked_from_a_seat_clone_cwd() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "rework-base", "c0ffee286501");
    git_ok(&fx.main, &["push", "origin", "main:feat"]);
    let head = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    std::env::set_current_dir(&clone).unwrap();

    assert_eq!(
        fetch_rework_heads(&fx.main, "main", "feat").expect("valid base from seat clone cwd"),
        (head.clone(), head),
    );
    for (invalid, reason) in [
        ("bad:base", "invalid rework PR base"),
        ("", "invalid rework PR base"),
        ("-main", "git would read it as an option"),
    ] {
        let error = fetch_rework_heads(&fx.main, invalid, "feat").unwrap_err();
        assert!(error.to_string().contains(reason), "{error:#}");
    }
}

/// `git -C dir args…` through the test helper (auto-maintenance off); its
/// trimmed stdout. Panics on failure.
pub(crate) fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `aida ship` in a seat clone it cannot prove containment in fails with the
/// refusal naming the clone, never with "commit uncommitted work".
#[test]
fn bug_home_038_host_git_refusal_is_not_pending_work() {
    let fx = fixture();
    let clone = leased_clone(&fx, "refusal", "c0ffee038001");
    let err = crate::ship::tracked_changes_pending(&clone)
        .expect_err("a refused clone is an error, not pending work")
        .to_string();
    assert!(err.contains(&clone.display().to_string()), "{err}");
    assert!(err.contains("not uncommitted work"), "{err}");
    assert!(err.contains("aida ship --from-seat"), "{err}");
    // A plain repository still answers normally.
    assert!(!crate::ship::tracked_changes_pending(&fx.main).unwrap());
}

/// Run `f` with the containment probe answering as the seat sandbox of the
/// seat whose tree is `own` does: everything outside `own` (main, sibling
/// clones) read-only (`EROFS`), `own` writable (no real mount needed).
#[cfg(unix)]
fn seat_view<R>(own: &Path, f: impl FnOnce() -> R) -> R {
    let own = own.to_path_buf();
    aida_core::seat_clone_detect::with_containment_probe(
        move |git_dir| (!git_dir.starts_with(&own)).then_some(libc::EROFS),
        f,
    )
}

/// Main's `.git` chmod 0555 (`EACCES`, which a seat can arrange for any
/// directory it owns) does not prove containment.
#[cfg(unix)]
#[test]
fn bug_home_038_eacces_on_main_git_is_not_containment() {
    let fx = fixture();
    let clone = leased_clone(&fx, "eacces", "c0ffee038010");
    let own = clone.clone();
    let refused = aida_core::seat_clone_detect::with_containment_probe(
        move |git_dir| (!git_dir.starts_with(&own)).then_some(libc::EACCES),
        || aida_core::seat_clone_detect::contained_in_clone(&clone),
    );
    assert!(!refused);
}

/// Plant a hook in the clone's `.git/hooks` and in a `core.hooksPath`
/// directory; each one records that it ran.
fn plant_hooks(clone: &Path, sentinel: &Path, root: &Path) {
    let body = format!("#!/bin/sh\necho \"$0\" >> '{}'\n", sentinel.display());
    let planted = root.join("planted-hooks");
    std::fs::create_dir_all(&planted).unwrap();
    for name in ["pre-commit", "commit-msg", "pre-push", "post-commit"] {
        crate::test_exec::write_executable(&clone.join(".git/hooks").join(name), &body);
        crate::test_exec::write_executable(&planted.join(name), &body);
    }
    git_ok(
        clone,
        &["config", "core.hooksPath", planted.to_str().unwrap()],
    );
}

/// This process claims session `id` (both session variables, as a seat that
/// sets its own environment can).
#[cfg(unix)]
fn session(id: Option<&str>) -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[("AIDA_SESSION_ID", id), ("CLAUDE_CODE_SESSION_ID", id)])
}

/// Condition 2: with main's `.git` read-only (EROFS), the clone leased in
/// main and writable to this process, host git runs in the seat's own clone,
/// and neither a planted pre-push hook nor a `core.hooksPath` hook ever runs.
/// With the clone read-only too (another seat's view of it), the refusal is
/// back.
#[cfg(unix)]
#[test]
fn bug_home_038_contained_seat_git_never_runs_planted_hooks() {
    let fx = fixture();
    let clone = leased_clone(&fx, "hooks", "c0ffee038002");
    let sentinel = fx.root.join("hook-ran");
    plant_hooks(&clone, &sentinel, &fx.root);
    git_ok(&clone, &["config", "user.name", "Seat"]);
    git_ok(&clone, &["config", "user.email", "seat@example.com"]);
    git_ok(&clone, &["config", "maintenance.auto", "false"]);
    git_ok(&clone, &["config", "gc.auto", "0"]);

    seat_view(&clone, || {
        assert!(aida_core::seat_clone_detect::contained_in_clone(&clone));
        assert_eq!(aida_core::git_ops::refused_seat_clone(&clone), None);
        std::fs::write(clone.join("README.md"), "seat\n").unwrap();
        assert!(crate::ship::tracked_changes_pending(&clone).unwrap());
        crate::ship::commit_tracked_changes(&clone, "fix: seat (BUG-HOME-038)").unwrap();
        let push = aida_core::git_ops::host_git_command(&clone)
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(["push", "-q", "origin", "HEAD:refs/heads/seat-pushed"])
            .output()
            .unwrap();
        assert!(
            push.status.success(),
            "{}",
            String::from_utf8_lossy(&push.stderr)
        );
    });
    assert!(
        !sentinel.exists(),
        "a seat hook ran: {}",
        std::fs::read_to_string(&sentinel).unwrap_or_default()
    );
    assert!(ref_exists(&fx.origin, "refs/heads/seat-pushed"));
    // Main writable again (the host's view): git is refused.
    assert!(!aida_core::seat_clone_detect::contained_in_clone(&clone));
    // Not this process's clone (read-only to it): git is refused.
    seat_view(&fx.root.join("aida-seat-aida-elsewhere"), || {
        assert!(!aida_core::seat_clone_detect::contained_in_clone(&clone));
        assert_eq!(
            aida_core::git_ops::refused_seat_clone(&clone),
            Some(clone.clone())
        );
    });
}

/// Ruling item 1: a contained seat A is refused in seat B's clone (readable
/// to it, but B's config is not A's to run). TASK-139: that holds whatever
/// session id A exports — none, its own, or B's.
// trace:TASK-B6B1278890774EF993D2EBC327862470-139 | ai:claude
#[cfg(unix)]
#[test]
fn bug_home_038_contained_seat_is_refused_in_another_seats_clone() {
    let fx = fixture();
    let seat_a = super::s4_host_git_tests::leased_clone_on(&fx, "seat-a", "c0ffee038005", "a");
    let seat_b = super::s4_host_git_tests::leased_clone_on(&fx, "seat-b", "c0ffee038006", "b");
    for claimed in [None, Some("c0ffee038005"), Some("c0ffee038006")] {
        let _session = session(claimed);
        seat_view(&seat_a, || {
            assert!(
                aida_core::seat_clone_detect::contained_in_clone(&seat_a),
                "{claimed:?}"
            );
            assert!(
                !aida_core::seat_clone_detect::contained_in_clone(&seat_b),
                "seat A claiming {claimed:?} passed the own-clone check in seat B's clone"
            );
        });
    }
    let _session = session(Some("c0ffee038006"));
    seat_view(&seat_a, || {
        assert!(aida_core::seat_clone_detect::contained_in_clone(&seat_a));
        assert!(!aida_core::seat_clone_detect::contained_in_clone(&seat_b));
        assert_eq!(
            aida_core::git_ops::refused_seat_clone(&seat_b),
            Some(seat_b.clone())
        );
        let err = crate::ship::tracked_changes_pending(&seat_b)
            .expect_err("seat B's clone is refused to seat A")
            .to_string();
        assert!(err.contains(&seat_b.display().to_string()), "{err}");
        let status = aida_core::git_ops::host_git_command(&seat_b)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(!status.status.success(), "git ran in seat B's clone");
    });
}

/// A commit on `branch` in main, then the branch deleted: the objects stay
/// (as they would after a seat import), the ref does not.
fn orphan_commit(main: &Path, branch: &str, file: &str) -> String {
    git_ok(main, &["checkout", "-q", "-b", branch, "main"]);
    std::fs::write(main.join(file), format!("{branch}\n")).unwrap();
    git_ok(main, &["add", file]);
    git_ok(main, &["commit", "-qm", &format!("feat: {branch}")]);
    git_ok(main, &["checkout", "-q", "main"]);
    git_ok(main, &["rev-parse", branch])
}

/// A bundle carrying two refs is refused; a one-ref bundle of the right
/// branch is accepted and lands only in the quarantine ref.
#[test]
fn bug_home_038_two_ref_bundle_is_refused_and_one_ref_is_quarantined() {
    let fx = fixture();
    let tip = orphan_commit(&fx.main, "feat", "a.txt");
    orphan_commit(&fx.main, "other", "b.txt");
    let two = fx.root.join("two.bundle");
    let one = fx.root.join("one.bundle");
    git_ok(
        &fx.main,
        &[
            "bundle",
            "create",
            "-q",
            two.to_str().unwrap(),
            "refs/heads/feat",
            "refs/heads/other",
            "--not",
            "main",
        ],
    );
    git_ok(
        &fx.main,
        &[
            "bundle",
            "create",
            "-q",
            one.to_str().unwrap(),
            "refs/heads/feat",
            "--not",
            "main",
        ],
    );
    git_ok(&fx.main, &["branch", "-q", "-D", "feat", "other"]);

    let err = crate::ship_from_seat::verify_bundle(&fx.main, &two, "feat")
        .unwrap_err()
        .to_string();
    assert!(err.contains("carries 2 refs"), "{err}");
    let err = crate::ship_from_seat::verify_bundle(&fx.main, &one, "other")
        .unwrap_err()
        .to_string();
    assert!(err.contains("only `refs/heads/other`"), "{err}");

    let got = crate::ship_from_seat::verify_bundle(&fx.main, &one, "feat").unwrap();
    assert_eq!(got, tip);
    let quarantine =
        crate::ship_from_seat::quarantine_bundle(&fx.main, &one, "feat", &got).unwrap();
    assert_eq!(quarantine, "refs/aida/seat-import/feat");
    assert_eq!(git_ok(&fx.main, &["rev-parse", &quarantine]), tip);
    assert!(!ref_exists(&fx.main, "refs/heads/feat"));
}

/// A bundle whose prerequisite the host lacks fails `git bundle verify`.
#[test]
fn bug_home_038_bundle_with_missing_prerequisite_is_refused() {
    let fx = fixture();
    let elsewhere = fx.root.join("elsewhere");
    git_ok(
        &fx.root,
        &[
            "clone",
            "-q",
            fx.origin.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    git_ok(&elsewhere, &["config", "user.email", "e@example.com"]);
    git_ok(&elsewhere, &["config", "user.name", "E"]);
    std::fs::write(elsewhere.join("x.txt"), "x\n").unwrap();
    git_ok(&elsewhere, &["add", "x.txt"]);
    git_ok(&elsewhere, &["commit", "-qm", "base the host lacks"]);
    git_ok(&elsewhere, &["checkout", "-q", "-b", "feat"]);
    std::fs::write(elsewhere.join("y.txt"), "y\n").unwrap();
    git_ok(&elsewhere, &["add", "y.txt"]);
    git_ok(&elsewhere, &["commit", "-qm", "feat"]);
    let bundle = fx.root.join("prereq.bundle");
    git_ok(
        &elsewhere,
        &[
            "bundle",
            "create",
            "-q",
            bundle.to_str().unwrap(),
            "refs/heads/feat",
            "--not",
            "main",
        ],
    );
    let err = crate::ship_from_seat::verify_bundle(&fx.main, &bundle, "feat")
        .unwrap_err()
        .to_string();
    assert!(err.contains("git bundle verify"), "{err}");
}

/// Only a clone this checkout leased is published from: an `aida-seat-*`
/// clone without a lease, and any other path, are refused.
#[test]
fn bug_home_038_unrecorded_clone_path_is_refused() {
    let fx = fixture();
    let recorded = leased_clone(&fx, "recorded", "c0ffee038003");
    assert_eq!(
        crate::ship_from_seat::recorded_seat(&fx.main, &recorded)
            .unwrap()
            .root,
        recorded
    );

    let forged = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-forged"));
    create(&fx.main, &forged, "feat", "origin/main").unwrap();
    let err = crate::ship_from_seat::recorded_seat(&fx.main, &forged)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not a seat clone this checkout recorded"),
        "{err}"
    );

    let err = crate::ship_from_seat::recorded_seat(&fx.main, &fx.origin)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not a seat clone this checkout recorded"),
        "{err}"
    );
}

/// End to end where bwrap runs: the seat's committed branch is bundled inside
/// the sandbox with planted hooks never running, verified, and quarantined.
#[cfg(target_os = "linux")]
#[test]
fn bug_home_038_bwrap_import_quarantines_the_seat_branch() {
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
    let clone = leased_clone(&fx, "import", "c0ffee038004");
    git_ok(&clone, &["config", "user.name", "Seat"]);
    git_ok(&clone, &["config", "user.email", "seat@example.com"]);
    std::fs::write(clone.join("seat.txt"), "seat\n").unwrap();
    git_ok(&clone, &["add", "seat.txt"]);
    git_ok(
        &clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fix: seat",
        ],
    );
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    let sentinel = fx.root.join("hook-ran");
    plant_hooks(&clone, &sentinel, &fx.root);

    let seat = crate::ship_from_seat::recorded_seat(&fx.main, &clone).unwrap();
    let (quarantine, got) = crate::ship_from_seat::import_seat_branch(&seat, "feat").unwrap();
    assert_eq!(got, tip);
    assert_eq!(git_ok(&fx.main, &["rev-parse", &quarantine]), tip);
    assert!(!ref_exists(&fx.main, "refs/heads/feat"));
    assert!(!sentinel.exists(), "a seat hook ran");
    let report = config_hooks_report(&fx.main, &clone).join("\n");
    assert!(report.contains("core.hookspath"), "{report}");
    assert!(report.contains("pre-push"), "{report}");
}

/// A leased seat clone on `branch` with one committed change titled
/// `subject` (hooks off); returns the clone and its tip.
pub(super) fn seat_with_commit(
    fx: &Fixture,
    name: &str,
    id: &str,
    branch: &str,
    subject: &str,
) -> (PathBuf, String) {
    let clone = super::s4_host_git_tests::leased_clone_on(fx, name, id, branch);
    git_ok(&clone, &["config", "user.name", "Seat"]);
    git_ok(&clone, &["config", "user.email", "seat@example.com"]);
    std::fs::write(clone.join(format!("{name}.txt")), "seat\n").unwrap();
    git_ok(&clone, &["add", "."]);
    git_ok(
        &clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            subject,
            "-m",
            "The seat's change.",
        ],
    );
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    (clone, tip)
}

/// The handler's bundle step without bwrap: test git bundles the branch in
/// the clone against main's `origin/main`.
pub(crate) fn test_bundle(main: &Path, clone: &Path, branch: &str) -> anyhow::Result<Vec<u8>> {
    let base = git_ok(main, &["rev-parse", "origin/main"]);
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(clone)
        .args(["bundle", "create", "-", &format!("refs/heads/{branch}")])
        .args(["--not", &base])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

/// The handler's commit step for a run without `--commit-pending`: never
/// reached.
// trace:TASK-2712 | ai:claude
pub(crate) fn no_commit(_: &Path, _: &Path, _: &str, _: &str) -> anyhow::Result<Option<String>> {
    panic!("the commit step ran without --commit-pending")
}

pub(crate) fn opts(
    clone: &Path,
    dry_run: bool,
    no_pr: bool,
) -> crate::ship_from_seat::FromSeatOptions {
    crate::ship_from_seat::FromSeatOptions {
        clone: clone.to_path_buf(),
        spec: Some("BUG-1".into()),
        no_pr,
        dry_run,
        commit_pending: None,
    }
}

/// Whether bwrap can create an unprivileged sandbox here. When it cannot,
/// the caller skips, unless `AIDA_REQUIRE_BWRAP_LIVE` is set.
// trace:TASK-2712 | ai:claude
#[cfg(target_os = "linux")]
pub(crate) fn bwrap_live_or_skip() -> bool {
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
    }
    live
}

/// Every seat-import quarantine ref in `repo`.
fn import_refs(repo: &Path) -> String {
    git_ok(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            crate::ship_from_seat::QUARANTINE_PREFIX,
        ],
    )
}

// trace:BUG-2618 | ai:codex
#[test]
fn bug2618_from_seat_guard_refusal_cleans_only_its_import() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(
        &fx,
        "protected",
        "c0ffee261807",
        "seat-protected",
        "fix: protected publication (BUG-1)",
    );
    let sibling = "refs/aida/seat-import/sibling";
    let sibling_tip = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    git_ok(&fx.main, &["update-ref", sibling, &sibling_tip]);
    let config = crate::config_path_for_project(&fx.main);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    // A policy read refusal exercises the real guard at the push boundary
    // without needing live forge access.
    std::fs::write(&config, "[pr-head]\nprotect = 'invalid'\n").unwrap();
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("forge reached after guard refusal"),
        after_open: &|_, _| panic!("PR opened after guard refusal"),
    };
    let err =
        crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, true), &deps).unwrap_err();
    assert!(format!("{err:#}").contains("pr-head.protect must be a boolean"));
    assert!(!ref_exists(&fx.origin, "refs/heads/seat-protected"));
    assert_eq!(import_refs(&fx.main), sibling);
    assert_eq!(git_ok(&fx.main, &["rev-parse", sibling]), sibling_tip);
}

/// Every ref in `repo` with its object.
fn all_refs(repo: &Path) -> String {
    git_ok(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])
}

/// Ruling items 3–5: `--dry-run` imports nothing; a real run pushes the
/// quarantined commit to the LEASE's branch on origin, deletes the
/// quarantine ref, and opens the PR with the "published from seat" note.
// trace:STORY-b6b1278890774ef993d2ebc327862470-563.ac897346 | ai:codex
#[test]
fn bug_home_038_from_seat_handler_pushes_lease_branch_and_opens_pr_with_fast_gate_receipt() {
    let fx = fixture();
    let (clone, tip) = seat_with_commit(
        &fx,
        "publish",
        "c0ffee038007",
        "seat-feat",
        "fix: seat change (BUG-1)",
    );
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let opened_for = std::cell::RefCell::new(Vec::<String>::new());
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, branch| opened_for.borrow_mut().push(branch.to_string()),
    };

    // Operator recovery must work even with a pending receipt from an old lane.
    crate::lane_fast_gate::begin(&fx.main, "seat-feat").unwrap();
    let before = all_refs(&fx.main);
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, true, false), &deps).unwrap();
    assert_eq!(all_refs(&fx.main), before, "a dry run changed main's refs");
    assert!(!ref_exists(&fx.origin, "refs/heads/seat-feat"));
    assert!(forge.opened.lock().unwrap().is_empty());

    crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps).unwrap();
    assert_eq!(
        git_ok(&fx.origin, &["rev-parse", "refs/heads/seat-feat"]),
        tip
    );
    assert_eq!(
        import_refs(&fx.main),
        "",
        "the quarantine ref outlived the push"
    );
    let opened = forge.opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].branch, "seat-feat");
    assert_eq!(opened[0].title, "fix: seat change (BUG-1)");
    assert!(
        opened[0].body.contains("Published from seat"),
        "{}",
        opened[0].body
    );
    assert!(
        opened[0].body.contains("The seat's change."),
        "{}",
        opened[0].body
    );
    assert_eq!(*opened_for.borrow(), vec!["seat-feat".to_string()]);
}

/// A title naming a spec the branch skips warns, then opens unchanged.
// trace:BUG-2826 | ai:claude
#[test]
fn bug_2826_seat_pr_warns_before_opening_on_a_title_mismatch() {
    let fx = fixture();
    let title = "fix: seat change (BUG-1)";
    let (clone, _) = seat_with_commit(&fx, "warn", "c0ffee282601", "bug-2-seat", title);
    let mut store = aida_core::RequirementsStore::new();
    for id in ["BUG-1", "BUG-2"] {
        let mut r = aida_core::Requirement::new(format!("{id} title"), String::new());
        r.spec_id = Some(id.into());
        store.requirements.push(r);
    }
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, usize)>::new()));
    let (log, opened) = (seen.clone(), forge.opened.clone());
    crate::trailer_coverage::WARNED.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |w: &str| {
            log.borrow_mut()
                .push((w.to_string(), opened.lock().unwrap().len()))
        }))
    });
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()),
        after_open: &|_, _| {},
    };
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps).unwrap();
    let opened = forge.opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].title, title);
    let seen = seen.borrow();
    assert!(
        seen.len() == 1 && seen[0].0.contains("names BUG-1"),
        "{seen:?}"
    );
    assert_eq!(seen[0].1, 0, "the warning printed after the PR opened");
}

// trace:BUG-2604 | ai:codex
#[test]
fn bug_2604_seat_publication_selects_track_base() {
    for (track, base) in [
        (None, "main"),
        (Some("main"), "main"),
        (Some("integration"), "integration"),
    ] {
        let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_TRACK", track)]);
        let fx = fixture();
        let (clone, _) = seat_with_commit(
            &fx,
            "track-base",
            "c0ffee260400",
            "seat-track-base",
            "fix: select publication base (BUG-1)",
        );
        let forge = crate::forge::fake::RecordingForge {
            opens_as: Some(77),
            ..crate::forge::fake::RecordingForge::new()
        };
        crate::ship_from_seat::run_from(
            &fx.main,
            opts(&clone, false, false),
            &crate::ship_from_seat::Deps {
                bundle: &test_bundle,
                commit: &no_commit,
                forge: &|_| Box::new(forge.clone()),
                after_open: &|_, _| {},
            },
        )
        .unwrap();
        let opened = forge.opened.lock().unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].base, base, "track {track:?}");
    }
}

/// TASK-2712 (the advisor's N3 fallback): a native Codex lane cannot commit
/// in its own sandbox, so `aida ship` inside its seat refuses with the
/// host-commit recovery, and `--commit-pending` in a dry run commits nothing.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_native_seat_ship_refuses_with_host_commit_recovery() {
    let fx = fixture();
    let (clone, tip) = seat_with_commit(
        &fx,
        "nativedry",
        "c0ffee271202",
        "native-dry",
        "fix: native codex seat (BUG-1)",
    );
    let err = crate::codex_native_sandbox::refuse_native_publication(Some("native"), &clone)
        .unwrap_err()
        .to_string();
    assert!(err.contains("--commit-pending"), "{err}");
    assert!(err.contains("--from-seat"), "{err}");
    assert!(err.contains("untouched"), "{err}");
    crate::codex_native_sandbox::refuse_native_publication(None, &clone).unwrap();

    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("forge reached in a dry run"),
        after_open: &|_, _| {},
    };
    let mut dry = opts(&clone, true, false);
    dry.commit_pending = Some("fix: more (BUG-1)".into());
    crate::ship_from_seat::run_from(&fx.main, dry, &deps).unwrap();
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), tip);
}

/// TASK-2712 N2/N4 with the advisor's N3 fallback, end to end where bwrap
/// runs: a native Codex seat leaves its work uncommitted; `ship --from-seat
/// --commit-pending` commits it host-side in AIDA's own sandbox (hooks off,
/// the host's identity, the lease's branch only), then the unchanged
/// publication pushes exactly that commit to a fake origin and opens the PR
/// on a fake forge. Hooks the seat planted (in `.git/hooks` and through
/// `core.hooksPath`) never run. A seat on another branch is refused with
/// nothing committed.
// trace:TASK-2712 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2712_native_codex_seat_commit_ships_from_seat_without_seat_hooks() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone =
        super::s4_host_git_tests::leased_clone_on(&fx, "native", "c0ffee271201", "native-feat");
    git_ok(&fx.main, &["config", "user.name", "Host Operator"]);
    git_ok(&fx.main, &["config", "user.email", "host@example.com"]);
    git_ok(&clone, &["config", "user.name", "Seat Forged"]);
    git_ok(&clone, &["config", "user.email", "forged@example.com"]);
    let sentinel = fx.root.join("hook-ran");
    plant_hooks(&clone, &sentinel, &fx.root);
    std::fs::write(clone.join("native.txt"), "native seat\n").unwrap();
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    // trace:BUG-2493 | ai:codex
    let message =
        "fix: native codex seat (BUG-1)\n\n# Body stays verbatim  \n\nHelp-Golden: unchanged\n\n";

    // A seat that moved off its lease's branch is refused; nothing commits.
    git_ok(&clone, &["checkout", "-q", "-b", "elsewhere"]);
    let err = crate::seat_clone::commit_pending(&fx.main, &clone, "native-feat", message)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not its lease's branch"), "{err}");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
    git_ok(&clone, &["checkout", "-q", "native-feat"]);

    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(88),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &crate::seat_clone::commit_pending,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| {},
    };
    let mut run = opts(&clone, false, false);
    run.commit_pending = Some(message.into());
    crate::ship_from_seat::run_from(&fx.main, run, &deps).unwrap();

    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_ne!(tip, base, "the host committed nothing");
    assert_eq!(
        git_ok(&fx.origin, &["rev-parse", "refs/heads/native-feat"]),
        tip,
        "the pushed commit is the one the host made in the seat, byte for byte"
    );
    assert_eq!(
        git_ok(&clone, &["log", "-1", "--format=%an <%ae>|%cn <%ce>|%s"]),
        "Host Operator <host@example.com>|Host Operator <host@example.com>|fix: native codex seat (BUG-1)",
        "the host's identity, never the seat's"
    );
    assert_eq!(
        git_ok(&clone, &["show", "--format=", "--name-only", "HEAD"]),
        "native.txt"
    );
    assert_eq!(git_ok(&clone, &["status", "--porcelain"]), "");
    let opened = forge.opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].title, message.lines().next().unwrap());
    // Read the object directly: git_ok trims whitespace and would conceal
    // cleanup of the body or its final blank line.
    // trace:BUG-2493 | ai:codex
    let object = crate::test_git::git_command()
        .args(["cat-file", "commit", "HEAD"])
        .current_dir(&clone)
        .output()
        .unwrap();
    assert!(object.status.success());
    let object = String::from_utf8(object.stdout).unwrap();
    assert_eq!(object.split_once("\n\n").unwrap().1, message);
    assert!(
        !sentinel.exists(),
        "a seat hook ran: {}",
        std::fs::read_to_string(&sentinel).unwrap_or_default()
    );

    // Nothing pending: the commit step is a no-op.
    assert_eq!(
        crate::seat_clone::commit_pending(&fx.main, &clone, "native-feat", message).unwrap(),
        None
    );
}

/// A leased seat clone on `branch` with one uncommitted file (the shape a
/// native Codex lane leaves behind).
// trace:TASK-2712 | ai:claude
pub(crate) fn seat_with_pending(fx: &Fixture, name: &str, id: &str, branch: &str) -> PathBuf {
    let clone = super::s4_host_git_tests::leased_clone_on(fx, name, id, branch);
    std::fs::write(clone.join(format!("{name}.txt")), "pending\n").unwrap();
    clone
}

// trace:TASK-2902 | ai:codex
pub(crate) fn seat_with_publication_pending(
    fx: &Fixture,
    name: &str,
    id: &str,
    branch: &str,
) -> PathBuf {
    let clone = seat_with_pending(fx, name, id, branch);
    // trace:TASK-2902 | ai:codex — use a live spec belonging to this lease.
    let lease_path = crate::lease_path(&fx.main, id);
    let lease = std::fs::read_to_string(&lease_path)
        .unwrap()
        .replace("scope = \"TASK-2053\"", "scope = \"BUG-1\"");
    std::fs::write(lease_path, lease).unwrap();
    let mut store = aida_core::RequirementsStore::new();
    store
        .requirements
        .push(title_spec("Repair seat publication"));
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    clone
}

// trace:BUG-2756 | ai:codex
#[test]
fn bug_2756_snapshot_warning_is_recorded_on_leased_spec() {
    let fx = fixture();
    let lane = "c0ffee002756";
    // trace:TASK-3887 | ai:codex
    let clone = seat_with_publication_pending(&fx, "snapshot-warning", lane, "feat");
    let golden = "aida-cli-lib/src/tests/golden/cli_help_snapshot.txt";
    std::fs::create_dir_all(clone.join(golden).parent().unwrap()).unwrap();
    std::fs::write(clone.join(golden), "resolved help\n").unwrap();
    git_ok(&clone, &["config", "user.name", "Seat"]);
    git_ok(&clone, &["config", "user.email", "seat@example.com"]);
    git_ok(&clone, &["add", golden]);
    // Exercise the fixture commit without access to an operator's Git identity.
    let commit = crate::test_git::git_command()
        .current_dir(&clone)
        .env_clear()
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.useConfigOnly=true",
            "commit",
            "-qm",
            "fixture golden",
        ])
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            include_str!("../../../scripts/repair-generated.py"),
            "HEAD",
            "publish",
        ])
        .current_dir(&clone)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(75), "{stderr}");
    assert!(stderr.contains("could not find `Cargo.toml`"), "{stderr}");
    let warning =
        crate::seat_clone::record_snapshot_warning(&fx.main, lane, &output.stderr).unwrap();
    assert!(warning.contains("could not find `Cargo.toml`"));
    let store = crate::lane_recovery::storage_for(&fx.main)
        .unwrap()
        .load()
        .unwrap();
    assert_eq!(
        store
            .get_requirement_by_spec_id("BUG-1")
            .unwrap()
            .comments
            .last()
            .unwrap()
            .content,
        warning
    );
}

/// A commit step that must never run.
// trace:TASK-2712 | ai:claude
fn commit_never(_: &Path, _: &Path, _: &str, _: &str) -> anyhow::Result<Option<String>> {
    panic!("the commit step ran although a refusal was due")
}

/// A commit step without bwrap: test git commits the clone's pending work
/// (hooks off) with the host's message, as the sandboxed commit would.
// trace:TASK-2712 | ai:claude
pub(crate) fn test_commit(
    _: &Path,
    clone: &Path,
    branch: &str,
    message: &str,
) -> anyhow::Result<Option<String>> {
    assert_eq!(
        git_ok(clone, &["symbolic-ref", "--short", "HEAD"]),
        branch,
        "committed on the lease's branch"
    );
    if git_ok(clone, &["status", "--porcelain"]).is_empty() {
        return Ok(None);
    }
    git_ok(clone, &["add", "-A"]);
    git_ok(
        clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Host",
            "-c",
            "user.email=host@example.com",
            "commit",
            "--cleanup=verbatim",
            "-qm",
            message,
        ],
    );
    Ok(Some(git_ok(clone, &["rev-parse", "HEAD"])))
}

/// Advisor F3: `--commit-pending` validates the message's trailer and the
/// explicit spec BEFORE it commits, in a real run and in a dry run alike, so
/// a refused message leaves nothing committed and the seat is not stuck.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_commit_pending_refuses_a_bad_message_before_committing() {
    let fx = fixture();
    let clone = seat_with_pending(&fx, "badmsg", "c0ffee271210", "bad-msg");
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let deps = crate::ship_from_seat::Deps {
        bundle: &|_, _, _| panic!("bundled after a refused message"),
        commit: &commit_never,
        forge: &|_| panic!("forge reached after a refused message"),
        after_open: &|_, _| {},
    };
    for dry_run in [false, true] {
        // No trailer at all.
        let mut run = opts(&clone, dry_run, false);
        run.commit_pending = Some("fix: no trailer".into());
        let err = format!(
            "{:#}",
            crate::ship_from_seat::run_from(&fx.main, run, &deps).unwrap_err()
        );
        assert!(err.contains("trailer"), "{err}");
        assert!(err.contains("Nothing was committed"), "{err}");
        // A trailer naming another spec than the explicit one.
        let mut run = opts(&clone, dry_run, false);
        run.commit_pending = Some("fix: other (BUG-2)".into());
        let err = format!(
            "{:#}",
            crate::ship_from_seat::run_from(&fx.main, run, &deps).unwrap_err()
        );
        assert!(err.contains("BUG-1"), "{err}");
        assert!(err.contains("Nothing was committed"), "{err}");
    }
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
    assert!(!git_ok(&clone, &["status", "--porcelain"]).is_empty());
    // A good message passes the checks; the dry run still commits nothing.
    let mut run = opts(&clone, true, false);
    run.commit_pending = Some("fix: pending (BUG-1)".into());
    let dry_deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &commit_never,
        forge: &|_| panic!("forge reached in a dry run"),
        after_open: &|_, _| {},
    };
    // The bundle of a branch with no new commit is refused after the
    // checks; the point is that the commit step never ran.
    let _ = crate::ship_from_seat::run_from(&fx.main, run, &dry_deps);
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
}

/// Advisor F6: every refusal of the host commit channel fires before git
/// touches the clone: a path with no `clone` lease, another checkout's
/// directory, a symbolic link to a recorded clone, an ended lease, and a
/// lease whose worker is another live process. The commit step never runs.
// trace:TASK-2712 | ai:claude
#[cfg(unix)]
#[test]
fn task_2712_commit_pending_refusals_commit_nothing() {
    let fx = fixture();
    let message = "fix: pending (BUG-1)";
    let refused = |clone: &Path, want: &str| {
        let err = format!(
            "{:#}",
            crate::ship_from_seat::commit_seat_pending(
                &fx.main,
                clone,
                Some("BUG-1"),
                message,
                &commit_never
            )
            .unwrap_err()
        );
        assert!(err.contains(want), "{}: {err}", clone.display());
    };

    // Not host-recorded: an `aida-seat-*` clone without a lease, and a
    // foreign directory.
    let forged = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-forged2712"));
    create(&fx.main, &forged, "forged", "origin/main").unwrap();
    std::fs::write(forged.join("x.txt"), "x\n").unwrap();
    refused(&forged, "not a seat clone this checkout recorded");
    refused(&fx.origin, "not a seat clone this checkout recorded");

    // A symbolic link to a recorded clone.
    let clone = seat_with_pending(&fx, "linked", "c0ffee271211", "linked");
    let link = fx.root.join("seat-link");
    std::os::unix::fs::symlink(&clone, &link).unwrap();
    refused(&link, "symbolic link");

    // A lease held by another live process (a competing owner).
    let lease = crate::lease_path(&fx.main, "c0ffee271211");
    let text = std::fs::read_to_string(&lease).unwrap();
    let mut owner = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let start = aida_core::liveness::process_start_identity(owner.id()).unwrap();
    std::fs::write(
        &lease,
        format!(
            "{text}active_pid = {}\nactive_pid_start_time = {}\n",
            owner.id(),
            aida_core::toml_quote::toml_string(&start)
        ),
    )
    .unwrap();
    refused(&clone, "held by live process");
    let _ = owner.kill();
    let _ = owner.wait();
    // Once that owner is gone, the same lease no longer refuses.
    assert!(crate::ship_from_seat::pending_commit_preflight(
        &fx.main,
        &clone,
        Some("BUG-1"),
        message
    )
    .is_ok());

    // An ended lease no longer vouches for the clone.
    std::fs::remove_file(&lease).unwrap();
    refused(&clone, "not a seat clone this checkout recorded");
    assert!(!git_ok(&clone, &["status", "--porcelain"]).is_empty());
}

/// Advisor F6: a clone path replaced (or swapped for a symbolic link) after
/// it was checked is refused by the identity pin the commit re-checks.
// trace:TASK-2712 | ai:claude
#[cfg(unix)]
#[test]
fn task_2712_replaced_clone_path_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("aida-seat-x");
    std::fs::create_dir(&dir).unwrap();
    let pinned = crate::seat_clone::dir_identity(&dir).unwrap();
    crate::seat_clone::ensure_dir_identity(&dir, pinned).unwrap();
    std::fs::rename(&dir, tmp.path().join("moved")).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let err = crate::seat_clone::ensure_dir_identity(&dir, pinned)
        .unwrap_err()
        .to_string();
    assert!(err.contains("replaced"), "{err}");
    std::fs::remove_dir(&dir).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("moved"), &dir).unwrap();
    let err = crate::seat_clone::ensure_dir_identity(&dir, pinned)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a directory"), "{err}");
}

/// Advisor F6: the commit sandbox fails LOUDLY when it cannot find exactly
/// one read-only bind of the clone to make writable, instead of running
/// with the clone silently read-only.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_commit_sandbox_bind_miss_fails_loudly() {
    let clone = Path::new("/seats/aida-seat-x");
    let os = |v: &[&str]| -> Vec<std::ffi::OsString> {
        v.iter().map(|s| std::ffi::OsString::from(*s)).collect()
    };
    let ok = crate::seat_clone::writable_clone_bind(
        os(&[
            "--ro-bind",
            "/",
            "/",
            "--ro-bind",
            "/seats/aida-seat-x",
            "/seats/aida-seat-x",
        ]),
        clone,
    )
    .unwrap();
    assert_eq!(ok[3], "--bind");
    assert_eq!(ok[0], "--ro-bind");
    for args in [
        os(&["--ro-bind", "/", "/"]),
        os(&[
            "--ro-bind",
            "/seats/aida-seat-x",
            "/seats/aida-seat-x",
            "--ro-bind",
            "/seats/aida-seat-x",
            "/seats/aida-seat-x",
        ]),
    ] {
        let err = crate::seat_clone::writable_clone_bind(args, clone)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot make the clone writable"), "{err}");
    }
    // The production commit sandbox does find its bind.
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("aida-seat-y");
    let main = tmp.path().join("main");
    std::fs::create_dir_all(real.join(".git")).unwrap();
    std::fs::create_dir_all(main.join(".git")).unwrap();
    let args =
        crate::seat_clone::commit_sandbox_args(&real, &main, &[], &tmp.path().join("cfg"), &[])
            .unwrap();
    let real_os = real.as_os_str();
    assert!(args
        .windows(3)
        .any(|w| w[0] == "--bind" && w[1] == *real_os && w[2] == *real_os));
}

/// Advisor F6: a main checkout without the host's `user.name`/`user.email`
/// is refused before any sandbox runs; nothing is committed.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_commit_pending_without_host_identity_commits_nothing() {
    let fx = fixture();
    let clone = seat_with_pending(&fx, "noident", "c0ffee271212", "no-ident");
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let _global = crate::test_env::EnvVarsGuard::set(&[
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]);
    for key in ["user.name", "user.email"] {
        let _ = crate::test_git::git_command()
            .arg("-C")
            .arg(&fx.main)
            .args(["config", "--unset-all", key])
            .output();
    }
    let err = crate::seat_clone::commit_pending(&fx.main, &clone, "no-ident", "fix: x (BUG-1)")
        .unwrap_err()
        .to_string();
    assert!(err.contains("user.name"), "{err}");
    assert!(err.contains("nothing was committed"), "{err}");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
}

/// Advisor F6, where bwrap runs: `git add` succeeds, then the commit fails
/// (the branch's ref cannot be written); the index is restored to its prior
/// tree, so nothing is left staged, and the working tree keeps the work.
// trace:TASK-2712 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2712_failed_commit_after_add_restores_the_index() {
    use std::os::unix::fs::PermissionsExt as _;
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone = seat_with_pending(&fx, "restore", "c0ffee271213", "restore");
    git_ok(&fx.main, &["config", "user.name", "Host Operator"]);
    git_ok(&fx.main, &["config", "user.email", "host@example.com"]);
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let heads = clone.join(".git/refs/heads");
    std::fs::set_permissions(&heads, std::fs::Permissions::from_mode(0o555)).unwrap();
    let logs = clone.join(".git/logs/refs/heads");
    if logs.is_dir() {
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let result =
        crate::seat_clone::commit_pending(&fx.main, &clone, "restore", "fix: restore (BUG-1)");
    for locked_dir in [&heads, &logs].into_iter().filter(|dir| dir.is_dir()) {
        crate::test_exec::mark_executable(&locked_dir);
    }
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains("could not commit"), "{err}");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
    assert_eq!(
        git_ok(&clone, &["diff", "--cached", "--name-only"]),
        "",
        "the index was left staged"
    );
    assert!(clone.join("restore.txt").exists(), "the work is kept");
}

/// Advisor F1: the lane's own post-exit step commits what a native child
/// left pending in its seat clone, with the spec's trailer, through the
/// commit step; a tree that is not a recorded seat clone is left alone, and
/// a clean seat commits nothing.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_lane_post_exit_commits_pending_seat_work() {
    use crate::ship_from_seat::{post_exit_commit, post_exit_message, PostExitCommit};
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "postexit", "c0ffee271214", "post-exit");
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let outcome = post_exit_commit(&fx.main, &clone, "BUG-1", "lane-7", true, &test_commit);
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_ne!(tip, base, "the host made no commit");
    assert_eq!(outcome, PostExitCommit::Committed(tip));
    let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
    assert_eq!(
        subject,
        post_exit_message(
            crate::load_store_for_lookup(&fx.main)
                .as_ref()
                .and_then(|store| store.get_requirement_by_spec_id("BUG-1")),
            "BUG-1",
            "lane-7",
            true
        )
        .unwrap()
    );
    assert!(subject.ends_with("(BUG-1)"), "{subject}");
    assert_eq!(git_ok(&clone, &["status", "--porcelain"]), "");
    // Nothing pending now.
    assert_eq!(
        post_exit_commit(&fx.main, &clone, "BUG-1", "lane-7", true, &test_commit),
        PostExitCommit::Clean
    );
    // Not a seat clone: untouched, the commit step never runs.
    assert_eq!(
        post_exit_commit(&fx.main, &fx.main, "BUG-1", "lane-7", true, &commit_never),
        PostExitCommit::NotASeat
    );
}

/// Advisor F4: the leftovers of a lane whose child did NOT exit cleanly are
/// salvage: committed with `(Refs SPEC)`, never a completing trailer.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_post_exit_salvage_after_failed_exit_uses_refs_trailer() {
    use crate::ship_from_seat::{post_exit_commit, post_exit_message, PostExitCommit};
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "salvage", "c0ffee271216", "salvage");
    let outcome = post_exit_commit(&fx.main, &clone, "BUG-1", "lane-9", false, &test_commit);
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_eq!(outcome, PostExitCommit::Committed(tip));
    let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
    assert_eq!(
        subject,
        post_exit_message(None, "BUG-1", "lane-9", false).unwrap()
    );
    assert!(subject.ends_with("(Refs BUG-1)"), "{subject}");
    assert!(!subject.contains(" (BUG-1)"), "{subject}");
}

/// Origin-scoped native lanes must publish canonical trailers even when HOME
/// aliases are installed. Exercise both completion and failed-exit salvage,
/// with and without an agreed display ID, through the real trailer guard/push.
// trace:BUG-2459 | ai:codex
#[test]
fn bug_2459_post_exit_origin_scope_publishes_without_home_alias_trailers() {
    use crate::ship_from_seat::{post_exit_commit, PostExitCommit};
    use aida_core::node_alias::{install_for_thread, NodeAliasBinding, NodeAliasMap};
    let node = "b6b1278890774ef993d2ebc327862470";
    let origin = format!("BUG-{node}-225");
    let _aliases = install_for_thread(NodeAliasMap {
        bindings: vec![NodeAliasBinding {
            label: "HOME".into(),
            node: node.into(),
            retired: false,
        }],
        ..Default::default()
    });
    assert_eq!(
        aida_core::node_alias::display_spec_id(&origin),
        "BUG-HOME-225"
    );
    for agreed in [Some("BUG-2459"), None] {
        for clean_exit in [true, false] {
            let fx = fixture();
            let clone = seat_with_pending(&fx, "alias", "c0ffee245900", "alias-publish");
            let lease = crate::lease_path(&fx.main, "c0ffee245900");
            let text = std::fs::read_to_string(&lease).unwrap();
            std::fs::write(&lease, text.replace("TASK-2053", &origin)).unwrap();
            let mut req = title_spec("Publish native lane work");
            req.spec_id = Some(origin.clone());
            req.agreed_id = agreed.map(str::to_string);
            let mut store = aida_core::RequirementsStore::new();
            store.requirements.push(req);
            aida_core::Storage::new(fx.main.join("requirements.yaml"))
                .save(&store)
                .unwrap();
            let outcome = post_exit_commit(
                &fx.main,
                &clone,
                &origin,
                "lane-alias",
                clean_exit,
                &test_commit,
            );
            let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
            assert_eq!(outcome, PostExitCommit::Committed(tip.clone()));
            let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
            let id = agreed.unwrap_or(&origin);
            let trailer = if clean_exit {
                format!("({id})")
            } else {
                format!("(Refs {id})")
            };
            assert!(subject.ends_with(&trailer), "{subject}");
            // trace:BUG-2461 | ai:codex
            if clean_exit {
                assert!(subject.starts_with("[AI:codex] fix("), "{subject}");
                assert!(
                    subject.ends_with(&format!(": Publish native lane work {trailer}")),
                    "{subject}"
                );
            }
            assert!(!subject.contains("HOME"), "{subject}");
            let mut options = opts(&clone, false, false);
            options.spec = Some(origin.clone());
            let forge = crate::forge::fake::RecordingForge {
                opens_as: Some(77),
                ..crate::forge::fake::RecordingForge::new()
            };
            crate::ship_from_seat::run_from(
                &fx.main,
                options,
                &crate::ship_from_seat::Deps {
                    bundle: &test_bundle,
                    commit: &no_commit,
                    forge: &|_| Box::new(forge.clone()),
                    after_open: &|_, _| {},
                },
            )
            .unwrap();
            assert_eq!(
                git_ok(&fx.origin, &["rev-parse", "refs/heads/alias-publish"]),
                tip
            );
            // trace:BUG-2461 | ai:codex
            assert_eq!(forge.opened.lock().unwrap()[0].title, subject);
            assert!(import_refs(&fx.main).is_empty());
        }
    }
}

/// Advisor F5: the index is rolled back only while HEAD has not moved.
// trace:TASK-2712 | ai:claude
#[test]
fn task_2712_index_restore_only_while_head_unmoved() {
    use crate::seat_clone::index_restore_allowed;
    assert!(index_restore_allowed(Some("abc"), Some("abc")));
    assert!(
        !index_restore_allowed(Some("abc"), Some("def")),
        "commit landed"
    );
    assert!(
        !index_restore_allowed(Some("abc"), None),
        "HEAD unreadable now"
    );
    assert!(
        !index_restore_allowed(None, Some("abc")),
        "HEAD unknown before"
    );
    assert!(!index_restore_allowed(None, None));
}

/// Advisor F1 end to end where bwrap runs: the post-exit step with the
/// production commit (AIDA's own sandbox, hooks off, the host's identity).
// trace:TASK-2712 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2712_lane_post_exit_commit_runs_the_sandboxed_host_commit() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "postlive", "c0ffee271215", "post-live");
    git_ok(&fx.main, &["config", "user.name", "Host Operator"]);
    git_ok(&fx.main, &["config", "user.email", "host@example.com"]);
    let sentinel = fx.root.join("hook-ran");
    plant_hooks(&clone, &sentinel, &fx.root);
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let outcome = crate::ship_from_seat::post_exit_commit(
        &fx.main,
        &clone,
        "BUG-1",
        "lane-8",
        true,
        &crate::seat_clone::commit_pending,
    );
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_ne!(tip, base, "{outcome:?}");
    assert_eq!(
        outcome,
        crate::ship_from_seat::PostExitCommit::Committed(tip)
    );
    assert_eq!(
        git_ok(&clone, &["log", "-1", "--format=%an <%ae>"]),
        "Host Operator <host@example.com>"
    );
    assert!(!sentinel.exists(), "a seat hook ran");
}

/// Review finding 2: a failed open-PR lookup after the push is reported as
/// an error, and no (possibly duplicate) PR is opened.
#[test]
fn bug_home_038_from_seat_failed_pr_lookup_opens_no_pr() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(
        &fx,
        "lookup",
        "c0ffee03800b",
        "seat-lookup",
        "fix: seat change (BUG-1)",
    );
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(78),
        open_for_branch: crate::forge::ChangeLookup::Unreachable("connection reset".into()),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| panic!("after_open ran without an open PR"),
    };
    let err = crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps)
        .unwrap_err()
        .to_string();
    assert!(err.contains("connection reset"), "{err}");
    assert!(err.contains("no PR was opened"), "{err}");
    assert!(forge.opened.lock().unwrap().is_empty(), "a PR was opened");
}

/// BUG-2811 AC1: a transient branch lookup is retried a bounded number of
/// times, then refused; it is never taken as a confirmed absence. One
/// transient failure followed by a confirmed absence still opens the PR.
// trace:BUG-2811 | ai:claude
#[test]
fn bug_2811_transient_branch_lookup_is_retried_then_refused() {
    use crate::forge::ChangeLookup::{CliFailed, Unreachable};
    for (script, opens) in [
        (
            vec![
                Unreachable("connection reset".into()),
                CliFailed("HTTP 502".into()),
                Unreachable("timeout".into()),
            ],
            false,
        ),
        (vec![Unreachable("connection reset".into())], true),
    ] {
        let fx = fixture();
        let (clone, _) = seat_with_commit(
            &fx,
            "retry",
            "c0ffee281101",
            "seat-retry",
            "fix: seat change (BUG-1)",
        );
        let forge = crate::forge::fake::RecordingForge {
            opens_as: Some(79),
            ..crate::forge::fake::RecordingForge::new()
        };
        forge.branch_lookups.lock().unwrap().extend(script);
        let deps = crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
            after_open: &|_, _| {},
        };
        let result = crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps);
        assert!(
            forge.branch_lookups.lock().unwrap().is_empty(),
            "the lookup was not retried"
        );
        let opened = forge.opened.lock().unwrap().len();
        if opens {
            result.unwrap();
            assert_eq!(opened, 1, "a confirmed absence after a retry opens the PR");
        } else {
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("the forge is unreachable: timeout"), "{err}");
            assert!(err.contains("no PR was opened"), "{err}");
            assert_eq!(opened, 0, "a transient lookup was taken as absence");
        }
    }
}

/// BUG-2811 AC2: the seat merged a base commit the host's `origin/main`
/// tracking ref has not fetched yet. That inherited commit names a spec the
/// host store lacks; the host fetches the base before the trailer walk, so
/// only the seat's own commit is checked and the publish succeeds.
// trace:BUG-2811 | ai:claude
#[test]
fn bug_2811_trailer_walk_fetches_a_stale_base_first() {
    let fx = fixture();
    let mut store = aida_core::RequirementsStore::new();
    let mut r = aida_core::Requirement::new("BUG-1 title".into(), String::new());
    r.spec_id = Some("BUG-1".into());
    store.requirements.push(r);
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let clone =
        super::s4_host_git_tests::leased_clone_on(&fx, "stale", "c0ffee281102", "seat-stale");
    for (key, value) in [("user.name", "Seat"), ("user.email", "seat@example.com")] {
        git_ok(&clone, &["config", key, value]);
    }
    let commit = |file: &str, subject: &str| {
        std::fs::write(clone.join(file), "seat\n").unwrap();
        git_ok(&clone, &["add", "."]);
        let args = ["-c", "core.hooksPath=/dev/null", "commit", "-qm", subject];
        git_ok(&clone, &args);
    };
    // A commit another lane landed on origin's main; the host has not fetched it.
    commit("landed.txt", "feat: landed elsewhere (BUG-404)");
    let origin = fx.origin.to_str().unwrap();
    git_ok(&clone, &["push", "-q", origin, "HEAD:refs/heads/main"]);
    let stale = git_ok(&fx.main, &["rev-parse", "origin/main"]);
    commit("own.txt", "fix: seat change (BUG-1)");
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(80),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| {},
    };
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps).unwrap();
    assert_eq!(forge.opened.lock().unwrap().len(), 1);
    assert_ne!(git_ok(&fx.main, &["rev-parse", "origin/main"]), stale);
}

/// BUG-2811 AC2: a base fetch that fails refuses before the trailer walk;
/// the publish never continues on the stale tracking tip.
// trace:BUG-2811 | ai:claude
#[test]
fn bug_2811_failed_base_fetch_refuses() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(
        &fx,
        "nofetch",
        "c0ffee281103",
        "seat-nofetch",
        "fix: seat change (BUG-1)",
    );
    let gone = fx.root.join("gone.git");
    git_ok(
        &fx.main,
        &["remote", "set-url", "origin", gone.to_str().unwrap()],
    );
    let forge = crate::forge::fake::RecordingForge::new();
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| panic!("a PR opened after a failed base fetch"),
    };
    let err = format!(
        "{:#}",
        crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps).unwrap_err()
    );
    assert!(
        err.contains("could not fetch the base origin/main"),
        "{err}"
    );
    assert!(!gone.exists(), "nothing was pushed");
}

/// Review finding 3: an explicit spec the seat's commits do not name is
/// refused before anything is pushed; the named one is accepted.
#[test]
fn bug_home_038_from_seat_explicit_spec_must_match_trailers() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(
        &fx,
        "mismatch",
        "c0ffee03800c",
        "seat-mismatch",
        "fix: seat change (BUG-2)",
    );
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("forge reached despite a spec mismatch"),
        after_open: &|_, _| {},
    };
    let err = crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, true), &deps)
        .unwrap_err()
        .to_string();
    assert!(err.contains("you named BUG-1"), "{err}");
    assert!(err.contains("BUG-2"), "{err}");
    assert!(!ref_exists(&fx.origin, "refs/heads/seat-mismatch"));
    // TASK-138: the refusal after import leaves no quarantine ref.
    assert_eq!(import_refs(&fx.main), "", "the refused import kept its ref");

    let ids = vec!["BUG-2".to_string(), "TASK-7".to_string()];
    crate::ship_from_seat::explicit_spec_check(None, "bug-2", &ids).unwrap();
    crate::ship_from_seat::explicit_spec_check(None, "TASK-7", &ids).unwrap();
    assert!(crate::ship_from_seat::explicit_spec_check(None, "BUG-3", &ids).is_err());
}

/// `--from-seat` run from inside a seat clone is refused before anything.
#[test]
fn bug_home_038_from_seat_inside_a_clone_is_refused() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(&fx, "inside", "c0ffee038008", "inside", "fix: x (BUG-1)");
    let deps = crate::ship_from_seat::Deps {
        bundle: &|_, _, _| panic!("bundled from inside a clone"),
        commit: &no_commit,
        forge: &|_| panic!("forge reached from inside a clone"),
        after_open: &|_, _| {},
    };
    let err = crate::ship_from_seat::run_from(&clone, opts(&clone, false, true), &deps)
        .unwrap_err()
        .to_string();
    assert!(err.contains("runs from the main checkout"), "{err}");
}

/// Ruling item 2: a seat commit with no `(SPEC-ID)` trailer is refused
/// before the push, and (TASK-138) its quarantine ref is deleted; a dead
/// trailer is refused by the STORY-469 check.
#[test]
fn bug_home_038_from_seat_trailer_check_runs_before_push() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(&fx, "bare", "c0ffee038009", "bare", "fix: no trailer");
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("forge reached despite a refused trailer"),
        after_open: &|_, _| {},
    };
    let err = crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, true), &deps)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("carries a `(SPEC-ID)` or `(Refs SPEC-ID)` trailer"),
        "{err}"
    );
    assert!(!ref_exists(&fx.origin, "refs/heads/bare"));
    assert_eq!(import_refs(&fx.main), "", "the refused import kept its ref");

    let base = git_ok(&fx.main, &["rev-parse", "origin/main"]);
    let (clone, _) = seat_with_commit(&fx, "dead", "c0ffee03800a", "dead", "fix: y (BUG-404)");
    let range = format!("{base}..HEAD");
    let err = crate::ship_from_seat::seat_trailer_check(&clone, &range, |_| {
        crate::trace::SpecResolution::Missing
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("BUG-404"), "{err}");
    crate::ship_from_seat::seat_trailer_check(&clone, &range, |_| {
        crate::trace::SpecResolution::Live
    })
    .unwrap();
}

// trace:BUG-2827 | ai:codex
fn staged_status_seat() -> (Fixture, PathBuf) {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "fresh", "c0ffee282703", "fresh");
    test_commit(&fx.main, &clone, "fresh", "fix: seat work (BUG-1)").unwrap();
    (fx, clone)
}

fn publish_staged_status(
    fx: &Fixture,
    clone: &Path,
    reconcile: bool,
    bundle: &dyn Fn(&Path, &Path, &str) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<()> {
    use crate::ship_from_seat::{run_from_with_reconciliation, Deps};
    let deps = Deps {
        bundle,
        commit: &no_commit,
        forge: &|_| panic!("no PR requested"),
        after_open: &|_, _| {},
    };
    run_from_with_reconciliation(&fx.main, opts(clone, false, true), &deps, reconcile, false)
}

use aida_core::RequirementStatus::{self, Approved, Draft, Rejected};

fn assert_staged_rejection(before: RequirementStatus, after: RequirementStatus) {
    let (fx, clone) = staged_status_seat();
    set_bug_1_status(&fx, before);
    let result = publish_staged_status(&fx, &clone, false, &|main, clone, branch| {
        set_bug_1_status(&fx, after.clone());
        test_bundle(main, clone, branch)
    });
    assert!(!ref_exists(&fx.origin, "refs/heads/fresh"), "{result:?}");
    assert!(result.unwrap_err().to_string().contains("rejected"));
}

#[test]
fn bug_2827_staged_status_rejected_during_bundle() {
    assert_staged_rejection(Draft, Rejected);
}

#[test]
fn bug_2827_staged_status_rejected_at_admission() {
    assert_staged_rejection(Rejected, Approved);
}

#[test]
fn bug_2827_staged_status_rejected_during_second_bundle() {
    let (fx, clone) = staged_status_seat();
    let local = git_ok(&clone, &["rev-parse", "HEAD"]);
    let message = "(Refs BUG-1)";
    git_ok(&fx.main, &["commit", "--allow-empty", "-qm", message]);
    let remote = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    git_ok(&fx.main, &["push", "-q", "origin", "HEAD:refs/heads/fresh"]);
    let result = publish_staged_status(&fx, &clone, true, &|main, clone, branch| {
        if git_ok(clone, &["rev-parse", "HEAD"]) != local {
            set_bug_1_status(&fx, Rejected);
        }
        test_bundle(main, clone, branch)
    });
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "fresh"]), remote);
    assert!(format!("{:#}", result.unwrap_err()).contains("rejected"));
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^1"]), local);
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^2"]), remote);
    assert_eq!(import_refs(&fx.main), "");
}

// trace:BUG-2827 | ai:codex
#[test]
fn bug_2827_staged_status_refuses_legacy_fallback() {
    assert_legacy_fallback_refused("distributed");
    assert_legacy_fallback_refused("requirements.yaml");
}

fn assert_legacy_fallback_refused(store_path: &str) {
    let (fx, clone) = staged_status_seat();
    crate::test_env::enroll_synthetic_home(&fx.main).unwrap();
    let yaml = aida_core::Storage::new(fx.main.join("requirements.yaml"));
    let store = yaml.load().unwrap();
    let saved_yaml = fx.main.join("saved.yaml");
    std::fs::rename(yaml.path(), &saved_yaml).unwrap();
    let objects = fx.main.join(store_path).join("objects");
    aida_core::object_store::write_object(&objects, &store.requirements[0]).unwrap();
    let config = fx.main.join(".aida/config.toml");
    std::fs::write(config, format!("store_path = '{store_path}'")).unwrap();
    let result = publish_staged_status(&fx, &clone, false, &|main, clone, branch| {
        std::fs::remove_dir_all(objects.parent().unwrap()).unwrap();
        std::fs::rename(&saved_yaml, yaml.path())?;
        test_bundle(main, clone, branch)
    });
    assert!(!ref_exists(&fx.origin, "refs/heads/fresh"), "{result:?}");
    assert!(result.unwrap_err().to_string().contains("store changed"));
}

// trace:BUG-2827 | ai:codex
#[test]
fn bug_2827_unreadable_store_real_path_refuses_publication() {
    use crate::gate::dispatch_deps::STORE_REAL_PATH_ERROR;
    for (at_admission, diagnostic) in [(true, "real path is unreadable"), (false, "store changed")]
    {
        let (fx, clone) = staged_status_seat();
        let error = std::io::ErrorKind::NotFound;
        STORE_REAL_PATH_ERROR.set(at_admission.then_some(error));
        let result = publish_staged_status(&fx, &clone, false, &|main, clone, branch| {
            STORE_REAL_PATH_ERROR.set(Some(error));
            test_bundle(main, clone, branch)
        });
        STORE_REAL_PATH_ERROR.set(None);
        assert!(!ref_exists(&fx.origin, "refs/heads/fresh"), "{result:?}");
        assert!(result.unwrap_err().to_string().contains(diagnostic));
    }
}

// trace:BUG-2827 | ai:codex
#[test]
fn bug_2827_staged_status_refuses_reassigned_display_id() {
    let (fx, clone) = staged_status_seat();
    let result = publish_staged_status(&fx, &clone, false, &|main, clone, branch| {
        aida_core::Storage::new(main.join("requirements.yaml")).update_atomically(|store| {
            let req = store.get_requirement_by_spec_id_mut("BUG-1").unwrap();
            *req = title_spec("Replacement requirement");
            req.status = Approved;
        })?;
        test_bundle(main, clone, branch)
    });
    assert!(!ref_exists(&fx.origin, "refs/heads/fresh"), "{result:?}");
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("BUG-1") && error.contains("does not exist"),
        "{error}"
    );
    assert_eq!(import_refs(&fx.main), "");
}

#[test]
fn bug_2827_staged_status_refuses_legacy_backend_switch() {
    let (fx, clone) = staged_status_seat();
    let result = publish_staged_status(&fx, &clone, false, &|main, clone, branch| {
        let yaml = aida_core::Storage::new(main.join("requirements.yaml"));
        aida_core::Storage::new(main.join("requirements.db")).save(&yaml.load()?)?;
        test_bundle(main, clone, branch)
    });
    assert!(!ref_exists(&fx.origin, "refs/heads/fresh"), "{result:?}");
    assert!(result.unwrap_err().to_string().contains("store changed"));
}

#[test]
fn bug_2827_staged_status_refuses_retargeted_legacy_path() {
    use std::os::unix::fs::symlink;
    let (fx, clone) = staged_status_seat();
    let yaml = fx.main.join("requirements.yaml");
    std::fs::rename(&yaml, fx.main.join("before.yaml")).unwrap();
    std::fs::copy(fx.main.join("before.yaml"), fx.main.join("after.yaml")).unwrap();
    symlink("before.yaml", &yaml).unwrap();
    let result = publish_staged_status(&fx, &clone, false, &|main, clone, branch| {
        std::fs::remove_file(&yaml)?;
        symlink("after.yaml", &yaml)?;
        test_bundle(main, clone, branch)
    });
    assert!(!ref_exists(&fx.origin, "refs/heads/fresh"), "{result:?}");
    assert!(result.unwrap_err().to_string().contains("store changed"));
}

#[test]
fn bug_2827_moved_quarantine_uses_staged_commit_for_reads_and_pr() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        assert!(String::from_utf8_lossy(&output.stderr).contains("left it in place after pushing"));
        return;
    }
    assert_quarantine_cleanup(true);
    assert_quarantine_cleanup(false);
}

// trace:BUG-2827 | ai:codex
fn assert_quarantine_cleanup(move_ref: bool) {
    let (fx, clone) = staged_status_seat();
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    std::fs::write(fx.main.join("unrelated.txt"), "moved\n").unwrap();
    git_ok(&fx.main, &["add", "unrelated.txt"]);
    git_ok(&fx.main, &["commit", "-qm", "fix: unrelated (BUG-404)"]);
    let moved = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    let reference = "refs/aida/seat-import/fresh";
    let (shim, stat, git) = super::s4_host_git_tests::git_shim(&fx);
    let script = format!(
        r#"#!/bin/sh
case "{move_ref}:$*" in
  false:*"update-ref -d {reference} {tip}")
    echo 'injected cleanup failure' >&2
    exit 1
    ;;
  true:*"rev-parse --verify {reference}")
    landed=$('{git}' "$@") || exit
    '{git}' update-ref '{reference}' '{moved}' "$landed" || exit
    printf '%s\n' "$landed"
    ;;
  *"diff --stat "*)
    '{git}' "$@" > '{}' || exit
    cat '{}'
    ;;
  *) exec '{git}' "$@" ;;
esac
"#,
        stat.display(),
        stat.display(),
    );
    crate::test_exec::write_executable(&shim.join("git"), script);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&shim);
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let after_open = std::cell::Cell::new(false);
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| {
            assert!(move_ref, "cleanup failure must stop before PR bookkeeping");
            Box::new(forge.clone())
        },
        after_open: &|_, branch| after_open.set(branch == "fresh"),
    };
    let result = crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps);
    let reported = std::fs::read_to_string(stat).unwrap();
    assert!(
        reported.contains("fresh.txt") && !reported.contains("unrelated.txt"),
        "{reported}"
    );
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "fresh"]), tip);
    if !move_ref {
        assert_eq!(git_ok(&fx.main, &["rev-parse", reference]), tip);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("injected cleanup failure"), "{error}");
        return;
    }
    result.unwrap();
    assert_eq!(git_ok(&fx.main, &["rev-parse", reference]), moved);
    assert!(after_open.get());
    assert!(forge.opened.lock().unwrap()[0]
        .title
        .starts_with("fix: seat work"));
}

#[test]
fn bug_2827_staged_status_push_uses_checked_tip() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (fx, clone) = staged_status_seat();
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    let (shim, _, git) = super::s4_host_git_tests::git_shim(&fx);
    let script = format!(
        "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = push ]; then\n    \
         '{git}' update-ref refs/aida/seat-import/fresh origin/main || exit 1\n  fi\ndone\n\
         exec '{git}' \"$@\"\n"
    );
    crate::test_exec::write_executable(&shim.join("git"), script);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&shim);
    let result = publish_staged_status(&fx, &clone, false, &test_bundle);
    let pushed = git_ok(&fx.origin, &["rev-parse", "fresh"]);
    assert_eq!(pushed, tip, "{result:?}");
}

// trace:BUG-2827 | ai:codex
#[test]
fn bug_2827_from_seat_publishes_short_home_trailers() {
    use aida_core::node_alias::NodeAliasMap;
    use clap::Parser;

    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let node = "b6b1278890774ef993d2ebc327862470";
    let other_node = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let host = fx.main.join("host-store");
    std::fs::create_dir_all(fx.main.join(".aida")).unwrap();
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "store_path = 'host-store'\n",
    )
    .unwrap();
    let mut aliases = NodeAliasMap::default();
    aliases.set("HOME", node).unwrap();
    aliases.save(&host).unwrap();
    let mut task = title_spec("Seat change");
    task.spec_id = Some(format!("TASK-{node}-2094"));
    task.agreed_id = Some("TASK-77".into());
    task.req_type = aida_core::RequirementType::Task;
    let mut bug = title_spec("Integration change");
    bug.spec_id = Some(format!("BUG-{node}-036"));
    bug.agreed_id = Some("BUG-78".into());
    let mut rejected = title_spec("Rejected change");
    rejected.spec_id = Some(format!("BUG-{node}-037"));
    rejected.status = aida_core::RequirementStatus::Rejected;
    let mut other = title_spec("Different host task");
    other.spec_id = Some(format!("TASK-{other_node}-2094"));
    other.req_type = aida_core::RequirementType::Task;
    // HOME-2095 expands to an ID claimed by two distinct host objects.
    let mut first = title_spec("First collision candidate");
    first.spec_id = Some("BUG-2100".into());
    first.agreed_id = Some(format!("BUG-{node}-2095"));
    let mut second = title_spec("Second collision candidate");
    second.spec_id = Some("BUG-2101".into());
    second.agreed_id = first.agreed_id.clone();
    for req in [&task, &bug, &rejected, &other, &first, &second] {
        // Seed stored evidence directly, including a historical ID collision.
        let path = aida_core::object_store::object_path(
            &host.join("objects"),
            req.spec_id.as_deref().unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_yaml::to_string(req).unwrap()).unwrap();
    }
    let ambient = fx.root.join("ambient-store");
    aida_core::object_store::write_object(&ambient.join("objects"), &other).unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_STORE", ambient.to_str()),
        ("AIDA_CONTAINMENT_POSTURE", Some("native")),
    ]);
    assert_eq!(
        aida_core::store_locate::detect_distributed_store(),
        Some(ambient.clone())
    );
    assert!(aida_core::node_alias::expand_spec_id("TASK-HOME-2094").is_none());

    let branch = "seat-short-trailers";
    let subject = "fix: seat change (TASK-HOME-2094)";
    let (clone, _) = seat_with_commit(&fx, "short", "c0ffee002827", branch, subject);
    let lease = crate::lease_path(&fx.main, "c0ffee002827");
    let lease_text = std::fs::read_to_string(&lease).unwrap();
    std::fs::write(&lease, lease_text.replace("TASK-2053", "TASK-77")).unwrap();
    crate::ship_from_seat::pending_message_check(&fx.main, subject, Some("TASK-77")).unwrap();

    let mut ambient_aliases = NodeAliasMap::default();
    ambient_aliases.set("HOME", other_node).unwrap();
    ambient_aliases.save(&ambient).unwrap();
    // The ambient store now conflicts but its alias map is still uninstalled.
    crate::ship_from_seat::pending_message_check(&fx.main, subject, Some("TASK-77")).unwrap();
    crate::ship_from_seat::pending_message_check(
        &fx.main,
        "fix: seat change (TASK-77)",
        Some("task-home-02094"),
    )
    .unwrap();
    assert!(crate::ship_from_seat::pending_message_check(
        &fx.main,
        subject,
        other.spec_id.as_deref(),
    )
    .is_err());

    // trace:BUG-2827 | ai:codex — native positional dispatch with a conflicting ambient map.
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    let aliases = aida_core::node_alias::install_for_thread(ambient_aliases);
    let args = (crate::pr_cmd::SHIP.command)()
        .try_get_matches_from(["ship", "TASK-HOME-2094", "-m", subject])
        .unwrap();
    let crate::cmdkit::Handler::Early(run) = crate::pr_cmd::SHIP.run else {
        panic!("ship is an early command");
    };
    std::env::set_current_dir(&clone).unwrap();
    let ctx = crate::cmdkit::DispatchCtx {
        globals: None,
        store: None,
    };
    run(&args, &ctx).unwrap();
    std::env::set_current_dir(&fx.main).unwrap();
    drop(aliases);
    std::fs::write(clone.join("wrapper.txt"), "pending\n").unwrap();
    let wrapped = crate::ship_from_seat::post_exit_commit(
        &fx.main,
        &clone,
        "TASK-77",
        "test",
        true,
        &test_commit,
    );
    assert!(
        matches!(wrapped, crate::ship_from_seat::PostExitCommit::Committed(_)),
        "{wrapped:?}"
    );
    let wrapped = git_ok(&clone, &["log", "-1", "--format=%s"]);
    crate::ship_from_seat::pending_message_check(&fx.main, &wrapped, Some("TASK-77")).unwrap();

    git_ok(&clone, &["checkout", "-qb", "integration", "HEAD^"]);
    git_ok(
        &clone,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "fix: integration (BUG-HOME-36)",
        ],
    );
    git_ok(&clone, &["checkout", "-q", branch]);
    git_ok(
        &clone,
        &["merge", "-q", "--no-ff", "--no-edit", "integration"],
    );

    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("forge reached with --no-pr"),
        after_open: &|_, _| {},
    };
    let published = git_ok(&clone, &["rev-parse", "HEAD"]);
    let remote_ref = format!("refs/heads/{branch}");
    let mut options = opts(&clone, false, true);
    options.spec = None;
    crate::ship_from_seat::run_from(&fx.main, options, &deps).unwrap();
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote_ref]), published);

    // Also cover parsing and publication after a different command loaded the
    // ambient map, including restoration of that map when the host check ends.
    aida_core::node_alias::install_from_store(&ambient);
    let ship = crate::pr_cmd::ShipArgs::try_parse_from([
        "ship",
        "TASK-HOME-2094",
        "--from-seat",
        clone.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(ship.spec.as_deref(), Some("TASK-HOME-2094"));
    let mut options = opts(&clone, false, true);
    options.spec = ship.spec;
    crate::ship_from_seat::run_from(&fx.main, options, &deps).unwrap();
    assert_eq!(
        aida_core::node_alias::expand_spec_id("TASK-HOME-2094").as_deref(),
        Some(
            format!("TASK-{other_node}-2094")
                .to_ascii_uppercase()
                .as_str()
        ),
    );

    git_ok(
        &clone,
        &["commit", "--allow-empty", "-qm", "fix: held (BUG-HOME-36)"],
    );

    // trace:BUG-2827 | ai:codex — only the resolved requirement's agreed ID
    // carries this hold. The lease uses TASK-77 and BUG-HOME-36 expands to spec_id.
    let agreed_id = bug.agreed_id.as_deref().unwrap();
    let agreed_hold = crate::punt::hold_signal_path(&fx.main, agreed_id);
    crate::punt::write_hold_signal(
        &agreed_hold,
        &crate::punt::HoldSignal {
            spec: agreed_id.into(),
            spec_key: None,
            branch: branch.into(),
            reason: Some("persisted agreed ID hold".into()),
        },
    )
    .unwrap();
    let mut options = opts(&clone, false, true);
    options.spec = Some("BUG-HOME-36".into());
    let held_deps = crate::ship_from_seat::Deps {
        bundle: &|_, _, _| panic!("bundle callback reached despite the agreed ID hold"),
        ..deps
    };
    let err = crate::ship_from_seat::run_from(&fx.main, options, &held_deps).unwrap_err();
    assert_eq!(
        err.to_string(),
        "PUBLISH SKIPPED: implementer held (persisted agreed ID hold)"
    );
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote_ref]), published);
    std::fs::remove_file(agreed_hold).unwrap();

    // trace:BUG-2827 | ai:codex — a legacy fallback cannot stand in for the
    // configured graph when the short target's full ID has a hold.
    let held = bug.spec_id.clone().unwrap();
    let hold = crate::punt::hold_signal_path(&fx.main, &held);
    let signal = crate::punt::HoldSignal {
        spec: held,
        spec_key: None,
        branch: branch.into(),
        reason: Some("manual gate".into()),
    };
    crate::punt::write_hold_signal(&hold, &signal).unwrap();
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&aida_core::RequirementsStore::new())
        .unwrap();
    let metadata = host.join("metadata.yaml");
    std::fs::write(&metadata, "[").unwrap();
    let blocked = crate::ship_from_seat::Deps {
        bundle: &|main, clone, branch| {
            std::fs::remove_file(&metadata)?;
            test_bundle(main, clone, branch)
        },
        ..deps
    };
    for (id, reason) in [
        (bug.id.to_string().as_str(), "UUID targets are unsupported"),
        ("BUG-HOME-36", "configured host store did not supply"),
    ] {
        let mut options = opts(&clone, false, true);
        options.spec = Some(id.into());
        let err = crate::ship_from_seat::run_from(&fx.main, options, &blocked).unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
    assert!(metadata.is_file(), "must refuse before bundling");
    assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote_ref]), published);
    std::fs::remove_file(metadata).unwrap();
    std::fs::remove_file(&hold).unwrap();
    git_ok(&clone, &["reset", "--hard", &published]);

    for (id, reason) in [
        ("BUG-HOME-37", "resolves to a rejected spec"),
        ("BUG-HOME-404", "does not exist"),
    ] {
        let subject = format!("fix: invalid trailer ({id})");
        git_ok(&clone, &["commit", "--allow-empty", "-qm", &subject]);
        let mut options = opts(&clone, false, true);
        options.spec = Some("TASK-77".into());
        let err = crate::ship_from_seat::run_from(&fx.main, options, &deps)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("({id}) {reason}")), "{err}");
        assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote_ref]), published);
        git_ok(&clone, &["reset", "--hard", &published]);
    }
    for trailer in ["BUG-HOME-2095", "Refs BUG-HOME-2095"] {
        let subject = format!("fix: ambiguous trailer ({trailer})");
        let pending =
            crate::ship_from_seat::pending_message_check(&fx.main, &subject, Some("TASK-77"))
                .unwrap_err()
                .to_string();
        assert!(pending.contains("Nothing was committed"), "{pending}");
        git_ok(&clone, &["commit", "--allow-empty", "-qm", &subject]);
        let mut options = opts(&clone, false, true);
        options.spec = Some("TASK-77".into());
        let staged = crate::ship_from_seat::run_from(&fx.main, options, &deps)
            .unwrap_err()
            .to_string();
        for err in [&pending, &staged] {
            let (summary, _) = crate::agent_errors::agent_error_summary_help(err);
            assert!(summary.contains("is ambiguous"), "{err}");
            assert!(
                summary.contains("BUG-2100") && summary.contains("BUG-2101"),
                "{err}"
            );
            assert!(err.contains("BUG-HOME-2095"), "{err}");
            assert!(!err.contains("--force"), "{err}");
        }
        assert_eq!(git_ok(&fx.origin, &["rev-parse", &remote_ref]), published);
        assert_eq!(import_refs(&fx.main), "");
        git_ok(&clone, &["reset", "--hard", &published]);
    }
    for handle in ["BUG-2100", "BUG-2101"] {
        let subject = format!("fix: corrected trailer ({handle})");
        crate::ship_from_seat::pending_message_check(&fx.main, &subject, Some(handle)).unwrap();
    }
}

/// BUG-2431: a seat commit whose only spec reference is `(Refs SPEC-ID)` —
/// a partial slice of a multi-PR spec — is published under the named spec,
/// its PR titled with the `Refs` subject (which merge-time completion skips),
/// and a dead `Refs` ID is still refused.
// trace:BUG-2431 | ai:claude
#[test]
fn bug_2431_from_seat_accepts_refs_only_trailer() {
    let fx = fixture();
    let (clone, tip) = seat_with_commit(
        &fx,
        "slice",
        "c0ffee03800d",
        "seat-slice",
        "feat: step one of the spec (Refs BUG-1)",
    );
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(78),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| {},
    };
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps).unwrap();
    assert_eq!(
        git_ok(&fx.origin, &["rev-parse", "refs/heads/seat-slice"]),
        tip
    );
    let opened = forge.opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].title, "feat: step one of the spec (Refs BUG-1)");
    assert!(
        crate::pr_ship::extract_trailing_spec_ids_from_subject(&opened[0].title).is_empty(),
        "a Refs-only PR title must not name a spec for completion"
    );

    let base = git_ok(&fx.main, &["rev-parse", "origin/main"]);
    let range = format!("{base}..HEAD");
    let ids = crate::ship_from_seat::seat_trailer_check(&clone, &range, |_| {
        crate::trace::SpecResolution::Live
    })
    .unwrap();
    assert_eq!(ids, vec!["BUG-1".to_string()]);
    crate::ship_from_seat::explicit_spec_check(None, "bug-1", &ids).unwrap();
    let err = crate::ship_from_seat::seat_trailer_check(&clone, &range, |_| {
        crate::trace::SpecResolution::Missing
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("BUG-1"), "{err}");
}

/// Write `reference` at `oid` in `repo` with a reflog entry dated `at`
/// (unix seconds), or with no reflog when `at` is `None`.
fn quarantine_ref_at(repo: &Path, reference: &str, oid: &str, at: Option<u64>) {
    let mut cmd = crate::test_git::git_command();
    cmd.arg("-C").arg(repo);
    if let Some(at) = at {
        cmd.env("GIT_COMMITTER_DATE", format!("@{at} +0000"))
            .args(["-c", "core.logAllRefUpdates=always"]);
    } else {
        cmd.args(["-c", "core.logAllRefUpdates=false"]);
    }
    let out = cmd.args(["update-ref", reference, oid]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// TASK-138: quarantine refs imported more than a day ago are pruned (by
/// their reflog's import time, or, with no reflog, their commit date);
/// fresh ones and refs outside the quarantine prefix are kept.
// trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
#[test]
fn ship_from_seat_prunes_only_stale_quarantine_refs() {
    let fx = fixture();
    let fresh_commit = orphan_commit(&fx.main, "fresh-commit", "f.txt");
    let now = unix_now();
    let two_days = 2 * crate::ship_from_seat::QUARANTINE_MAX_AGE_SECS;
    let old_commit = {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(&fx.main)
            .env("GIT_COMMITTER_DATE", format!("@{} +0000", now - two_days))
            .args([
                "commit-tree",
                "-m",
                "old",
                &format!("{fresh_commit}^{{tree}}"),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let p = crate::ship_from_seat::QUARANTINE_PREFIX;
    quarantine_ref_at(
        &fx.main,
        &format!("{p}old"),
        &fresh_commit,
        Some(now - two_days),
    );
    quarantine_ref_at(&fx.main, &format!("{p}new"), &fresh_commit, Some(now - 60));
    quarantine_ref_at(&fx.main, &format!("{p}nolog-old"), &old_commit, None);
    quarantine_ref_at(&fx.main, &format!("{p}nolog-new"), &fresh_commit, None);
    quarantine_ref_at(
        &fx.main,
        "refs/aida/other/old",
        &fresh_commit,
        Some(now - two_days),
    );

    let mut pruned = crate::ship_from_seat::prune_stale_quarantine(
        &fx.main,
        now,
        crate::ship_from_seat::QUARANTINE_MAX_AGE_SECS,
    );
    pruned.sort();
    assert_eq!(pruned, vec![format!("{p}nolog-old"), format!("{p}old")]);
    assert_eq!(
        import_refs(&fx.main),
        format!("{p}new\n{p}nolog-new"),
        "a fresh quarantine ref was pruned"
    );
    assert!(ref_exists(&fx.main, "refs/aida/other/old"));
}

/// TASK-138: every `--from-seat` run (a dry run included) prunes stale
/// quarantine refs first, and a real import's ref carries a reflog, so it
/// ages by when the host imported it.
// trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
#[test]
fn ship_from_seat_run_prunes_stale_quarantine_and_reflogs_imports() {
    let fx = fixture();
    let (clone, tip) = seat_with_commit(
        &fx,
        "prune",
        "c0ffee03800d",
        "seat-prune",
        "fix: seat change (BUG-1)",
    );
    let stale = format!("{}left-behind", crate::ship_from_seat::QUARANTINE_PREFIX);
    let long_ago = unix_now() - 2 * crate::ship_from_seat::QUARANTINE_MAX_AGE_SECS;
    let base = git_ok(&fx.main, &["rev-parse", "origin/main"]);
    quarantine_ref_at(&fx.main, &stale, &base, Some(long_ago));
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| panic!("a dry run reached the forge"),
        after_open: &|_, _| {},
    };
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, true, false), &deps).unwrap();
    assert!(
        !ref_exists(&fx.main, &stale),
        "the stale ref survived the run"
    );

    let bytes = test_bundle(&fx.main, &clone, "seat-prune").unwrap();
    let staged =
        crate::ship_from_seat::stage_bundle(&fx.main, "seat-prune", &bytes, false).unwrap();
    assert_eq!(staged.tip, tip);
    let reflog = git_ok(
        &fx.main,
        &["reflog", "show", "--format=%H", &staged.reference],
    );
    assert_eq!(reflog, tip, "the import wrote no reflog entry");
    assert!(crate::ship_from_seat::prune_stale_quarantine(
        &fx.main,
        unix_now(),
        crate::ship_from_seat::QUARANTINE_MAX_AGE_SECS
    )
    .is_empty());
}

/// TASK-140: `--from-seat` never merges, so `--no-merge` with it is a parse
/// error instead of being accepted and ignored.
// trace:TASK-B6B1278890774EF993D2EBC327862470-140 | ai:claude
#[test]
fn ship_from_seat_conflicts_with_no_merge() {
    use clap::Parser as _;
    let err =
        crate::pr_cmd::ShipArgs::try_parse_from(["ship", "--from-seat", "seat", "--no-merge"])
            .unwrap_err();
    assert_eq!(
        err.kind(),
        clap::error::ErrorKind::ArgumentConflict,
        "{err}"
    );
    let ok = crate::pr_cmd::ShipArgs::try_parse_from(["ship", "--from-seat", "seat", "--no-pr"])
        .unwrap();
    assert!(ok.no_pr && !ok.no_merge);
}

#[test]
fn bug_home_038_seat_pr_body_notes_the_seat() {
    let body = crate::ship_from_seat::seat_pr_body(
        "fix: x (BUG-1)\n\nWhy it changed.\n",
        "aida-seat-aida-x",
    );
    assert!(body.contains("Why it changed."), "{body}");
    assert!(
        body.contains("Published from seat `aida-seat-aida-x`"),
        "{body}"
    );
}

// trace:TASK-2891 | ai:codex
fn title_spec(title: &str) -> aida_core::Requirement {
    let mut req = aida_core::Requirement::new(title.into(), String::new());
    req.spec_id = Some("BUG-1".into());
    req.req_type = aida_core::RequirementType::Bug;
    req.feature = "Regeneration Controls".into();
    req
}

// trace:TASK-2891 | ai:codex
#[test]
fn task_2891_spec_title_preserves_attribution_and_authority() {
    use crate::ship_from_seat::seat_pr_title;
    let req = title_spec("Validate committed fractional aggregates");
    for trailer in [
        "(BUG-1)",
        "(BUG-1 TASK-2)",
        "(Refs BUG-1)",
        "(Refs BUG-1) (TASK-2)",
    ] {
        let subject = format!("[AI:codex] fix: address CI failures and review findings {trailer}");
        let title = seat_pr_title(Some(&req), &subject).unwrap();
        assert_eq!(
            title,
            format!("[AI:codex] fix: Validate committed fractional aggregates {trailer}")
        );
        assert_eq!(
            crate::pr_ship::extract_trailing_spec_ids_from_subject(&title),
            crate::pr_ship::extract_trailing_spec_ids_from_subject(&subject)
        );
        assert_eq!(
            crate::pr_ship::refs_spec_ids_in_text(&title),
            crate::pr_ship::refs_spec_ids_in_text(&subject)
        );
    }
    let title = seat_pr_title(
        Some(&req),
        "fix: (Refs BUG-1) salvage leftovers (BUG-1 TASK-2)",
    )
    .unwrap();
    assert_eq!(crate::pr_ship::refs_spec_ids_in_text(&title), vec!["BUG-1"]);
    let req = title_spec("fix(regen): validate committed fractional aggregates");
    assert_eq!(
        seat_pr_title(
            Some(&req),
            "[AI:claude] chore(seat): address CI failures and review findings (BUG-1)"
        )
        .unwrap(),
        "[AI:claude] fix(regen): validate committed fractional aggregates (BUG-1)"
    );
    assert!(seat_pr_title(
        Some(&title_spec("Validate aggregates (TASK-99)")),
        "fix: address CI failures and review findings"
    )
    .is_err());
    assert!(seat_pr_title(
        Some(&title_spec("Validate (Refs TASK-99) aggregates")),
        "fix: address CI failures and review findings (BUG-1)"
    )
    .is_err());
    let req = title_spec("Validate aggregates");
    assert_eq!(
        seat_pr_title(Some(&req), "fix: address CI failures and review findings").unwrap(),
        "fix: Validate aggregates"
    );
    assert!(seat_pr_title(None, "fix: address CI failures and review findings (BUG-1)").is_err());
    assert_eq!(
        seat_pr_title(None, "fix(regen): validate aggregates (BUG-1)").unwrap(),
        "fix(regen): validate aggregates (BUG-1)"
    );
    assert!(seat_pr_title(
        Some(&title_spec("  ")),
        "fix: address CI failures and review findings (BUG-1)"
    )
    .is_err());
}

/// Drive real bundle publication with a spec-backed title, then the rework
/// path against an existing generic PR. Failed retitles must not report a
/// successful review handoff; descriptive author titles remain untouched.
// trace:TASK-2891 | ai:codex
#[test]
fn task_2891_publication_opens_and_repairs_spec_titles() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(
        &fx,
        "titles",
        "c0ffee289100",
        "seat-titles",
        "[AI:codex] fix: address CI failures and review findings (BUG-1)",
    );
    let mut store = aida_core::RequirementsStore::new();
    store.requirements.push(title_spec(
        "fix(regen): validate committed fractional aggregates",
    ));
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let mut forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let handoffs = std::cell::Cell::new(0);
    let run = |forge: &crate::forge::fake::RecordingForge| {
        crate::ship_from_seat::run_from(
            &fx.main,
            opts(&clone, false, false),
            &crate::ship_from_seat::Deps {
                bundle: &test_bundle,
                commit: &no_commit,
                forge: &|_| Box::new(forge.clone()),
                after_open: &|_, _| handoffs.set(handoffs.get() + 1),
            },
        )
    };
    let expected = "[AI:codex] fix(regen): validate committed fractional aggregates (BUG-1)";
    run(&forge).unwrap();
    assert_eq!(forge.opened.lock().unwrap()[0].title, expected);
    forge.metadata_branch = "seat-titles".into();
    forge.open_for_branch = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 77,
        url: "https://example.test/pull/77".into(),
        branch: "seat-titles".into(),
        base: "main".into(),
        title: Some(
            "[AI:codex] fix: Address CI failures and review findings   (BUG-1 TASK-2)".into(),
        ),
    });
    std::fs::remove_file(fx.main.join("requirements.yaml")).unwrap();
    let err = run(&forge).unwrap_err().to_string();
    assert!(
        err.contains("the owning spec is unavailable; restore store access and retry"),
        "{err}"
    );
    assert_eq!(
        handoffs.get(),
        1,
        "unavailable spec must prevent after_open"
    );
    assert!(forge.retitled.lock().unwrap().is_empty());
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    forge.retitle_error = Some("forge edit refused".into());
    assert!(run(&forge)
        .unwrap_err()
        .to_string()
        .contains("forge edit refused"));
    assert_eq!(handoffs.get(), 1);
    forge.retitle_error = None;
    run(&forge).unwrap();
    assert_eq!(
        *forge.retitled.lock().unwrap(),
        vec![(77, expected.replace(" (BUG-1)", "   (BUG-1 TASK-2)"))]
    );
    if let crate::forge::ChangeLookup::Found(change) = &mut forge.open_for_branch {
        change.title = Some("fix(regen): author-selected descriptive summary (BUG-1)".into());
    }
    run(&forge).unwrap();
    assert_eq!(forge.retitled.lock().unwrap().len(), 1);
    assert_eq!(forge.opened.lock().unwrap().len(), 1);
    assert_eq!(handoffs.get(), 3);
}

// trace:TASK-2891 | ai:codex
#[test]
fn task_2891_default_type_scope_and_single_line_summary() {
    use aida_core::RequirementType;
    for (kind, prefix) in [
        (RequirementType::Bug, "fix"),
        (RequirementType::Task, "chore"),
        (RequirementType::Story, "feat"),
        (RequirementType::Doc, "docs"),
    ] {
        let mut req = title_spec("Repair\n   publication titles");
        req.req_type = kind;
        req.feature = "Uncategorized".into();
        assert_eq!(
            crate::ship_from_seat::seat_pr_title(
                Some(&req),
                "[AI:codex] address CI failures and review findings (BUG-1)"
            )
            .unwrap(),
            format!("[AI:codex] {prefix}: Repair publication titles (BUG-1)")
        );
    }
}

// trace:TASK-2891 | ai:codex
#[test]
fn task_2891_descriptive_subject_survives_truncated_finding_title() {
    let mut req = title_spec(
        "cosmetic: squash title 'fix: address CI failures and review findings' is generi…",
    );
    req.req_type = aida_core::RequirementType::Task;
    for subject in [
        "[AI:codex] fix(ship): derive seat PR titles from owning specs (TASK-2891)",
        "fix: foo(BUG-1)",
    ] {
        assert_eq!(
            crate::ship_from_seat::seat_pr_title(Some(&req), subject).unwrap(),
            subject
        );
    }
}

// trace:TASK-2891 | ai:codex
#[test]
fn task_2891_generic_subject_normalization_and_adjacent_credit() {
    let mut req = title_spec("Repair publication titles");
    req.req_type = aida_core::RequirementType::Task;
    for (subject, suffix) in [
        (
            "[AI:codex] fix(ship): Address CI failures and review findings(BUG-1)",
            "(BUG-1)",
        ),
        (
            "[AI:codex] fix(ship): ADDRESS CI FAILURES AND REVIEW FINDINGS   (BUG-1)",
            "   (BUG-1)",
        ),
    ] {
        assert_eq!(
            crate::ship_from_seat::seat_pr_title(Some(&req), subject).unwrap(),
            format!("[AI:codex] fix(ship): Repair publication titles{suffix}")
        );
        let err = crate::ship_from_seat::seat_pr_title(None, subject)
            .unwrap_err()
            .to_string();
        assert!(err.contains("the owning spec is unavailable"), "{err}");
    }
}

/// The final lane-state reader uses clone facts and the recorded host's
/// origin, even though ordinary host Git is forbidden in the clone.
// trace:STORY-2475 | ai:codex
#[test]
fn story_2475_final_seat_state_reads_recorded_clone_through_its_host() {
    let fx = fixture();
    let clone = leased_clone(&fx, "final-state", "c0ffee247500");
    std::fs::write(clone.join("pending"), "unfinished edit").unwrap();
    let expected = crate::seat_clone::probe(&fx.main, &clone);
    let state = crate::headless_background::SeatState::read(&clone, "main");
    assert_eq!(
        state.origin,
        crate::headless_background::OriginHead::At(git_ok(&fx.main, &["rev-parse", "HEAD"]))
    );
    match expected {
        Probe::Known(facts) => {
            assert!(!facts.dirty.is_empty());
            assert_eq!(state.head, facts.head);
            assert_eq!(state.uncommitted, Some(facts.dirty.len()));
            // trace:BUG-2464 | ai:codex
            assert_eq!(state.head_has_unpushed, Some(false));
        }
        Probe::Unknown(_) | Probe::HasSubmodules(_) => {
            assert_eq!(state.head, None);
            assert_eq!(state.uncommitted, None);
        }
    }
}

// trace:TASK-2879 | ai:codex
#[test]
fn task_2879_native_queue_done_uses_lease_branch_before_diagnostics() {
    let fx = fixture();
    let clone = seat_with_pending(&fx, "native-done", "c0ffee287901", "pending");
    let branch = git_ok(&clone, &["branch", "--show-current"]);
    let why = crate::queue_misc::refuse_native_queue_done(&clone)
        .unwrap_err()
        .to_string();
    assert!(why.contains(&format!("branch `{branch}`")), "{why}");
    assert!(why.contains("no status or queue entry was changed"));
    assert!(!why.contains("current_branch_at returned None"));
    assert!(!why.contains("no test file"));
    assert!(clone.join("native-done.txt").exists());
    crate::queue_misc::refuse_native_queue_done(&fx.main).unwrap();
}

// trace:TASK-2879 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2879_publication_merge_uses_host_identity_without_seat_hooks() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone = seat_with_pending(&fx, "publish-merge", "c0ffee287902", "publish-merge");
    test_commit(&fx.main, &clone, "publish-merge", "lane work (Refs BUG-1)").unwrap();
    let lane_head = git_ok(&clone, &["rev-parse", "HEAD"]);
    std::fs::write(fx.main.join("remote.txt"), "remote change\n").unwrap();
    git_ok(&fx.main, &["add", "remote.txt"]);
    git_ok(&fx.main, &["commit", "-qm", "remote work"]);
    let remote = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    let sentinel = fx.root.join("merge-hook-ran");
    plant_hooks(&clone, &sentinel, &fx.root);
    let message = "merge remote PR head (Refs BUG-1)";
    let pinned =
        crate::ship_from_seat::pending_commit_preflight(&fx.main, &clone, Some("BUG-1"), message)
            .unwrap();
    crate::seat_clone::merge_publication_head(
        &fx.main,
        &clone,
        "publish-merge",
        &remote,
        message,
        pinned.pinned,
    )
    .unwrap();
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^1"]), lane_head);
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^2"]), remote);
    assert_eq!(
        git_ok(&clone, &["log", "-1", "--format=%an <%ae>"]),
        git_ok(&fx.main, &["log", "-1", "--format=%an <%ae>"])
    );
    assert!(
        !sentinel.exists(),
        "a seat hook ran during publication merge"
    );
}

// Exercise the production host/sandbox/bundle/push path, including an
// explicitly supplied spec on a branch and scope which name no spec.
// trace:TASK-2879 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2879_run_at_reconciles_moved_origin_and_refuses_unsafe_merges() {
    if !bwrap_live_or_skip() {
        return;
    }
    for case in [
        "automatic",
        "merge",
        "live",
        "conflict",
        "bad-trailer",
        "wrong-spec",
        "push-refused",
    ] {
        let fx = fixture();
        let branch = "publication";
        let id = "c0ffee287910";
        let subject = match case {
            "bad-trailer" => "local work without trailer",
            "wrong-spec" => "local work (Refs BUG-2)",
            _ => "local work (Refs BUG-1)",
        };
        let (clone, _) = seat_with_commit(&fx, "moved", id, branch, subject);
        let lease = crate::lease_path(&fx.main, id);
        let text = std::fs::read_to_string(&lease)
            .unwrap()
            .replace("TASK-2053", "publication");
        std::fs::write(&lease, &text).unwrap();
        if case == "conflict" {
            std::fs::write(clone.join("README.md"), "local conflict\n").unwrap();
            git_ok(&clone, &["add", "README.md"]);
            git_ok(
                &clone,
                &["commit", "-qm", "conflicting local work (Refs BUG-1)"],
            );
        }
        let local = git_ok(&clone, &["rev-parse", "HEAD"]);
        let remote_file = if case == "conflict" {
            "README.md"
        } else {
            "remote.txt"
        };
        std::fs::write(fx.main.join(remote_file), "remote change\n").unwrap();
        git_ok(&fx.main, &["add", remote_file]);
        git_ok(&fx.main, &["commit", "-qm", "remote work (Refs BUG-1)"]);
        let remote = git_ok(&fx.main, &["rev-parse", "HEAD"]);
        git_ok(
            &fx.main,
            &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
        );
        std::fs::write(fx.main.join(".git/FETCH_HEAD"), "preserve fetch head\n").unwrap();
        let sentinel = fx.root.join("seat-hook-ran");
        plant_hooks(&clone, &sentinel, &fx.root);
        let mut owner = if case == "live" {
            let owner = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let start = aida_core::liveness::process_start_identity(owner.id()).unwrap();
            std::fs::write(
                &lease,
                format!(
                    "{text}active_pid = {}\nactive_pid_start_time = {}\n",
                    owner.id(),
                    aida_core::toml_quote::toml_string(&start)
                ),
            )
            .unwrap();
            Some(owner)
        } else {
            None
        };
        if case == "push-refused" {
            let hook = fx.origin.join("hooks/pre-receive");
            crate::test_exec::write_executable(&hook, "#!/bin/sh\nexit 1\n");
        }
        let reservation = if case == "automatic" {
            let reservation = crate::lane_fast_gate::reserve(&fx.main, branch).unwrap();
            crate::lane_fast_gate::native_rounds(
                &fx.main,
                branch,
                || Ok(Some((local.clone(), "pass".into(), String::new()))),
                |_| panic!("green gate"),
            )
            .unwrap();
            Some(reservation)
        } else {
            None
        };
        // trace:STORY-2640 | ai:codex — actual automatic reconciliation path.
        let result = if case == "automatic" {
            crate::ship_from_seat::run_from_with_reconciliation(
                &fx.main,
                opts(&clone, false, true),
                &crate::ship_from_seat::Deps {
                    bundle: &test_bundle,
                    commit: &no_commit,
                    forge: &|_| panic!("no PR requested"),
                    after_open: &|_, _| {},
                },
                true,
                true,
            )
        } else {
            crate::ship_from_seat::run_at(&fx.main, opts(&clone, false, true))
        };
        if case == "automatic" {
            assert_eq!(
                crate::lane_fast_gate::marker(&fx.main, branch),
                "skipped(reconciled)"
            );
        }
        drop(reservation);
        if let Some(owner) = &mut owner {
            let _ = owner.kill();
            let _ = owner.wait();
        }
        if case == "merge" || case == "automatic" {
            result.unwrap();
            let head = git_ok(&clone, &["rev-parse", "HEAD"]);
            assert_eq!(
                git_ok(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]),
                head
            );
            assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^1"]), local);
            assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^2"]), remote);
            assert_eq!(
                git_ok(&clone, &["log", "-1", "--format=%s"]),
                "[host] chore(seat): merge remote PR head (Refs BUG-1)"
            );
        } else {
            let why = format!("{:#}", result.unwrap_err());
            assert_eq!(
                git_ok(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]),
                remote
            );
            if case == "push-refused" {
                assert_ne!(git_ok(&clone, &["rev-parse", "HEAD"]), local);
                assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^2"]), remote);
                assert!(
                    why.contains("git push")
                        && why.contains("reconciled commit remains in the seat"),
                    "{why}"
                );
            } else {
                assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), local);
                assert!(import_refs(&fx.main).is_empty());
                let expected = match case {
                    "live" => "refusing to merge the remote PR head",
                    "conflict" => "could not merge the remote PR head",
                    "bad-trailer" => "no seat commit",
                    "wrong-spec" => "you named BUG-1",
                    _ => unreachable!(),
                };
                assert!(why.contains(expected), "{case}: {why}");
            }
            assert!(!clone.join(".git/MERGE_HEAD").exists());
        }
        assert_eq!(
            std::fs::read_to_string(fx.main.join(".git/FETCH_HEAD")).unwrap(),
            "preserve fetch head\n"
        );
        assert!(git_ok(
            &fx.main,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/aida/publication/"
            ]
        )
        .is_empty());
        assert!(!sentinel.exists(), "seat hook ran for {case}");
    }
}

// A lane can publish already-committed work while still running, including
// when it has unrelated untracked scratch files. No merge means no seat write.
// trace:TASK-2879 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2879_run_at_publishes_live_dirty_seat_without_unneeded_merge() {
    if !bwrap_live_or_skip() {
        return;
    }
    for remote_exists in [false, true] {
        let fx = fixture();
        let branch = "already-committed";
        let (clone, tip) = seat_with_commit(
            &fx,
            "committed",
            "c0ffee287911",
            branch,
            "work (Refs BUG-1)",
        );
        if remote_exists {
            git_ok(
                &fx.main,
                &[
                    "push",
                    "-q",
                    "origin",
                    &format!("origin/main:refs/heads/{branch}"),
                ],
            );
        }
        std::fs::write(clone.join("scratch.txt"), "scratch\n").unwrap();
        let mut owner = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let lease = crate::lease_path(&fx.main, "c0ffee287911");
        let text = std::fs::read_to_string(&lease).unwrap();
        let start = aida_core::liveness::process_start_identity(owner.id()).unwrap();
        std::fs::write(
            &lease,
            format!(
                "{text}active_pid = {}\nactive_pid_start_time = {}\n",
                owner.id(),
                aida_core::toml_quote::toml_string(&start)
            ),
        )
        .unwrap();
        let result = crate::ship_from_seat::run_at(&fx.main, opts(&clone, false, true));
        let _ = owner.kill();
        let _ = owner.wait();
        result.unwrap();
        assert_eq!(
            git_ok(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]),
            tip
        );
        assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), tip);
        assert_eq!(
            std::fs::read_to_string(clone.join("scratch.txt")).unwrap(),
            "scratch\n"
        );
    }
}

// Test the actual forge constructor/lookup used by post_exit_commit, not just
// title parsing: fake gh sees the recorded branch and returns a Refs PR.
// trace:TASK-2879 | ai:codex
#[cfg(unix)]
#[test]
fn task_2879_post_exit_commit_looks_up_refs_pr() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    // trace:BUG-2459 | ai:codex
    let _aliases = aida_core::node_alias::install_for_thread(aida_core::node_alias::NodeAliasMap {
        bindings: vec![aida_core::node_alias::NodeAliasBinding {
            label: "HOME".into(),
            node: "b6b1278890774ef993d2ebc327862470".into(),
            retired: false,
        }],
        ..Default::default()
    });
    let origin = "BUG-b6b1278890774ef993d2ebc327862470-225";
    let fx = fixture();
    // trace:TASK-2902 | ai:codex — create the seat before installing its origin mapping.
    let clone = seat_with_publication_pending(&fx, "refs-pr", "c0ffee287912", "refs-pr");
    let mut req = title_spec("Preserve partial work");
    req.spec_id = Some(origin.into());
    req.agreed_id = Some("BUG-1".into());
    let mut store = aida_core::RequirementsStore::new();
    store.requirements.push(req);
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let bin = fx.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r##"#!/bin/sh
printf '%s\n' "$*" >> "$(dirname "$0")/called"
case "$*" in
  --version) printf '%s\n' 'gh version 2.0.0' ;;
  *"--head refs-pr"*) /bin/cat "$(dirname "$0")/response" ;;
  *) exit 23 ;;
esac
"##,
    );
    std::fs::create_dir_all(fx.main.join(".aida")).unwrap();
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _env = crate::test_env::EnvVarGuard::set("PATH", &path);
    for (title, trailer) in [
        ("partial work (Refs BUG-1)", "(Refs BUG-1)"),
        ("complete work (BUG-1)", "(BUG-1)"),
        ("inconclusive title", "(Refs BUG-1)"),
        ("lookup failure", "(Refs BUG-1)"),
    ] {
        for declared in [false, true] {
            crate::native_publication::prepare(&fx.main, &clone).unwrap();
            if declared {
                crate::native_publication::declare(
                    &clone,
                    None,
                    "[AI:codex] fix: requested completion (BUG-1)",
                    false,
                    false,
                )
                .unwrap();
            }
            std::fs::write(
                bin.join("response"),
                format!("77\t{title}\thttps://example.test/pr/77\trefs-pr\n"),
            )
            .unwrap();
            if title == "lookup failure" {
                std::fs::remove_file(bin.join("response")).unwrap();
            }
            std::fs::write(clone.join("more-work.txt"), format!("{title} {declared}")).unwrap();
            let outcome = crate::ship_from_seat::post_exit_commit(
                &fx.main,
                &clone,
                origin,
                "lane",
                true,
                &test_commit,
            );
            assert!(
                matches!(outcome, crate::ship_from_seat::PostExitCommit::Committed(_)),
                "{outcome:?}"
            );
            let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
            // BUG-2696 D2: a declaration's trailer derives from its declared
            // completeness, not from the existing PR title; only the host's
            // undeclared default keeps the TASK-2879 title rule.
            // trace:BUG-2696 | ai:claude
            let want = if declared { "(BUG-1)" } else { trailer };
            assert!(subject.ends_with(want), "{subject}");
            if !declared {
                let calls = std::fs::read_to_string(bin.join("called")).unwrap();
                assert!(calls.contains("--head refs-pr"), "{calls}");
            }
            if declared {
                assert!(
                    subject.starts_with("[AI:codex] fix: requested completion"),
                    "{subject}"
                );
            }
        }
    }
}

// trace:TASK-3804 | ai:codex
#[test]
fn task_3804_compile_failure_keeps_conflict_resolution_off_origin() {
    if !bwrap_live_or_skip() {
        return;
    }
    let _mail = crate::test_aida_exe::set("/bin/true".into());
    let fx = fixture();
    let clone = leased_clone(&fx, "repair-compile", "c0ffee380400");
    git_ok(&fx.main, &["branch", "feat"]);
    git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
    std::fs::write(clone.join("README.md"), "rework\n").unwrap();
    let message = "fix: repair (Refs BUG-1)";
    let head = commit_pending(&fx.main, &clone, "feat", message)
        .unwrap()
        .unwrap();
    publish_rework_merge(&fx.main, &clone, "feat", &head).unwrap();
    std::fs::write(fx.main.join("README.md"), "main moved\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "main moved"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    prepare_leased_rework_merge(&fx.main, &clone, "feat", false, 3804, "test-lane").unwrap();
    let base = git_ok(&clone, &["rev-parse", "MERGE_HEAD"]);
    std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
    std::fs::write(clone.join("lib.rs"), "fn broken( {").unwrap();

    let forge = crate::forge::fake::RecordingForge::new();
    let deps = crate::ship_from_seat::Deps {
        bundle: &|_, _, _| panic!("compile refusal must stop before bundling"),
        commit: &|main, tree, branch, message| {
            commit_pending_with(main, tree, branch, message, &|_, _, lane, snapshot| {
                assert_eq!(lane, "test-lane");
                assert_eq!(
                    std::fs::read_to_string(snapshot.join("README.md")).unwrap(),
                    "resolved\n"
                );
                assert_eq!(
                    std::fs::read_to_string(snapshot.join("lib.rs")).unwrap(),
                    "fn broken( {"
                );
                assert!(!snapshot.join(".git").exists());
                (
                    vec!["cargo check --workspace".into()],
                    Err(anyhow::anyhow!("could not compile `repair-fixture`")),
                )
            })
        },
        forge: &|_| Box::new(forge.clone()),
        after_open: &|_, _| panic!("compile refusal must stop before review handoff"),
    };
    let mut options = opts(&clone, false, false);
    options.commit_pending = Some(message.into());
    let error = crate::ship_from_seat::run_from(&fx.main, options, &deps).unwrap_err();
    assert!(forge.opened.lock().unwrap().is_empty());
    assert!(
        format!("{error:#}").contains("could not compile `repair-fixture`"),
        "{error:#}"
    );
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_ok(&clone, &["rev-parse", "MERGE_HEAD"]), base);
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]), head);
    let guard = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
    let validation = guard
        .for_tree(&clone, "feat", &head, &base)
        .unwrap()
        .validation
        .as_ref()
        .unwrap();
    assert!(!validation.success);
    assert_eq!(validation.tree, git_ok(&clone, &["write-tree"]));
    assert_eq!(validation.command, ["cargo check --workspace"]);
}

// A lane that commits the host-prepared merge itself bypasses the host
// compile check: host publication refuses that merge and pushes nothing.
// trace:TASK-3804 | ai:claude
#[test]
fn task_3804_self_committed_repair_merge_is_refused_before_origin() {
    if !bwrap_live_or_skip() {
        return;
    }
    let _mail = crate::test_aida_exe::set("/bin/true".into());
    let fx = fixture();
    let clone = leased_clone(&fx, "repair-self-commit", "c0ffee380402");
    git_ok(&fx.main, &["branch", "feat"]);
    git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
    std::fs::write(clone.join("README.md"), "rework\n").unwrap();
    let head = commit_pending(&fx.main, &clone, "feat", "fix: repair (Refs BUG-1)")
        .unwrap()
        .unwrap();
    publish_rework_merge(&fx.main, &clone, "feat", &head).unwrap();
    std::fs::write(fx.main.join("README.md"), "main moved\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "main moved"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    prepare_leased_rework_merge(&fx.main, &clone, "feat", false, 3804, "test-lane").unwrap();
    let base = git_ok(&clone, &["rev-parse", "MERGE_HEAD"]);
    // The lane resolves, stages and commits the merge with its own Git.
    std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
    std::fs::write(clone.join("lib.rs"), "fn broken( {").unwrap();
    git_ok(&clone, &["add", "README.md", "lib.rs"]);
    git_ok(
        &clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Lane",
            "-c",
            "user.email=lane@example.invalid",
            "commit",
            "-qm",
            "fix: resolve conflicts (Refs BUG-1)",
        ],
    );
    let merged = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_eq!(
        git_ok(&clone, &["show", "-s", "--format=%P", &merged]),
        format!("{head} {base}")
    );
    let before = git_ok(&fx.main, &["ls-remote", "origin"]);
    let forge = crate::forge::fake::RecordingForge::new();
    let error = crate::ship_from_seat::run_from(
        &fx.main,
        opts(&clone, false, false),
        &crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(forge.clone()),
            after_open: &|_, _| panic!("an unvalidated repair must not hand off"),
        },
    )
    .unwrap_err();
    let refusal = error
        .downcast_ref::<crate::repair_journal::UnvalidatedRepairPublication>()
        .unwrap_or_else(|| panic!("untyped refusal: {error:#}"));
    assert_eq!(refusal.pr, 3804);
    assert_eq!(refusal.route, "seat-committed conflict merge");
    assert_eq!(before, git_ok(&fx.main, &["ls-remote", "origin"]));
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]), head);
    assert!(forge.opened.lock().unwrap().is_empty());
}

// trace:TASK-3804 BUG-2558 | ai:codex
#[test]
fn task_3804_invalid_merge_head_refuses_even_with_clean_status() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "broken-merge-head", "c0ffee380401");
    let head = git_ok(&clone, &["rev-parse", "HEAD"]);
    let merge_file = clone.join(".git/MERGE_HEAD");
    std::fs::write(&merge_file, "invalid commit id\n").unwrap();
    assert!(git_ok(&clone, &["status", "--porcelain"]).is_empty());
    let result = commit_pending(&fx.main, &clone, "feat", "fix: repair (Refs TASK-3804)");
    let error = result.expect_err("a malformed pseudoref must refuse a clean seat");
    assert!(
        format!("{error:#}").contains("could not inspect seat merge state"),
        "{error:#}"
    );
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), head);
    assert!(merge_file.exists());
}

// trace:BUG-2456 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2456_clone_rework_publishes_through_host_and_never_runs_seat_hooks() {
    if !bwrap_live_or_skip() {
        return;
    }
    for conflicts in [false, true] {
        let fx = fixture();
        let clone = leased_clone(&fx, "rework-merge", "c0ffee245600");
        git_ok(&fx.main, &["branch", "feat"]);
        git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
        std::fs::write(
            clone.join(if conflicts { "README.md" } else { "other" }),
            "rework\n",
        )
        .unwrap();
        let before = commit_pending(&fx.main, &clone, "feat", "fix: rework (BUG-2456)")
            .unwrap()
            .unwrap();
        publish_rework_merge(&fx.main, &clone, "feat", &before).unwrap();
        std::fs::write(fx.main.join("README.md"), "main moved\n").unwrap();
        git_ok(&fx.main, &["commit", "-qam", "main moved"]);
        git_ok(&fx.main, &["push", "-q", "origin", "main"]);
        let sentinel = fx.root.join("hook-ran");
        plant_hooks(&clone, &sentinel, &fx.root);
        // The seat's origin cannot choose the publication destination.
        git_ok(
            &clone,
            &["remote", "set-url", "origin", "/nonexistent/seat-origin"],
        );
        let files = prepare_leased_rework_merge(&fx.main, &clone, "feat", false, 3398, "test-lane")
            .unwrap();
        let remote = git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]);
        let head = git_ok(&clone, &["rev-parse", "HEAD"]);
        if conflicts {
            assert_eq!(files, ["README.md"]);
            assert_eq!(head, before);
            assert_eq!(remote, before);
        } else {
            assert!(files.is_empty());
            assert_ne!(head, before);
            // trace:BUG-2726 | ai:codex
            assert_eq!(remote, before);
            std::fs::write(clone.join("fix"), "round fix").unwrap();
            let fixed = commit_pending(&fx.main, &clone, "feat", "fix: round (BUG-1)")
                .unwrap()
                .unwrap();
            assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^"]), head);
            crate::ship_from_seat::run_from(
                &fx.main,
                opts(&clone, false, true),
                &crate::ship_from_seat::Deps {
                    bundle: &test_bundle,
                    commit: &no_commit,
                    forge: &|_| panic!("--no-pr must not open a PR"),
                    after_open: &|_, _| {},
                },
            )
            .unwrap();
            assert_eq!(git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]), fixed);
            assert!(import_refs(&fx.main).is_empty());
            // Tip mismatch must clean up the imported ref before refusing.
            let why = publish_rework_merge(&fx.main, &clone, "feat", &before)
                .unwrap_err()
                .to_string();
            assert!(why.contains("changed before publication"), "{why}");
            assert!(import_refs(&fx.main).is_empty());

            // A concurrent origin update rejects the actual host push. The
            // clone import must be removed on this failure too.
            git_ok(&fx.main, &["checkout", "-qb", "racer", &fixed]);
            git_ok(
                &fx.main,
                &["commit", "--allow-empty", "-qm", "remote advances"],
            );
            let raced = git_ok(&fx.main, &["rev-parse", "HEAD"]);
            git_ok(&fx.main, &["push", "-q", "origin", "racer:refs/heads/feat"]);
            git_ok(&fx.main, &["checkout", "main"]);
            let why = publish_rework_merge(&fx.main, &clone, "feat", &fixed)
                .unwrap_err()
                .to_string();
            assert!(why.contains("rejected"), "{why}");
            assert!(import_refs(&fx.main).is_empty());
            assert_eq!(git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]), raced);
        }
        assert!(!sentinel.exists(), "seat hooks must never execute");
        assert_eq!(
            git_ok(&clone, &["status", "--porcelain"]).is_empty(),
            !conflicts
        );
        if conflicts {
            // The lane edits only files. Host staging consumes journal paths,
            // completes the retained merge and ignores malicious seat hooks.
            std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
            let tip = commit_pending_with(
                &fx.main,
                &clone,
                "feat",
                "fix: repair (Refs STORY-2710)",
                &|_, _, _, _| (vec!["true".into()], Ok(())),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                git_ok(&clone, &["show", "-s", "--format=%P", &tip])
                    .split_whitespace()
                    .count(),
                2
            );
            assert!(!sentinel.exists());
        }
    }
}

// trace:TASK-2902 | ai:codex
// trace:TASK-3755 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-1375.AC1 | ai:codex
// trace:TASK-b6b1278890774ef993d2ebc327862470-1375.AC2 | ai:codex
#[test]
fn task_2902_declared_subject_survives_host_commit_and_pr_title() {
    use crate::ship_from_seat::{post_exit_commit, PostExitCommit};
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "declaration", "c0ffee290201", "declared");
    // BUG-2696: the fourth field is `--partial-slice`; the last is whether
    // the published push marks BUG-1 Done (D3).
    for (clean, requested, expected, partial, done) in [
        (
            true,
            "[AI:codex] feat(seat): partial slice (Refs BUG-1)",
            "[AI:codex] feat(seat): partial slice (Refs BUG-1)",
            false,
            false,
        ),
        (
            true,
            "[AI:codex] feat(seat): complete slice (BUG-1)",
            "[AI:codex] feat(seat): complete slice (BUG-1)",
            false,
            true,
        ),
        (
            true,
            "[AI:codex] feat(seat): declared slice (BUG-1)",
            "[AI:codex] feat(seat): declared slice (Refs BUG-1)",
            true,
            false,
        ),
        (
            false,
            "[AI:codex] feat(seat): interrupted slice (BUG-1)",
            "[AI:codex] feat(seat): interrupted slice (Refs BUG-1)",
            false,
            false,
        ),
    ] {
        let storage = aida_core::Storage::new(fx.main.join("requirements.yaml"));
        storage
            .update_atomically(|s| {
                s.get_requirement_by_spec_id_mut("BUG-1").unwrap().status =
                    aida_core::RequirementStatus::Approved;
            })
            .unwrap();
        crate::native_publication::prepare(&fx.main, &clone).unwrap();
        crate::native_publication::declare(&clone, Some("BUG-1"), requested, partial, false)
            .unwrap();
        std::fs::write(clone.join("slice.txt"), requested).unwrap();
        let result = post_exit_commit(&fx.main, &clone, "BUG-1", "test", clean, &test_commit);
        assert!(matches!(result, PostExitCommit::Committed(_)), "{result:?}");
        let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
        assert_eq!(subject, expected);
        assert_eq!(
            crate::ship_from_seat::seat_pr_title(None, &subject).unwrap(),
            expected
        );
        let forge = crate::forge::fake::RecordingForge {
            opens_as: Some(77),
            ..crate::forge::fake::RecordingForge::new()
        };
        crate::ship_from_seat::run_from(
            &fx.main,
            opts(&clone, false, false),
            &crate::ship_from_seat::Deps {
                bundle: &test_bundle,
                commit: &no_commit,
                forge: &|_| Box::new(forge.clone()),
                after_open: &|_, _| {},
            },
        )
        .unwrap();
        assert_eq!(forge.opened.lock().unwrap()[0].title, expected);
        assert_eq!(
            git_ok(
                &fx.origin,
                &["log", "-1", "--format=%s", "refs/heads/declared"]
            ),
            expected
        );
        // trace:BUG-2696 | ai:claude
        let status = storage
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-1")
            .unwrap()
            .status
            .clone();
        let want = if done {
            aida_core::RequirementStatus::Done
        } else {
            aida_core::RequirementStatus::Approved
        };
        assert_eq!(status, want, "{requested}");
    }
}

/// BUG-2696 AC4: a punted lane's publication is refused before the push, so
/// a completing declaration never sets the spec Done.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_punted_publication_never_sets_done() {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "punted", "c0ffee269601", "punted");
    let storage = aida_core::Storage::new(fx.main.join("requirements.yaml"));
    storage
        .update_atomically(|s| {
            s.get_requirement_by_spec_id_mut("BUG-1").unwrap().status =
                aida_core::RequirementStatus::InProgress;
        })
        .unwrap();
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    let requested = "[AI:codex] fix: complete (BUG-1)";
    crate::native_publication::declare(&clone, Some("BUG-1"), requested, false, false).unwrap();
    std::fs::write(clone.join("punted.txt"), requested).unwrap();
    let result = crate::ship_from_seat::post_exit_commit(
        &fx.main,
        &clone,
        "BUG-1",
        "test",
        true,
        &test_commit,
    );
    assert!(
        matches!(result, crate::ship_from_seat::PostExitCommit::Committed(_)),
        "{result:?}"
    );
    let punt = crate::punt::signal_path(&fx.main, "BUG-1");
    std::fs::create_dir_all(punt.parent().unwrap()).unwrap();
    crate::punt::write_signal(
        &punt,
        &crate::punt::PuntSignal {
            spec: "BUG-1".into(),
            category: aida_core::PuntCategory::DesignFork,
            detail: "design fork".into(),
            lean: None,
        },
    )
    .unwrap();
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let refused = crate::ship_from_seat::run_from(
        &fx.main,
        opts(&clone, false, false),
        &crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(forge.clone()),
            after_open: &|_, _| {},
        },
    );
    assert!(refused.is_err());
    assert!(forge.opened.lock().unwrap().is_empty());
    let status = storage
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-1")
        .unwrap()
        .status
        .clone();
    assert_eq!(status, aida_core::RequirementStatus::InProgress);
}

// trace:BUG-2493 | ai:codex
// This host-publication fixture invokes the Bash help-golden guard.
#[cfg(unix)]
#[test]
// trace:TASK-3736 | ai:codex
fn task_3736_bug_2493_declared_body_survives_host_commit_and_refs_downgrade() {
    use crate::ship_from_seat::{post_exit_commit, PostExitCommit};
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "body", "c0ffee249301", "body");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/check-help-golden-cochange.sh");
    for clean in [true, false] {
        let base = git_ok(&clone, &["rev-parse", "HEAD"]);
        crate::native_publication::prepare(&fx.main, &clone).unwrap();
        let body =
            "# Explanation with (BUG-2) in prose.  \n\nHelp-Golden: unchanged\n\nDone (BUG-2)\n";
        let message = format!("[AI:codex] fix: body (BUG-1)\n\n{body}");
        crate::native_publication::declare(&clone, Some("BUG-1"), &message, false, false).unwrap();
        let surface = clone.join("aida-cli-lib/src/example_args.rs");
        std::fs::create_dir_all(surface.parent().unwrap()).unwrap();
        std::fs::write(surface, format!("// changed {clean}")).unwrap();
        let result = post_exit_commit(&fx.main, &clone, "BUG-1", "test", clean, &test_commit);
        assert!(matches!(result, PostExitCommit::Committed(_)), "{result:?}");
        // Inspect raw bytes so whitespace cleanup during declaration reading
        // or Refs downgrade cannot hide behind git_ok's trimmed output.
        // trace:BUG-2493 | ai:codex
        let object = crate::test_git::git_command()
            .args(["cat-file", "commit", "HEAD"])
            .current_dir(&clone)
            .output()
            .unwrap();
        assert!(object.status.success());
        let object = String::from_utf8(object.stdout).unwrap();
        let expected_subject = if clean {
            "[AI:codex] fix: body (BUG-1)"
        } else {
            "[AI:codex] fix: body (Refs BUG-1)"
        };
        assert_eq!(
            object.split_once("\n\n").unwrap().1,
            format!(
                "{expected_subject}\n\n{}",
                body.replace("Done (BUG-2)", "Done (Refs BUG-2)")
            )
        );
        // A direct forge squash must never gain body completion credit.
        // trace:TASK-3736 | ai:codex
        let published_body = body.replace("Done (BUG-2)", "Done (Refs BUG-2)");
        let squash = format!("{expected_subject} (#42)\n\n{published_body}");
        let ids = crate::trailer_coverage::commit_completion_ids(&squash);
        assert_eq!(
            ids,
            if clean {
                vec!["BUG-1".to_string()]
            } else {
                Vec::new()
            }
        );
        if !clean {
            assert_eq!(
                git_ok(&clone, &["log", "-1", "--format=%s"]),
                "[AI:codex] fix: body (Refs BUG-1)"
            );
        }
        let output = std::process::Command::new("bash")
            .arg(&script)
            .arg(&base)
            .current_dir(&clone)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("allowed by"));
    }
}

// trace:TASK-2902 | ai:codex
#[test]
fn task_2902_stale_invalid_and_mismatched_declarations_refuse_before_commit() {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "stale", "c0ffee290202", "stale");
    let path = clone.join(".aida/native-publication.json");
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    crate::native_publication::declare(
        &clone,
        None,
        "[AI:codex] feat: slice (Refs BUG-1)",
        false,
        false,
    )
    .unwrap();
    let old = std::fs::read(&path).unwrap();
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    assert!(!path.exists());
    for bytes in [old, b"invalid JSON".to_vec()] {
        std::fs::write(&path, bytes).unwrap();
        let result = crate::ship_from_seat::post_exit_commit(
            &fx.main,
            &clone,
            "BUG-1",
            "test",
            true,
            &commit_never,
        );
        assert!(
            matches!(result, crate::ship_from_seat::PostExitCommit::Failed(_)),
            "{result:?}"
        );
    }
    for subject in [
        "no trailer",
        "slice (Refs BUG-1 BUG-2)",
        "slice (BUG-2)",
        "slice (BUG-1)\nbody",
    ] {
        assert!(
            crate::native_publication::declare(&clone, None, subject, false, false).is_err(),
            "{subject}"
        );
    }
    // A seat can edit the JSON after declaration: the host must validate the
    // body again before invoking its commit callback.
    // trace:BUG-2493 | ai:codex
    let subject = "fix: body validation (BUG-1)";
    crate::native_publication::declare(&clone, None, subject, false, false).unwrap();
    let mut declaration: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    declaration["body"] = serde_json::json!("Help-Golden: unchanged\n\0hidden");
    std::fs::write(&path, serde_json::to_vec(&declaration).unwrap()).unwrap();
    let head = git_ok(&clone, &["rev-parse", "HEAD"]);
    let result = crate::ship_from_seat::post_exit_commit(
        &fx.main,
        &clone,
        "BUG-1",
        "test",
        true,
        &commit_never,
    );
    assert!(
        matches!(result, crate::ship_from_seat::PostExitCommit::Failed(_)),
        "{result:?}"
    );
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), head);
    for scope in ["EPIC-1", "BUG-1 BUG-2", "unknown"] {
        let result = crate::ship_from_seat::post_exit_commit(
            &fx.main,
            &clone,
            scope,
            "test",
            true,
            &commit_never,
        );
        assert!(
            matches!(result, crate::ship_from_seat::PostExitCommit::Failed(_)),
            "{result:?}"
        );
    }
}

// trace:TASK-2902 | ai:codex
#[test]
fn task_2902_lease_scope_and_veto_precede_declaration_or_commit() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Native publication vetoed for BUG-1 by punt/hold"),
            "{stderr}"
        );
        assert!(
            stderr.contains("pending work remains uncommitted"),
            "{stderr}"
        );
        // trace:BUG-2675 | ai:codex
        assert!(
            stderr.contains("PUBLISH SKIPPED: implementer held (manual gate)"),
            "{stderr}"
        );
        return;
    }
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "bound", "c0ffee290203", "bound");
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    let path = clone.join(".aida/native-publication.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "malformed declaration").unwrap();
    let mut store = aida_core::RequirementsStore::new();
    store.requirements.push(title_spec("Implement bug"));
    let mut other = title_spec("Other work");
    other.spec_id = Some("BUG-2".into());
    store.requirements.push(other);
    let mut epic = title_spec("Container");
    epic.spec_id = Some("EPIC-1".into());
    epic.req_type = aida_core::RequirementType::Epic;
    store.requirements.push(epic);
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let lease_path = crate::lease_path(&fx.main, "c0ffee290203");
    let original = std::fs::read_to_string(&lease_path).unwrap();
    for scope in ["BUG-2", "EPIC-1", "BUG-1 BUG-2", "missing"] {
        std::fs::write(
            &lease_path,
            original.replace("scope = \"BUG-1\"", &format!("scope = \"{scope}\"")),
        )
        .unwrap();
        let result = crate::ship_from_seat::post_exit_commit(
            &fx.main,
            &clone,
            "BUG-1",
            "test",
            true,
            &commit_never,
        );
        assert!(
            matches!(result, crate::ship_from_seat::PostExitCommit::Failed(_)),
            "{scope}: {result:?}"
        );
    }
    std::fs::write(lease_path, original).unwrap();
    crate::punt::write_hold_signal(
        &crate::punt::hold_signal_path(&fx.main, "BUG-1"),
        &crate::punt::HoldSignal {
            spec: "BUG-1".into(),
            spec_key: None,
            branch: "bound".into(),
            reason: Some("manual gate".into()),
        },
    )
    .unwrap();
    assert_eq!(
        crate::ship_from_seat::post_exit_commit(
            &fx.main,
            &clone,
            "BUG-1",
            "test",
            true,
            &commit_never
        ),
        crate::ship_from_seat::PostExitCommit::Clean
    );
}

// trace:TASK-2902 | ai:codex
#[test]
fn task_2902_native_ship_message_records_only_and_dry_run_does_not_write() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "command", "c0ffee290204", "command");
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    let _env = crate::test_env::EnvVarGuard::set("AIDA_CONTAINMENT_POSTURE", "native");
    std::env::set_current_dir(&clone).unwrap();
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let pending = git_ok(&clone, &["status", "--porcelain"]);
    let crate::cmdkit::Handler::Early(run) = crate::pr_cmd::SHIP.run else {
        panic!("ship is an early command");
    };
    let ctx = crate::cmdkit::DispatchCtx {
        globals: None,
        store: None,
    };
    let subject = "[AI:codex] feat(seat): partial slice (Refs BUG-1)";
    let command = || (crate::pr_cmd::SHIP.command)();
    let path = clone.join(".aida/native-publication.json");
    let preview = command()
        .try_get_matches_from(["ship", "-m", subject, "--dry-run"])
        .unwrap();
    run(&preview, &ctx).unwrap();
    assert!(!path.exists());
    let declare = command()
        .try_get_matches_from(["ship", "BUG-1", "-m", subject])
        .unwrap();
    run(&declare, &ctx).unwrap();
    assert_eq!(
        crate::native_publication::read(&fx.main, &clone, "BUG-1")
            .unwrap()
            .as_deref(),
        Some(subject)
    );
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
    assert_eq!(git_ok(&clone, &["status", "--porcelain"]), pending);
    // trace:BUG-2493 | ai:codex
    let body_file = fx.main.join("body.txt");
    std::fs::write(&body_file, "Help-Golden: unchanged\n").unwrap();
    let declare = command()
        .try_get_matches_from([
            "ship",
            "-m",
            subject,
            "--commit-body-file",
            body_file.to_str().unwrap(),
        ])
        .unwrap();
    run(&declare, &ctx).unwrap();
    assert_eq!(
        crate::native_publication::read(&fx.main, &clone, "BUG-1")
            .unwrap()
            .unwrap(),
        format!("{subject}\n\nHelp-Golden: unchanged\n")
    );
    let missing = command()
        .try_get_matches_from(["ship", "--commit-body-file", body_file.to_str().unwrap()])
        .unwrap();
    assert!(run(&missing, &ctx).is_err());
    let host = command()
        .try_get_matches_from([
            "ship",
            "--from-seat",
            clone.to_str().unwrap(),
            "--commit-pending",
            subject,
            "--commit-body-file",
            body_file.to_str().unwrap(),
        ])
        .unwrap();
    use clap::FromArgMatches;
    assert_eq!(
        crate::pr_cmd::ShipArgs::from_arg_matches(&host)
            .unwrap()
            .commit_body_file,
        Some(body_file.clone())
    );
    // Test the same assembly used to populate FromSeatOptions in run_ship.
    let host_args = crate::pr_cmd::ShipArgs::from_arg_matches(&host).unwrap();
    assert_eq!(
        crate::pr_cmd::ship_messages(&host_args, false).unwrap(),
        (None, Some(format!("{subject}\n\nHelp-Golden: unchanged\n")))
    );
    for argv in [
        vec![
            "ship",
            "--from-seat",
            clone.to_str().unwrap(),
            "--commit-body-file",
            body_file.to_str().unwrap(),
        ],
        vec![
            "ship",
            "-m",
            subject,
            "--commit-body-file",
            body_file.to_str().unwrap(),
        ],
    ] {
        let parsed = command().try_get_matches_from(argv).unwrap();
        let args = crate::pr_cmd::ShipArgs::from_arg_matches(&parsed).unwrap();
        assert!(crate::pr_cmd::ship_messages(&args, false)
            .unwrap_err()
            .to_string()
            .contains("requires native -m or --from-seat --commit-pending"));
    }
    let no_message = command().try_get_matches_from(["ship"]).unwrap();
    assert!(run(&no_message, &ctx).is_err());
}

// trace:BUG-3122 | ai:codex
fn check_body_hint(body: Option<&str>, refs: &[&str], dry_run: bool, repeat: bool, notes: usize) {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8(out.stderr).unwrap();
        let note = "note: no text for the pull request was given. Write it to a UTF-8 file outside the checkout and repeat this command with --commit-body-file <file>.";
        assert_eq!(
            stderr.lines().filter(|line| *line == note).count(),
            notes,
            "{stderr}"
        );
        return;
    }
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "hint", "c0ffee312201", "feat/hint");
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    for name in refs {
        git_ok(
            &clone,
            &["update-ref", &format!("refs/remotes/origin/{name}"), "HEAD"],
        );
    }
    if refs.len() > 1 {
        git_ok(&clone, &["pack-refs", "--all"]);
        assert!(!clone.join(".git/refs/remotes/origin/feat").exists());
        let packed = clone.join(".git/packed-refs");
        let mut text = std::fs::read_to_string(&packed).unwrap();
        let oid = text.lines().find(|l| l.contains(refs[0])).unwrap()[..40].to_string();
        for n in 0..1200 {
            text.push_str(&format!("{oid} refs/remotes/origin/zz/made-up-{n:04}\n"));
        }
        assert!(text.len() > 64 * 1024);
        std::fs::write(&packed, text).unwrap();
    }
    let _env = crate::test_env::EnvVarGuard::set("AIDA_CONTAINMENT_POSTURE", "native");
    std::env::set_current_dir(&clone).unwrap();
    let crate::cmdkit::Handler::Early(run) = crate::pr_cmd::SHIP.run else {
        panic!("ship is an early command");
    };
    let subject = "[AI:codex] feat: example (BUG-1)";
    let mut argv = vec!["ship", "-m", subject];
    let declare = |args: &[&str]| {
        let parsed = (crate::pr_cmd::SHIP.command)()
            .try_get_matches_from(args)
            .unwrap();
        run(
            &parsed,
            &crate::cmdkit::DispatchCtx {
                globals: None,
                store: None,
            },
        )
        .unwrap();
    };
    if repeat {
        declare(&argv);
        assert!(crate::native_publication::read(&fx.main, &clone, "BUG-1")
            .unwrap()
            .is_some());
    }
    let file = fx.main.join("body.txt");
    if let Some(text) = body {
        std::fs::write(&file, text).unwrap();
        argv.extend(["--commit-body-file", file.to_str().unwrap()]);
    }
    if dry_run {
        argv.push("--dry-run");
    }
    declare(&argv);
    let recorded = crate::native_publication::read(&fx.main, &clone, "BUG-1").unwrap();
    assert_eq!(
        recorded,
        (!dry_run).then(|| crate::native_publication::join_message(subject, body))
    );
}

#[test]
fn bug_3122_missing_body() {
    check_body_hint(None, &[], false, false, 1);
}

#[test]
fn bug_3122_text_body() {
    check_body_hint(Some("Changed the output."), &[], false, false, 0);
}

#[test]
fn bug_3122_blank_body() {
    check_body_hint(Some("\n \t\n"), &[], false, false, 1);
}

#[test]
fn bug_3122_published_branch() {
    check_body_hint(None, &["feat/hint"], false, false, 0);
}

#[test]
fn bug_3122_published_branch_only_packed() {
    check_body_hint(None, &["feat/hint", "feat/other"], false, false, 0);
}

#[test]
fn bug_3122_neighbours_are_not_the_branch() {
    let names = ["feat/hint-2", "feat/a-hint", "my/feat/hint", "hint"];
    check_body_hint(None, &names, false, false, 1);
}

#[test]
fn bug_3122_dry_run() {
    check_body_hint(None, &[], true, false, 1);
}

#[test]
fn bug_3122_repeat_with_body() {
    check_body_hint(Some("Changed the output."), &[], false, true, 1);
}

// trace:BUG-2493 | ai:codex
#[test]
fn bug_2493_body_file_errors_validate_usage_before_reading_and_name_path() {
    use clap::FromArgMatches;
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-body.txt");
    let command = || (crate::pr_cmd::SHIP.command)();
    let parse = |argv: Vec<&str>| {
        let matches = command().try_get_matches_from(argv).unwrap();
        crate::pr_cmd::ShipArgs::from_arg_matches(&matches).unwrap()
    };
    let path = missing.to_str().unwrap();
    // trace:BUG-2493 | ai:codex
    // An inline native body must not bypass the documented file surface.
    for message in ["subject\n\nHelp-Golden: unchanged", "subject\rhidden"] {
        let args = parse(vec!["ship", "-m", message]);
        assert_eq!(
            crate::pr_cmd::ship_messages(&args, true)
                .unwrap_err()
                .to_string(),
            "native -m requires a single-line subject; use --commit-body-file for the body"
        );
    }
    for (argv, native) in [
        (vec!["ship", "--commit-body-file", path], true),
        (
            vec!["ship", "-m", "subject", "--commit-body-file", path],
            false,
        ),
        (
            vec!["ship", "--from-seat", "seat", "--commit-body-file", path],
            false,
        ),
    ] {
        let error = crate::pr_cmd::ship_messages(&parse(argv), native).unwrap_err();
        assert_eq!(
            error.to_string(),
            "--commit-body-file requires native -m or --from-seat --commit-pending"
        );
    }
    for (argv, native) in [
        (
            vec!["ship", "-m", "subject", "--commit-body-file", path],
            true,
        ),
        (
            vec![
                "ship",
                "--from-seat",
                "seat",
                "--commit-pending",
                "subject",
                "--commit-body-file",
                path,
            ],
            false,
        ),
    ] {
        let mut args = parse(argv);
        for expected_kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::InvalidData,
        ] {
            if expected_kind == std::io::ErrorKind::InvalidData {
                std::fs::write(&missing, [0xff]).unwrap();
            }
            let error = crate::pr_cmd::ship_messages(&args, native).unwrap_err();
            assert!(error.to_string().contains("--commit-body-file"));
            assert!(error.to_string().contains(path));
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                expected_kind
            );
        }
        // trace:BUG-2493 | ai:codex
        // Both authoring paths reject unsafe messages before publication.
        std::fs::write(&missing, "Help-Golden: unchanged\n\0hidden").unwrap();
        assert_eq!(
            crate::pr_cmd::ship_messages(&args, native)
                .unwrap_err()
                .to_string(),
            "commit body contains NUL"
        );
        std::fs::write(&missing, "Help-Golden: unchanged\n").unwrap();
        let subject = args
            .message
            .as_mut()
            .or(args.commit_pending.as_mut())
            .unwrap();
        subject.push_str("\nhidden subject");
        assert_eq!(
            crate::pr_cmd::ship_messages(&args, native)
                .unwrap_err()
                .to_string(),
            if native {
                "native -m requires a single-line subject; use --commit-body-file for the body"
            } else {
                "--commit-body-file requires a single-line subject"
            }
        );
        std::fs::remove_file(&missing).unwrap();
    }
}

// trace:TASK-2902 trace:BUG-2459 | ai:codex
#[test]
fn task_2902_post_exit_uses_canonical_display_id_for_origin_scope() {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "origin", "c0ffee290205", "origin");
    let origin = "BUG-b6b1278890774ef993d2ebc327862470-021";
    let mut map = aida_core::node_alias::NodeAliasMap::default();
    map.bindings.push(aida_core::node_alias::NodeAliasBinding {
        label: "HOME".into(),
        node: "b6b1278890774ef993d2ebc327862470".into(),
        retired: false,
    });
    let _map = aida_core::node_alias::install_for_thread(map);
    let mut store = aida_core::RequirementsStore::new();
    let mut req = title_spec("Canonical publication");
    req.spec_id = Some(origin.into());
    req.agreed_id = Some("BUG-1".into());
    store.requirements.push(req);
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .save(&store)
        .unwrap();
    let lease_path = crate::lease_path(&fx.main, "c0ffee290205");
    let lease = std::fs::read_to_string(&lease_path)
        .unwrap()
        .replace("scope = \"BUG-1\"", &format!("scope = \"{origin}\""));
    std::fs::write(lease_path, lease).unwrap();
    for (clean, suffix) in [(true, "(BUG-1)"), (false, "(Refs BUG-1)")] {
        std::fs::write(clone.join("canonical.txt"), suffix).unwrap();
        let result = crate::ship_from_seat::post_exit_commit(
            &fx.main,
            &clone,
            origin,
            "canonical",
            clean,
            &test_commit,
        );
        assert!(
            matches!(result, crate::ship_from_seat::PostExitCommit::Committed(_)),
            "{result:?}"
        );
        let subject = git_ok(&clone, &["log", "-1", "--format=%s"]);
        assert!(subject.ends_with(suffix), "{subject}");
        crate::ship_from_seat::pending_message_check(&fx.main, &subject, Some("BUG-1")).unwrap();
        assert!(!subject.contains("HOME"));
    }
}

// trace:TASK-2902 | ai:codex
#[test]
fn task_2902_rotation_retains_intent_and_lease_release_cleans_binding() {
    for generation in [None, Some(1)] {
        let fx = fixture();
        let lease = "c0ffee290206";
        let clone = seat_with_publication_pending(&fx, "rotation", lease, "rotation");
        let requested = "[AI:codex] fix: partial rotation (Refs BUG-1)";
        crate::native_publication::prepare_generation(&fx.main, &clone, generation).unwrap();
        crate::native_publication::declare(&clone, None, requested, false, false).unwrap();
        let expected = fx
            .main
            .join(format!(".aida/native-publications/{lease}.json"));
        let binding = std::fs::read(&expected).unwrap();
        for generation in [2, 3] {
            crate::native_publication::prepare_generation(&fx.main, &clone, Some(generation))
                .unwrap();
            assert_eq!(std::fs::read(&expected).unwrap(), binding);
            assert_eq!(
                crate::native_publication::read(&fx.main, &clone, "BUG-1")
                    .unwrap()
                    .as_deref(),
                Some(requested)
            );
        }
        let result = crate::ship_from_seat::post_exit_commit(
            &fx.main,
            &clone,
            "BUG-1",
            "rotation",
            true,
            &test_commit,
        );
        assert!(
            matches!(result, crate::ship_from_seat::PostExitCommit::Committed(_)),
            "{result:?}"
        );
        assert_eq!(git_ok(&clone, &["log", "-1", "--format=%s"]), requested);
        crate::native_publication::prepare_generation(&fx.main, &clone, generation).unwrap();
        assert!(!clone.join(".aida/native-publication.json").exists());
        assert_ne!(std::fs::read(&expected).unwrap(), binding);
        if generation.is_some() {
            assert!(crate::remove_session_lease_record_only(
                &fx.main, lease, false
            ));
        } else {
            crate::session_reap::release_lease_files(&fx.main, lease);
        }
        assert!(!expected.exists());
    }
}

/// Hit each real launch entry point with an unwritable binding destination.
/// Setup must clear stale seat intent, then refuse before a child can spawn.
/// Queue resume also clears stale signals before an earlier policy refusal.
// trace:TASK-2902 | ai:codex
// trace:BUG-2488 | ai:codex
#[test]
fn task_2902_launch_paths_preserve_signals_on_refused_spawn() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::agent_launch::{AgentLaunchConfig, AgentLaunchPlan, AgentPromptStyle, RotationEnv};
    use crate::session::HeadlessVendor;
    let fx = fixture();
    // trace:TASK-3133 | ai:codex
    let _space = crate::machine_readiness::test_lane_available_bytes(100 * 1024 * 1024 * 1024);
    std::fs::create_dir_all(fx.main.join(".aida")).unwrap();
    // Use the smallest supported fixture floor so this reaches publication setup.
    // trace:TASK-3133 | ai:codex
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "[contained.vendors]\ncodex = \"native\"\n\n[doctor.disk_headroom]\nmin_free_gib = 1\n",
    )
    .unwrap();
    git_ok(&fx.main, &["add", ".aida/config.toml"]);
    git_ok(&fx.main, &["commit", "-qm", "native policy"]);
    git_ok(
        &fx.main,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    crate::machine_readiness::lane_disk_preflight(&fx.main)
        .expect("fixture headroom must satisfy the configured launch floor");
    let lease = "c0ffee290207";
    let clone = seat_with_publication_pending(&fx, "launches", lease, "launches");
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_OS_WRAP", Some("0")),
        ("AIDA_CONTAINED", None),
        ("AIDA_AGENT_CMD", Some("/bin/true")),
        ("AIDA_HOME", Some(fx.root.to_str().unwrap())),
        ("HOME", Some(fx.root.to_str().unwrap())),
        ("AIDA_SESSION_GRANT", None),
        ("AIDA_SESSION_ROLE", None),
    ]);
    let _cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: crate::codex_native_sandbox::CODEX_NATIVE_POSTURE
            .iter()
            .map(|s| s.to_string())
            .collect(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: fx.main.clone(),
        launch_cwd: clone.clone(),
        role: Some("implementer".into()),
        role_instance: crate::role::RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("BUG-1".into()),
        name: "publication-test".into(),
        lease_id: Some(lease.into()),
        native_session_id: None,
        resumed_from: None,
    };
    let binding = fx
        .main
        .join(format!(".aida/native-publications/{lease}.json"));
    std::fs::create_dir_all(&binding).unwrap();
    let declaration = clone.join(".aida/native-publication.json");
    std::fs::create_dir_all(declaration.parent().unwrap()).unwrap();
    let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
        cause: "test".into(),
    };
    let tee = crate::headless_tee::TeeOptions {
        enabled: false,
        label: None,
    };
    let binary = Path::new("/bin/true");
    for path in [
        "standalone",
        "drain",
        "resume",
        "queue-resume",
        "bg",
        "worker",
        "generation",
        "nonrotating",
    ] {
        std::fs::write(&declaration, "stale declaration").unwrap();
        let stale_signals = [
            crate::punt::signal_path(&clone, "BUG-1"),
            crate::punt::hold_signal_path(&clone, "BUG-1"),
            crate::punt::signal_path(&fx.main, "BUG-1"),
            crate::punt::hold_signal_path(&fx.main, "BUG-1"),
        ];
        if matches!(path, "standalone" | "drain" | "queue-resume") {
            for signal in &stale_signals {
                std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
                if signal.parent().unwrap().ends_with("pr-holds") {
                    crate::punt::write_hold_signal(
                        signal,
                        &crate::punt::HoldSignal {
                            spec: "BUG-1".into(),
                            branch: "launches".into(),
                            reason: Some("persisted manual gate".into()),
                            spec_key: None,
                        },
                    )
                    .unwrap();
                } else {
                    std::fs::write(signal, "stale signal").unwrap();
                }
            }
        }
        let error = match path {
            "standalone" => {
                crate::standalone_implementer::run_for_test(crate::standalone_implementer::Launch {
                    project_root: &fx.main,
                    vendor: HeadlessVendor::Codex,
                    prompt: "go",
                    session_id: "test",
                    spec: "BUG-1",
                    lease_id: lease,
                    branch: "launches",
                    contained: false,
                    child_grant: &grant,
                    host_main: Some(&fx.main),
                    no_publish: false,
                })
                .err()
            }
            "drain" => crate::session::run_vendor_headless_to_exit(
                Some(&fx.main),
                HeadlessVendor::Codex,
                "go",
                "test",
                &fx.root.join("log"),
                &tee,
                false,
                Some(lease),
                "implementer",
                &grant,
                Some((&clone, "launches")),
                true,
                None,
            )
            .err(),
            "resume" => crate::session::spawn_vendor_headless_resume_granted(
                Some(&fx.main),
                &crate::session::HeadlessResume {
                    vendor: HeadlessVendor::Codex,
                    session_id: "test",
                    resume_id: "test",
                },
                "go",
                &fx.root.join("log"),
                &clone,
                &tee,
                false,
                "implementer",
                None,
            )
            .err(),
            "queue-resume" => crate::queue_cmd::run_queue_resume_to_exit(
                Some(&fx.main),
                &crate::session::HeadlessResume {
                    vendor: HeadlessVendor::Codex,
                    session_id: "test",
                    resume_id: "test",
                },
                "go",
                &fx.root.join("log"),
                &clone,
                &tee,
                true,
                "implementer",
                (&fx.main, "BUG-1", lease),
                false,
            )
            .err(),
            "bg" => {
                crate::agent_launch::build_agent_new_bg_command(binary, &config, &plan, &[], None)
                    .err()
            }
            "worker" => crate::agent_launch::agent_codex_background::publication_test_worker_exec(
                binary, &config, &plan,
            )
            .err(),
            _ => crate::agent_launch::run_agent_generation(
                binary,
                &config,
                &plan,
                None,
                &[],
                None,
                false,
                false,
                None,
                (path == "generation").then(|| RotationEnv::for_publication_test(1)),
                || panic!("child spawned before binding refusal"),
            )
            .err(),
        };
        let error = error.unwrap_or_else(|| panic!("{path} should refuse a binding write failure"));
        // Admission failure retains a typed receipt and never claims spawn.
        // trace:STORY-2690 | ai:codex
        if path == "standalone" {
            let receipts: Vec<_> = std::fs::read_dir(fx.main.join(".aida/lane-results"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(receipts.len(), 1);
            let receipt: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&receipts[0]).unwrap()).unwrap();
            assert_eq!(receipt["result"], "refused-before-start");
            assert_eq!(receipt["started"], false);
            assert_eq!(receipt["detail"].as_str().unwrap(), format!("{error:#}"));
        }
        if matches!(path, "standalone" | "drain" | "queue-resume") {
            for signal in &stale_signals {
                assert!(
                    signal.exists(),
                    "{path} consumed {} before spawn",
                    signal.display()
                );
            }
        }
        if path == "queue-resume" {
            // This clone has no trusted native policy of its own. Admission
            // must retain its old signals when policy preflight refuses
            // before publication binding setup or vendor spawn.
            assert!(
                format!("{error:#}").contains("cannot run an AIDA-contained session"),
                "{error:#}"
            );
            assert!(declaration.exists());
            let marker = crate::punt::hold_signal_path(&fx.main, "BUG-1");
            assert!(crate::queue_cmd::held_resume_reentry_allowed(
                true,
                &aida_core::RequirementStatus::Done,
                crate::punt::read_hold_signal(&marker).is_some()
            ));
            // The same held resume remains admissible after another refusal.
            let retry = crate::queue_cmd::run_queue_resume_to_exit(
                Some(&fx.main),
                &crate::session::HeadlessResume {
                    vendor: HeadlessVendor::Codex,
                    session_id: "test",
                    resume_id: "test",
                },
                "go",
                &fx.root.join("log"),
                &clone,
                &tee,
                true,
                "implementer",
                (&fx.main, "BUG-1", lease),
                false,
            );
            assert!(retry.is_err());
            assert!(crate::queue_cmd::held_resume_reentry_allowed(
                true,
                &aida_core::RequirementStatus::Done,
                crate::punt::read_hold_signal(&marker).is_some()
            ));
            continue;
        }
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error()),
            Some(libc::EISDIR),
            "{path} must attempt to write its host binding: {error:#}",
        );
        assert!(
            !declaration.exists(),
            "{path} did not clear stale publication intent: {error:?}"
        );
    }
    // A later generation must reach the ordinary launch checks without
    // touching intent, even when binding setup would fail. Missing executable
    // keeps this a launch-boundary test with no real vendor child.
    std::fs::write(&declaration, "generation-one declaration").unwrap();
    let result = crate::agent_launch::run_agent_generation(
        Path::new("/aida-test-missing-codex"),
        &config,
        &plan,
        None,
        &[],
        None,
        false,
        false,
        None,
        Some(RotationEnv::for_publication_test(2)),
        || panic!("missing vendor must not spawn"),
    );
    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(&declaration).unwrap(),
        "generation-one declaration"
    );
}

// Exercise the automatic import fence, real bundle/push/forge path and receipt
// release together. Only the gate and forge I/O use injected test effects.
// trace:STORY-b6b1278890774ef993d2ebc327862470-563.acb1c30b | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-563.ac897346 | ai:codex
#[test]
fn story_2640_fast_gate_native_publishes_exact_checked_tip_and_releases_review() {
    let fx = fixture();
    let (clone, tip) = seat_with_commit(
        &fx,
        "fast-gate",
        "c0ffee264001",
        "native-gated",
        "fix: checked change (BUG-1)",
    );
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| {},
    };
    let reservation = crate::lane_fast_gate::reserve(&fx.main, "native-gated").unwrap();
    crate::lane_fast_gate::native_rounds(
        &fx.main,
        "native-gated",
        || Ok(Some((tip.clone(), "pass".into(), String::new()))),
        |_| panic!("green gate must not repair"),
    )
    .unwrap();
    // A green gate must not turn a failed bundle/publication into a successful
    // lane result. Exercise the same error wrapper used by all native exits.
    // trace:STORY-2640 | ai:codex
    let failed_deps = crate::ship_from_seat::Deps {
        bundle: &|_, _, _| anyhow::bail!("bundle import refused"),
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| {},
    };
    let failed = crate::lane_fast_gate::publication_result(
        &fx.main,
        "native-gated",
        crate::ship_from_seat::run_from_with_reconciliation(
            &fx.main,
            opts(&clone, false, false),
            &failed_deps,
            false,
            true,
        ),
    );
    assert!(format!("{:#}", failed.unwrap_err()).contains("bundle import refused"));
    assert_eq!(
        crate::lane_fast_gate::marker(&fx.main, "native-gated"),
        "pass"
    );
    assert!(!crate::lane_fast_gate::blocks_review(&fx.main, "native-gated").unwrap());
    assert!(forge.opened.lock().unwrap().is_empty());
    crate::lane_fast_gate::native_rounds(
        &fx.main,
        "native-gated",
        || Ok(Some((tip.clone(), "pass".into(), String::new()))),
        |_| panic!("green gate must not repair"),
    )
    .unwrap();
    crate::ship_from_seat::run_from_with_reconciliation(
        &fx.main,
        opts(&clone, false, false),
        &deps,
        false,
        true,
    )
    .unwrap();
    crate::lane_fast_gate::finish_publication(&fx.main, "native-gated", || {
        assert_eq!(forge.opened.lock().unwrap().len(), 1);
        assert_eq!(
            git_ok(&fx.origin, &["rev-parse", "refs/heads/native-gated"]),
            tip
        );
        assert!(crate::lane_fast_gate::blocks_review(
            &fx.main,
            "native-gated"
        )?);
        Ok(())
    })
    .unwrap();
    drop(reservation);
    assert!(!crate::lane_fast_gate::blocks_review(&fx.main, "native-gated").unwrap());
    assert_eq!(
        crate::lane_fast_gate::result_line(&fx.main, "native-gated", "implementer: pr=77"),
        "implementer: pr=77 fast_gate=pass"
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-563.ac486725 | ai:codex
#[test]
fn story_2640_fast_gate_real_lane_exit_paths_settle_reservations() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::session::{HeadlessResume, HeadlessVendor};
    let fx = fixture();
    // trace:TASK-3133 | ai:codex
    crate::test_env::write_project_config_fixture(
        &fx.main,
        "[doctor.disk_headroom]\nmin_free_gib = 1\n",
    );
    let _space = crate::machine_readiness::test_lane_available_bytes(100 * 1024 * 1024 * 1024);
    crate::machine_readiness::lane_disk_preflight(&fx.main)
        .expect("fixture headroom must satisfy the configured launch floor");
    let lease = "c0ffee264002";
    let branch = "gate-exits";
    let clone = seat_with_publication_pending(&fx, "gate-exits", lease, branch);
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &fx.main,
        "advisor",
        &["implementer"],
        &[
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
            ("AIDA_AGENT_CMD", Some("/aida-missing-test-vendor")),
        ],
    );
    let _cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    let tee = crate::headless_tee::TeeOptions {
        enabled: false,
        label: None,
    };
    for path in ["standalone", "drain", "resume"] {
        let child = crate::gate::seat_authority::issue_child(
            &fx.main,
            "implementer",
            crate::test_env::HERMETIC_TEST_USER,
        )
        .unwrap();
        let child_id = child.id.clone();
        let grant = crate::gate::seat_authority::HeadlessChildGrant::Issued(child);
        crate::lane_fast_gate::begin(&fx.main, branch).unwrap();
        let error = match path {
            "standalone" => {
                crate::standalone_implementer::run_for_test(crate::standalone_implementer::Launch {
                    project_root: &fx.main,
                    vendor: HeadlessVendor::Codex,
                    prompt: "go",
                    session_id: "test",
                    spec: "BUG-1",
                    lease_id: lease,
                    branch,
                    contained: false,
                    child_grant: &grant,
                    host_main: Some(&fx.main),
                    no_publish: false,
                })
                .err()
            }
            "drain" => crate::session::run_vendor_headless_to_exit(
                Some(&fx.main),
                HeadlessVendor::Codex,
                "go",
                "test",
                &fx.root.join("log"),
                &tee,
                false,
                Some(lease),
                "implementer",
                &grant,
                Some((&clone, branch)),
                true,
                None,
            )
            .err(),
            _ => crate::queue_cmd::run_queue_resume_to_exit(
                Some(&fx.main),
                &HeadlessResume {
                    vendor: HeadlessVendor::Codex,
                    session_id: "test",
                    resume_id: "test",
                },
                "go",
                &fx.root.join("log"),
                &clone,
                &tee,
                false,
                "implementer",
                (&fx.main, "BUG-1", lease),
                false,
            )
            .err(),
        };
        assert!(error.is_some(), "{path} must refuse the missing vendor");
        if path != "resume" {
            assert!(
                !crate::gate::seat_authority::revoke_by_id(&child_id).unwrap(),
                "{path} must already have revoked its child grant"
            );
        } else {
            crate::gate::seat_authority::revoke_by_id(&child_id).unwrap();
        }
        assert_eq!(
            crate::lane_fast_gate::marker(&fx.main, branch),
            "skipped(lane-ended)",
            "{path} must reach the real reservation boundary: {error:?}"
        );
        assert!(
            !crate::lane_fast_gate::blocks_review(&fx.main, branch).unwrap(),
            "{path} left a permanent review reservation"
        );
    }
}

// trace:STORY-2640 | ai:codex
#[test]
fn story_2640_fast_gate_missing_resume_lease_preserves_vendor_status() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let vendor = fx.root.join("vendor");
    crate::test_exec::write_executable(&vendor, "#!/bin/sh\nexit 7\n");
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &fx.main,
        "advisor",
        &["implementer"],
        &[
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
            ("AIDA_AGENT_CMD", Some(vendor.to_str().unwrap())),
        ],
    );
    let _cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    let status = crate::queue_cmd::run_queue_resume_to_exit(
        Some(&fx.main),
        &crate::session::HeadlessResume {
            vendor: crate::session::HeadlessVendor::Claude,
            session_id: "test",
            resume_id: "test",
        },
        "go",
        &fx.root.join("log"),
        &fx.main,
        &crate::headless_tee::TeeOptions {
            enabled: false,
            label: None,
        },
        false,
        "implementer",
        (&fx.main, "BUG-1", "missing"),
        false,
    )
    .unwrap();
    assert_eq!(status.code(), Some(7));
}

// trace:STORY-2640 | ai:codex
#[test]
fn story_2640_fast_gate_missing_native_resume_lease_is_an_error() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let vendor = fx.root.join("vendor");
    crate::test_exec::write_executable(&vendor, "#!/bin/sh\nexit 7\n");
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &fx.main,
        "advisor",
        &["implementer"],
        &[
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
            ("AIDA_AGENT_CMD", Some(vendor.to_str().unwrap())),
        ],
    );
    let _cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    let error = crate::queue_cmd::run_queue_resume_to_exit(
        Some(&fx.main),
        &crate::session::HeadlessResume {
            vendor: crate::session::HeadlessVendor::Codex,
            session_id: "test",
            resume_id: "test",
        },
        "go",
        &fx.root.join("log"),
        &fx.main,
        &crate::headless_tee::TeeOptions {
            enabled: false,
            label: None,
        },
        true,
        "implementer",
        (&fx.main, "BUG-1", "missing"),
        false,
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("publication lease missing is missing"));
}

// trace:BUG-2504 | ai:codex
#[test]
fn bug_2504_recovery_matches_recorded_tree_kind() {
    if !bwrap_live_or_skip() {
        return;
    }
    for clone in [false, true] {
        for behind_head in [false, true] {
            let fx = fixture();
            git_ok(&fx.main, &["branch", "feat"]);
            git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
            let tree = if clone {
                leased_clone(&fx, "recovery", "c0ffee250400")
            } else {
                let tree = fx.root.join("linked-recovery");
                git_ok(
                    &fx.main,
                    &["worktree", "add", tree.to_str().unwrap(), "feat"],
                );
                tree
            };
            // Diverge main from the seat, or advance the remote PR head.
            if !behind_head {
                std::fs::write(tree.join("README.md"), "PR version\n").unwrap();
                git_ok(&tree, &["commit", "-qam", "PR diverges"]);
            }
            std::fs::write(fx.main.join("README.md"), "remote version\n").unwrap();
            git_ok(&fx.main, &["commit", "-qam", "remote advances"]);
            git_ok(
                &fx.main,
                &[
                    "push",
                    "-q",
                    "origin",
                    if behind_head { "HEAD:feat" } else { "main" },
                ],
            );
            std::fs::write(tree.join("pending"), "preserve me\n").unwrap();
            let head = git_ok(&tree, &["rev-parse", "HEAD"]);
            let error =
                prepare_leased_rework_merge(&fx.main, &tree, "feat", true, 3398, "test-lane")
                    .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("edits preserved"), "{message}");
            assert!(message.contains(tree.to_str().unwrap()), "{message}");
            if clone {
                assert!(message.contains("aida ship --from-seat"), "{message}");
                assert!(!message.contains("git -C"), "{message}");
            } else {
                assert!(message.contains("git -C"), "{message}");
                assert!(message.contains("merge origin/feat"), "{message}");
                assert!(!message.contains("aida ship --from-seat"), "{message}");
            }
            assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
            assert_eq!(
                std::fs::read_to_string(tree.join("pending")).unwrap(),
                "preserve me\n"
            );
            if behind_head {
                std::fs::remove_file(tree.join("pending")).unwrap();
                let message = format!(
                    "{:#}",
                    prepare_leased_rework_merge(&fx.main, &tree, "feat", false, 3398, "test-lane")
                        .unwrap_err()
                );
                assert!(
                    message.contains("retry pickup with its current head"),
                    "{message}"
                );
                assert!(!message.contains("--commit-pending"), "{message}");
                assert!(!message.contains("add -A"), "{message}");
            }
        }
    }
}

// trace:BUG-2504 | ai:codex
#[test]
fn bug_2504_rework_preflight_has_no_commit_recovery() {
    let fx = fixture();
    git_ok(&fx.main, &["branch", "feat"]);
    let tree = fx.root.join("linked-preflight");
    git_ok(
        &fx.main,
        &["worktree", "add", tree.to_str().unwrap(), "feat"],
    );
    std::fs::write(tree.join("README.md"), "PR version\n").unwrap();
    git_ok(&tree, &["commit", "-qam", "PR diverges"]);
    std::fs::write(fx.main.join("README.md"), "main version\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "main diverges"]);
    let merge = crate::test_git::git_command()
        .arg("-C")
        .arg(&tree)
        .args(["merge", "main"])
        .output()
        .unwrap();
    assert!(!merge.status.success());
    assert!(git_ok(&tree, &["status", "--porcelain"]).contains("UU README.md"));
    std::fs::write(tree.join("pending"), "preserve me\n").unwrap();
    let head = git_ok(&tree, &["rev-parse", "HEAD"]);
    let conflicted_contents = std::fs::read(tree.join("README.md")).unwrap();
    for branch in ["feat", "other"] {
        let message = format!(
            "{:#}",
            prepare_leased_rework_merge(&fx.main, &tree, branch, true, 3398, "test-lane")
                .unwrap_err()
        );
        assert!(
            message.contains(if branch == "feat" {
                "unfinished merge"
            } else {
                "not on the PR head branch"
            }),
            "{message}"
        );
        assert!(!message.contains("add -A"), "{message}");
        assert!(!message.contains("commit-pending"), "{message}");
        assert!(!message.contains(". ."), "{message}");
    }
    assert!(git_ok(&tree, &["status", "--porcelain"]).contains("UU README.md"));
    assert_eq!(
        std::fs::read(tree.join("README.md")).unwrap(),
        conflicted_contents
    );
    assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(tree.join("pending")).unwrap(),
        "preserve me\n"
    );
}

// trace:BUG-2504 | ai:codex
#[test]
fn bug_2504_recorded_clone_admits_clean_main_advance() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    git_ok(&fx.main, &["branch", "feat"]);
    git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
    let tree = leased_clone(&fx, "admission", "c0ffee250401");
    std::fs::write(fx.main.join("main-only"), "new main file\n").unwrap();
    git_ok(&fx.main, &["add", "main-only"]);
    git_ok(&fx.main, &["commit", "-qm", "main advances cleanly"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    std::fs::write(tree.join("pending"), "preserve me\n").unwrap();
    let head = git_ok(&tree, &["rev-parse", "HEAD"]);
    let status = git_ok(&tree, &["status", "--porcelain"]);
    assert!(
        prepare_leased_rework_merge(&fx.main, &tree, "feat", true, 3398, "test-lane")
            .unwrap()
            .is_empty()
    );
    assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_ok(&tree, &["status", "--porcelain"]), status);
    assert_eq!(
        std::fs::read_to_string(tree.join("pending")).unwrap(),
        "preserve me\n"
    );
}

// trace:BUG-2488 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-253.acc03424 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-253.acf66e50 | ai:codex
#[test]
fn bug_2488_native_signals_reach_host_and_unchanged_seat_never_bundles() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone = leased_clone(&fx, "no-change", "c0ffee248801");
    let spec = "BUG-2488";
    let (punt, hold) = crate::standalone_implementer::provision_signals(&clone, spec).unwrap();
    let mut child = std::process::Command::new("bwrap");
    child
        .args([
            "--unshare-all",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ])
        .arg("--bind")
        .arg(&clone)
        .arg(&clone)
        .arg("--ro-bind")
        .arg(clone.join(".git"))
        .arg(clone.join(".git"))
        .args([
            "--",
            "/bin/sh",
            "-c",
            "test ! -w \"$1\" && cat > \"$AIDA_PUNT_SIGNAL_FILE\"",
            "sh",
        ])
        .arg(&fx.main)
        .stdin(std::process::Stdio::piped());
    crate::standalone_implementer::apply_standalone_child_env(
        &mut child,
        "c0ffee248801",
        &punt,
        &hold,
    );
    // Drain and queue-resume commands use the same explicit seat transport.
    crate::standalone_implementer::apply_seat_signals(&mut child, &clone, spec);
    let signal_path = child
        .get_envs()
        .find(|(key, _)| *key == crate::punt::SIGNAL_FILE_ENV)
        .unwrap()
        .1
        .unwrap();
    assert!(Path::new(signal_path).starts_with(&clone));
    // The host and Git metadata are read-only, as in the native seat.
    let mut child = child.spawn().unwrap();
    serde_json::to_writer(
        child.stdin.take().unwrap(),
        &crate::punt::PuntSignal {
            spec: spec.into(),
            category: aida_core::PuntCategory::DesignFork,
            detail: "decision required".into(),
            lean: None,
        },
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    let outcome =
        crate::standalone_implementer::classify(crate::punt::read_signal(&punt), None, || {
            panic!("punt must suppress PR lookup")
        });
    assert!(matches!(
        outcome,
        crate::standalone_implementer::Outcome::Punted { .. }
    ));
    // Missing host spec/intent is deliberate: the writable-seat veto must
    // prevent even post-exit commit preparation, not merely the push.
    crate::ship_from_seat::publish_queue_exit(&fx.main, &clone, spec, "lane", true).unwrap();
    crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        spec,
        || panic!("punt must suppress commit"),
        || panic!("punt must suppress probe"),
        || panic!("punt must suppress bundle/push/forge"),
        || panic!("punt must suppress notification"),
    )
    .unwrap();
    std::fs::remove_file(crate::punt::signal_path(&fx.main, spec)).unwrap();
    std::fs::remove_file(punt).unwrap();
    let forge = crate::forge::fake::RecordingForge::new();
    let deps = crate::ship_from_seat::Deps {
        bundle: &|_, _, _| panic!("unchanged seat must never invoke bundle"),
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| panic!("unchanged seat must never publish"),
    };
    assert!(!crate::seat_clone::has_commits_beyond_base(&fx.main, &clone).unwrap());
    crate::ship_from_seat::run_from(&fx.main, opts(&clone, false, false), &deps).unwrap();
    let (line, code) = crate::standalone_implementer::report(
        &crate::standalone_implementer::classify_no_change(
            crate::standalone_implementer::Outcome::NoPr,
            true,
            || crate::seat_clone::has_commits_beyond_base(&fx.main, &clone),
        )
        .unwrap(),
        Some(0),
        None,
    );
    assert_eq!((line.as_str(), code), ("implementer: no-change", 0));
    // Positive control: commits on the seat require publication.
    git_ok(
        &clone,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "work (BUG-2488)",
        ],
    );
    assert!(crate::seat_clone::has_commits_beyond_base(&fx.main, &clone).unwrap());
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_standalone_hold_survives_seat_and_allows_held_resume() {
    let main = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    let spec = "BUG-2488";
    let (_, hold) = crate::standalone_implementer::provision_signals(tree.path(), spec).unwrap();
    crate::punt::write_hold_signal(
        &hold,
        &crate::punt::HoldSignal {
            spec: spec.into(),
            branch: "held-branch".into(),
            reason: Some("manual gate".into()),
            spec_key: None,
        },
    )
    .unwrap();
    let record: crate::punt::PuntRecord = serde_json::from_value(serde_json::json!({
        "timestamp": "2026-11-07T20:00:00Z", "spec": spec,
        "category": "design-fork", "detail": "choose design", "resolution_path": "punted"
    }))
    .unwrap();
    // Write the child ledger directly, independent of telemetry preference.
    std::fs::write(
        crate::punt::ledger_path(tree.path()),
        format!("{}\n", serde_json::to_string(&record).unwrap()),
    )
    .unwrap();
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    drop(tree);
    let marker = crate::punt::read_hold_signal(&crate::punt::hold_signal_path(main.path(), spec));
    assert!(crate::queue_cmd::held_resume_reentry_allowed(
        true,
        &aida_core::RequirementStatus::Done,
        marker.is_some()
    ));
    // Ledger retention follows the existing telemetry policy.
    if crate::usage::is_enabled(Some(main.path())) {
        assert_eq!(crate::punt::read_ledger(main.path()), vec![record]);
    }
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_reconcile_never_reopens_resolved_punts() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_TELEMETRY", Some("1")),
        (crate::events::EVENTS_DISABLE_ENV, Some("0")),
    ]);
    let main = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    let spec = "BUG-2488";
    std::fs::create_dir_all(tree.path().join(".aida")).unwrap();
    let mut record: crate::punt::PuntRecord = serde_json::from_value(serde_json::json!({
        "timestamp": "2026-11-07T20:00:00Z", "spec": "bug-2488",
        "category": "design-fork", "detail": "choose design", "resolution_path": "punted"
    }))
    .unwrap();
    let write_seat = |record: &crate::punt::PuntRecord| {
        std::fs::write(
            crate::punt::ledger_path(tree.path()),
            format!("{}\n", serde_json::to_string(record).unwrap()),
        )
        .unwrap();
    };
    write_seat(&record);
    assert!(!crate::seat_clone::is_mirrored_handshake_entry(
        main.path(),
        tree.path(),
        "? .aida/punts.jsonl"
    ));
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    assert!(crate::seat_clone::is_mirrored_handshake_entry(
        main.path(),
        tree.path(),
        "? .aida/punts.jsonl"
    ));
    assert_eq!(crate::punt::read_ledger(main.path()), vec![record.clone()]);
    assert_eq!(
        crate::punt::close_open_records(
            main.path(),
            spec,
            "advisor-resolved",
            "proceed",
            None,
            None
        )
        .unwrap(),
        1
    );
    let resolved = crate::punt::read_ledger(main.path());
    let events = std::fs::read(crate::events::events_path(main.path())).unwrap();
    // Both the lookup and identity comparison must ignore spec-ID case.
    record.spec = spec.into();
    write_seat(&record);
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    assert_eq!(crate::punt::read_ledger(main.path()), resolved);
    assert_eq!(
        std::fs::read(crate::events::events_path(main.path())).unwrap(),
        events,
        "replay must not emit another PuntFiled wake"
    );
    assert!(!crate::punt::is_open(&resolved[0]));
    assert!(crate::seat_clone::is_mirrored_handshake_entry(
        main.path(),
        tree.path(),
        "? .aida/punts.jsonl"
    ));
    let mut unrelated = record.clone();
    unrelated.spec = "BUG-OTHER".into();
    write_seat(&unrelated);
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    assert!(!crate::seat_clone::is_mirrored_handshake_entry(
        main.path(),
        tree.path(),
        "? .aida/punts.jsonl"
    ));

    // A genuinely new punt still mirrors, rather than being suppressed by spec alone.
    record.timestamp += chrono::Duration::seconds(1);
    write_seat(&record);
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    let records = crate::punt::read_ledger(main.path());
    assert_eq!(records.len(), 2);
    assert!(crate::punt::is_open(&records[1]));
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_only_mirrored_untracked_handshake_runtime_is_noise() {
    let root = tempfile::tempdir().unwrap();
    for path in [
        ".aida/punts.jsonl",
        ".aida/punt-signals/BUG-2488.json",
        ".aida/pr-holds/BUG-2488.json",
    ] {
        assert!(!crate::seat_clone::is_runtime_noise_entry(
            root.path(),
            &format!("? {path}")
        ));
        let host = tempfile::tempdir().unwrap();
        let seat_path = root.path().join(path);
        std::fs::create_dir_all(seat_path.parent().unwrap()).unwrap();
        let contents = if path.ends_with("jsonl") {
            ""
        } else {
            "signal"
        };
        std::fs::write(&seat_path, contents).unwrap();
        if !path.ends_with("jsonl") {
            assert!(!crate::seat_clone::is_mirrored_handshake_entry(
                host.path(),
                root.path(),
                &format!("? {path}")
            ));
        }
        let host_path = host.path().join(path);
        std::fs::create_dir_all(host_path.parent().unwrap()).unwrap();
        std::fs::write(host_path, contents).unwrap();
        assert!(crate::seat_clone::is_mirrored_handshake_entry(
            host.path(),
            root.path(),
            &format!("? {path}")
        ));
        assert!(!crate::seat_clone::is_runtime_noise_entry(
            root.path(),
            &format!("1 .M {path}")
        ));
    }
    assert!(!crate::seat_clone::is_runtime_noise_entry(
        root.path(),
        "? .aida/important-work"
    ));
}

// trace:BUG-2488 | ai:codex
#[test]
#[cfg(unix)]
fn bug_2488_resume_admission_consumes_host_veto_and_routes_fresh_signals() {
    let fx = fixture();
    let clone = leased_clone(&fx, "resume-signals", "c0ffee248899");
    let spec = "BUG-2488";
    for root in [&fx.main, &clone] {
        let (punt, hold) = crate::standalone_implementer::provision_signals(root, spec).unwrap();
        crate::punt::write_signal(
            &punt,
            &crate::punt::PuntSignal {
                spec: spec.into(),
                category: aida_core::PuntCategory::DesignFork,
                detail: "old punt".into(),
                lean: None,
            },
        )
        .unwrap();
        crate::punt::write_hold_signal(
            &hold,
            &crate::punt::HoldSignal {
                spec: spec.into(),
                branch: "resume-signals".into(),
                reason: Some("old hold".into()),
                spec_key: None,
            },
        )
        .unwrap();
    }
    crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        spec,
        || panic!("prior attempt is vetoed until admission"),
        || panic!("prior attempt is vetoed until admission"),
        || panic!("prior attempt is vetoed until admission"),
        || panic!("prior attempt is vetoed until admission"),
    )
    .unwrap();
    let (punt, hold) =
        crate::standalone_implementer::provision_attempt_signals(&fx.main, &clone, spec).unwrap();
    for root in [&fx.main, &clone] {
        assert!(!crate::punt::signal_path(root, spec).exists());
        assert!(!crate::punt::hold_signal_path(root, spec).exists());
    }
    let reached = std::cell::Cell::new(false);
    crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        spec,
        || {
            reached.set(true);
            crate::ship_from_seat::PostExitCommit::NotASeat
        },
        || panic!("not a publication fixture"),
        || panic!("not a publication fixture"),
        || panic!("not a publication fixture"),
    )
    .unwrap();
    assert!(
        reached.get(),
        "prior host veto must not strand resumed work"
    );
    let mut cmd = std::process::Command::new("/bin/sh");
    crate::standalone_implementer::apply_seat_signals(&mut cmd, &clone, spec);
    for (key, path) in [
        (crate::punt::SIGNAL_FILE_ENV, &punt),
        (crate::punt::HOLD_SIGNAL_FILE_ENV, &hold),
    ] {
        assert_eq!(
            cmd.get_envs().find(|(k, _)| *k == key).unwrap().1,
            Some(path.as_os_str())
        );
    }
    // A fresh resume punt must stop before commit preparation (the fixture
    // deliberately has no valid publication intent).
    cmd.args(["-c", "cat > \"$AIDA_PUNT_SIGNAL_FILE\""])
        .stdin(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    serde_json::to_writer(
        child.stdin.take().unwrap(),
        &crate::punt::PuntSignal {
            spec: spec.into(),
            category: aida_core::PuntCategory::DesignFork,
            detail: "fresh resume decision".into(),
            lean: None,
        },
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    crate::ship_from_seat::publish_queue_exit(&fx.main, &clone, spec, "lane", true).unwrap();
    assert_eq!(
        crate::punt::read_signal(&crate::punt::signal_path(&fx.main, spec))
            .unwrap()
            .detail,
        "fresh resume decision"
    );
}

// trace:BUG-2488 | ai:codex
#[test]
#[cfg(unix)]
fn bug_2488_seat_handshakes_refuse_fifo_symlink_and_oversize() {
    // A regression must fail this test, not block the entire test process.
    let name = std::thread::current().name().unwrap().replace(
        "bug_2488_seat_handshakes_refuse_fifo_symlink_and_oversize",
        "bug_2488_seat_handshake_refusals_child",
    );
    let mut child = std::process::Command::new(crate::resolve_aida_exe())
        .args(["--exact", &name, "--ignored", "--nocapture"])
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "handshake refusal child failed: {status}");
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("seat handshake read blocked on unsafe evidence");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

// trace:BUG-2488 | ai:codex
#[test]
#[cfg(unix)]
#[ignore = "runs in the watchdog-controlled parent test"]
fn bug_2488_seat_handshake_refusals_child() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    let main = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    let spec = "BUG-2488";
    let regular_target = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(regular_target.path(), "bounded regular-file contents").unwrap();
    for relative in [
        ".aida/punt-signals/BUG-2488.json",
        ".aida/pr-holds/BUG-2488.json",
        ".aida/punts.jsonl",
    ] {
        let path = tree.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for kind in ["fifo", "symlink", "regular-symlink", "oversize"] {
            match kind {
                "fifo" => {
                    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                }
                "symlink" => symlink("/dev/zero", &path).unwrap(),
                "regular-symlink" => symlink(regular_target.path(), &path).unwrap(),
                _ => std::fs::write(&path, vec![b'x'; 65537]).unwrap(),
            }
            assert!(
                crate::punt::seat_handshake_text(tree.path(), &path).is_err(),
                "{relative} {kind}"
            );
            assert!(
                crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec)
                    .is_err(),
                "{relative} {kind}"
            );
            assert!(!crate::seat_clone::is_mirrored_handshake_entry(
                main.path(),
                tree.path(),
                &format!("? {relative}")
            ));
            std::fs::remove_file(&path).unwrap();
        }
    }
    // A host-owned alias of the lease root remains supported. Links inside
    // that root are still refused (covered by the linked-parent regression).
    let aliases = tempfile::tempdir().unwrap();
    let alias = aliases.path().join("seat-alias");
    symlink(tree.path(), &alias).unwrap();
    let signal = crate::punt::PuntSignal {
        spec: spec.into(),
        category: aida_core::PuntCategory::DesignFork,
        detail: "root alias".into(),
        lean: None,
    };
    let path = crate::punt::signal_path(tree.path(), spec);
    crate::punt::write_signal(&path, &signal).unwrap();
    assert_eq!(
        crate::punt::read_seat_signal(&alias, spec).unwrap(),
        Some(signal)
    );
    std::fs::remove_file(path).unwrap();
    // Normal bounded evidence still reads; absent is not a refusal.
    assert_eq!(
        crate::punt::read_seat_signal(tree.path(), spec).unwrap(),
        None
    );
    assert!(crate::punt::read_seat_ledger(tree.path())
        .unwrap()
        .is_empty());
}

// trace:BUG-2488 | ai:codex
#[test]
#[cfg(unix)]
fn bug_2488_provision_refuses_linked_parents_without_unlinking_host_marker() {
    use std::os::unix::fs::symlink;
    for directory in [".aida", ".aida/punt-signals", ".aida/pr-holds"] {
        let main = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let spec = "BUG-2488";
        let (punt, hold) =
            crate::standalone_implementer::provision_signals(main.path(), spec).unwrap();
        std::fs::write(&punt, "host punt").unwrap();
        std::fs::write(&hold, "host hold").unwrap();
        let link = tree.path().join(directory);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(main.path().join(directory), &link).unwrap();
        assert!(crate::standalone_implementer::provision_attempt_signals(
            main.path(),
            tree.path(),
            spec
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(&punt).unwrap(), "host punt");
        assert_eq!(std::fs::read_to_string(&hold).unwrap(), "host hold");
        assert!(
            crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec)
                .is_err()
        );
    }
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_mirroring_accepts_large_host_ledger_and_case_variant_signals() {
    let main = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    let record: crate::punt::PuntRecord = serde_json::from_value(serde_json::json!({
        "timestamp": "2026-11-07T20:00:00Z", "spec": "bug-2488",
        "category": "design-fork", "detail": "choose design", "resolution_path": "punted"
    }))
    .unwrap();
    for root in [main.path(), tree.path()] {
        std::fs::create_dir_all(root.join(".aida")).unwrap();
    }
    let row = format!("{}\n", serde_json::to_string(&record).unwrap());
    std::fs::write(crate::punt::ledger_path(main.path()), row.repeat(2000)).unwrap();
    std::fs::write(crate::punt::ledger_path(tree.path()), row).unwrap();
    assert!(
        std::fs::metadata(crate::punt::ledger_path(main.path()))
            .unwrap()
            .len()
            > 65536
    );
    assert!(crate::seat_clone::is_mirrored_handshake_entry(
        main.path(),
        tree.path(),
        "? .aida/punts.jsonl"
    ));
    for directory in ["punt-signals", "pr-holds"] {
        for (root, filename) in [
            (main.path(), "BUG-2488.json"),
            (tree.path(), "bug-2488.json"),
        ] {
            let path = root.join(".aida").join(directory).join(filename);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "identical signal").unwrap();
        }
        assert!(crate::seat_clone::is_mirrored_handshake_entry(
            main.path(),
            tree.path(),
            &format!("? .aida/{directory}/bug-2488.json")
        ));
    }
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_worktree_fallback_retains_no_pr() {
    let fx = fixture();
    let tree = fx.root.join("worktree-fallback");
    git_ok(
        &fx.main,
        &["worktree", "add", "-b", "fallback", tree.to_str().unwrap()],
    );
    let path = crate::lease_path(&fx.main, "c0ffee248877");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!(
        "id = \"c0ffee248877\"\nscope = \"BUG-2488\"\nslug = \"fallback\"\nowner = \"test\"\nworktree_path = {}\nbranch = \"fallback\"\nstarted_at = \"2026-10-16T00:00:00Z\"\nhostname = \"h\"\ntree_kind = \"worktree\"\n",
        aida_core::toml_quote::toml_string(&tree.display().to_string())
    )).unwrap();
    assert!(crate::list_leases(&fx.main)
        .iter()
        .any(|lease| lease.tree_kind == TreeKind::Worktree));
    assert!(matches!(
        crate::standalone_implementer::classify_seat_no_change(
            crate::standalone_implementer::Outcome::NoPr,
            true,
            &fx.main,
            &tree,
        )
        .unwrap(),
        crate::standalone_implementer::Outcome::NoPr
    ));
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_other_branch_work_refuses_no_change_publication() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let tree = leased_clone(&fx, "other-branch", "c0ffee248878");
    git_ok(&tree, &["checkout", "-b", "other-work"]);
    git_ok(
        &tree,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "other work",
        ],
    );
    assert!(!crate::seat_clone::has_commits_beyond_base(&fx.main, &tree).unwrap());
    let error = crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        "BUG-2488",
        || crate::ship_from_seat::PostExitCommit::Clean,
        || crate::seat_clone::probe(&fx.main, &tree),
        || crate::ship_from_seat::require_lease_branch_work(&fx.main, &tree),
        || panic!("unpushed branch work must reach publication refusal"),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("outside its leased branch"),
        "{error:#}"
    );
    assert!(tree.exists(), "unpublished work must remain available");
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_consumed_drain_punt_is_not_replayed_after_claude_resume() {
    let main = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    let spec = "BUG-2488";
    let (punt, hold) =
        crate::standalone_implementer::provision_attempt_signals(main.path(), tree.path(), spec)
            .unwrap();
    let signal = crate::punt::PuntSignal {
        spec: spec.into(),
        category: aida_core::PuntCategory::DesignFork,
        detail: "handled by advisor".into(),
        lean: None,
    };
    crate::punt::write_signal(&punt, &signal).unwrap();
    crate::punt::write_hold_signal(
        &hold,
        &crate::punt::HoldSignal {
            spec: spec.into(),
            branch: "held-work".into(),
            reason: None,
            spec_key: None,
        },
    )
    .unwrap();
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    crate::standalone_implementer::consume_punt_signal(main.path(), tree.path(), spec).unwrap();
    // Claude's resume bypasses Codex signal provisioning. Its exit still
    // reconciles the seat, which must not recreate the consumed host punt.
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    assert!(!punt.exists());
    assert!(!crate::punt::signal_path(main.path(), spec).exists());
    assert!(hold.exists());
    assert!(crate::punt::hold_signal_path(main.path(), spec).exists());
    // A genuinely new punt from a resumed child still reaches the host.
    crate::punt::write_signal(&punt, &signal).unwrap();
    crate::standalone_implementer::reconcile_signals(main.path(), tree.path(), spec).unwrap();
    assert!(crate::punt::signal_path(main.path(), spec).exists());
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_claude_resume_does_not_resurrect_cleared_hold() {
    let fx = fixture();
    let clone = leased_clone(&fx, "claude-hold-resume", "c0ffee248898");
    let lease = crate::lease_path(&fx.main, "c0ffee248898");
    let body = std::fs::read_to_string(&lease)
        .unwrap()
        .replace("TASK-2053", "BUG-2488");
    std::fs::write(lease, body).unwrap();
    let spec = "BUG-2488";
    let (_, hold) = crate::standalone_implementer::provision_signals(&clone, spec).unwrap();
    crate::punt::write_hold_signal(
        &hold,
        &crate::punt::HoldSignal {
            spec: spec.into(),
            branch: "claude-hold-resume".into(),
            reason: None,
            spec_key: None,
        },
    )
    .unwrap();
    crate::standalone_implementer::reconcile_signals(&fx.main, &clone, spec).unwrap();
    let mut cmd = std::process::Command::new("claude");
    crate::session::prepare_resume_attempt_signals(Some(&fx.main), &clone, "implementer", &mut cmd)
        .unwrap();
    // PR-open cleanup has consumed the host marker. Exit reconciliation must
    // not restore the prior attempt's seat marker.
    assert!(!crate::punt::hold_signal_path(&fx.main, spec).exists());
    crate::standalone_implementer::reconcile_signals(&fx.main, &clone, spec).unwrap();
    assert!(!crate::punt::hold_signal_path(&fx.main, spec).exists());
    assert!(!hold.exists());
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_cleanup_removes_all_case_spellings() {
    let main = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    for root in [main.path(), tree.path()] {
        for directory in ["punt-signals", "pr-holds"] {
            let directory = root.join(".aida").join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            for name in ["BUG-2488.json", "bug-2488.json"] {
                std::fs::write(directory.join(name), "{}").unwrap();
            }
        }
    }
    crate::standalone_implementer::provision_attempt_signals(main.path(), tree.path(), "BUG-2488")
        .unwrap();
    for root in [main.path(), tree.path()] {
        assert!(!crate::punt::signal_path(root, "BUG-2488").exists());
        assert!(!crate::punt::hold_signal_path(root, "BUG-2488").exists());
    }
    // Punt consumption uses the same cleanup and retains holds.
    let directory = tree.path().join(".aida/punt-signals");
    for name in ["BUG-2488.json", "bug-2488.json"] {
        std::fs::write(directory.join(name), "{}").unwrap();
    }
    crate::standalone_implementer::consume_punt_signal(main.path(), tree.path(), "BUG-2488")
        .unwrap();
    assert!(!crate::punt::signal_path(tree.path(), "BUG-2488").exists());
}

// trace:BUG-2488 | ai:codex
#[test]
fn bug_2488_punt_consumption_does_not_recreate_retired_workspace() {
    let main = tempfile::tempdir().unwrap();
    let tree = main.path().join("retired-seat");
    let punt = crate::punt::signal_path(main.path(), "BUG-2488");
    std::fs::create_dir_all(punt.parent().unwrap()).unwrap();
    std::fs::write(&punt, "{}").unwrap();
    // Consuming a punt must not traverse or create unrelated hold parents.
    std::os::unix::fs::symlink("missing", main.path().join(".aida/pr-holds")).unwrap();
    crate::standalone_implementer::consume_punt_signal(main.path(), &tree, "BUG-2488").unwrap();
    assert!(!punt.exists());
    assert!(!tree.exists());
    assert!(main.path().join(".aida/pr-holds").is_symlink());
}

// trace:STORY-2710 | ai:codex
#[test]
fn story_2710_host_regenerates_conflicted_outputs_with_read_only_git() {
    if !bwrap_live_or_skip() {
        return;
    }
    for (cloned, ledger) in [
        (false, "scripts/exec-context-legacy.json"),
        (true, "scripts/exec-context-legacy.json"),
        (false, ".aida/discipline/repair.md"),
        (true, ".aida/discipline/repair.md"),
    ] {
        let fx = fixture();
        std::fs::create_dir_all(fx.main.join("scripts")).unwrap();
        // Exercise the reported sync-templates copy case as well as the ledger.
        // The resolved master is not an original conflict path.
        // trace:STORY-2710 | ai:codex
        if ledger.starts_with(".aida/") {
            std::fs::create_dir_all(fx.main.join(".aida/discipline")).unwrap();
            std::fs::create_dir_all(fx.main.join("aida-core/templates/.aida/discipline")).unwrap();
            std::fs::write(
                fx.main
                    .join("aida-core/templates/.aida/discipline/repair.md"),
                "regenerated\n",
            )
            .unwrap();
            std::fs::write(
                fx.main.join("Makefile"),
                "sync-templates:\n\tpython3 scripts/check-exec-context.py --write-ledger\n",
            )
            .unwrap();
        }
        std::fs::write(fx.main.join(ledger), "base\n").unwrap();
        std::fs::write(
            fx.main.join("scripts/check-exec-context.py"),
            r#"import os, sys, subprocess
from pathlib import Path
if '--write-ledger' in sys.argv:
    subprocess.run(['git', 'rev-parse', '--verify', 'HEAD'], check=True, capture_output=True)
    poison = subprocess.run(['git', 'config', '--get', 'repair.seatPoison'], capture_output=True)
    assert poison.returncode == 1, 'generator consumed seat-controlled Git config'
    assert subprocess.check_output(['git', 'config', '--get', 'core.bare']).strip() == b'false'
    # Git's lock-and-rename writer must also fail, not just direct file writes.
    # trace:STORY-2710 | ai:codex
    write_config = subprocess.run(['git', 'config', '--local', 'repair.seatPoison', 'written'],
                                  capture_output=True)
    assert write_config.returncode != 0, 'generator rewrote protected Git config'
    assert subprocess.run(['git', 'config', '--get', 'repair.seatPoison'],
                          capture_output=True).returncode == 1
    subprocess.run(['git', 'show', 'HEAD:scripts/check-exec-context.py'],
                   check=True, capture_output=True)
    for key in ('GIT_DIR', 'GIT_COMMON_DIR'):
        # Both the parent metadata and the final sanitized config overlay
        # must remain read-only, including linked worktree common/config.
        for name in ('generator-escaped', 'config'):
            try:
                Path(os.environ[key], name).write_text('must refuse')
            except OSError:
                pass
            else:
                raise RuntimeError('Git metadata or sanitized config was writable')
    output = Path('scripts/exec-context-legacy.json')
    if Path('aida-core/templates/.aida/discipline/repair.md').exists():
        output = Path('.aida/discipline/repair.md')
    output.write_bytes(Path('aida-core/templates/.aida/discipline/repair.md').read_bytes()
                       if output.suffix == '.md' else b'regenerated\n')
    if Path('introduce-markers').exists():
        output.write_bytes(Path('introduce-markers').read_bytes())
    if Path('reject-regeneration').exists():
        Path('partial-generator-write').write_text('partial')
        raise RuntimeError('failure after output write')
"#,
        )
        .unwrap();
        git_ok(&fx.main, &["add", "."]);
        git_ok(&fx.main, &["commit", "-qm", "register ledger fixture"]);
        git_ok(&fx.main, &["checkout", "-qb", "feat"]);
        std::fs::write(fx.main.join(ledger), "PR\n").unwrap();
        git_ok(&fx.main, &["commit", "-qam", "PR ledger"]);
        git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
        git_ok(&fx.main, &["checkout", "main"]);
        std::fs::write(fx.main.join(ledger), "main\n").unwrap();
        git_ok(&fx.main, &["commit", "-qam", "main ledger"]);
        git_ok(&fx.main, &["push", "-q", "origin", "main"]);
        let tree = if cloned {
            let tree = leased_clone(&fx, "repair-regen", "c0ffee271001");
            let pr_head = git_ok(&fx.main, &["rev-parse", "feat"]);
            git_ok(&tree, &["reset", "--hard", &pr_head]);
            tree
        } else {
            let tree = fx.root.join("linked-regen");
            git_ok(
                &fx.main,
                &["worktree", "add", tree.to_str().unwrap(), "feat"],
            );
            tree
        };
        let head = git_ok(&tree, &["rev-parse", "HEAD"]);
        let files = prepare_leased_rework_merge(&fx.main, &tree, "feat", false, 3813, "regen-lane")
            .unwrap();
        assert_eq!(files, [ledger]);
        assert_eq!(
            std::fs::read_to_string(tree.join(ledger)).unwrap(),
            "main\n"
        );
        // Preparation restores safely; only the publication phase executes
        // source-dependent generators with metadata read-only.
        let base = git_ok(&tree, &["rev-parse", "MERGE_HEAD"]);
        // Preparation used the trusted overlay. Generation must keep it even
        // after making the parent metadata mount read-only.
        let original_config = cloned.then(|| std::fs::read(tree.join(".git/config")).unwrap());
        if cloned {
            std::fs::write(tree.join(".git/config"), "[invalid config\n").unwrap();
        }
        crate::seat_clone::regenerate_repair_outputs(
            &tree,
            &fx.main,
            &base,
            &[],
            &aida_core::exec_context::Environment::default(),
            false,
            None,
        )
        .unwrap();
        if let Some(config) = original_config {
            // A valid seat config must also stay hidden: merely tolerating a
            // malformed file does not prove Git consumed the host overlay.
            // trace:STORY-2710 | ai:codex
            let mut poisoned = config.clone();
            poisoned.extend_from_slice(b"\n[repair]\nseatPoison = visible\n");
            // Unsupported repository extensions must remain hidden as well.
            // Git rejects this config before running ordinary commands.
            // trace:STORY-2710 | ai:codex
            let unsupported = concat!(
                "[core]\nrepositoryFormatVersion = 1\n",
                "[extensions]\naidaUnsupported = true\n",
            )
            .as_bytes()
            .to_vec();
            // An include must stay hidden too: its target is readable inside
            // the sandbox, so only the overlay prevents Git loading it.
            // trace:STORY-2710 | ai:codex
            let included_config = tree.join("seat-config-include");
            std::fs::write(&included_config, "[repair]\nseatPoison = included\n").unwrap();
            let mut with_include = config.clone();
            with_include.extend_from_slice(
                format!("\n[include]\npath = {}\n", included_config.display()).as_bytes(),
            );
            for seat_config in [poisoned, unsupported, with_include] {
                std::fs::write(tree.join(".git/config"), &seat_config).unwrap();
                crate::seat_clone::regenerate_repair_outputs(
                    &tree,
                    &fx.main,
                    &base,
                    &[],
                    &aida_core::exec_context::Environment::default(),
                    false,
                    None,
                )
                .unwrap();
                // The trusted overlay must hide, rather than repair or replace,
                // the seat's config. trace:STORY-2710 | ai:codex
                assert_eq!(
                    std::fs::read(tree.join(".git/config")).unwrap(),
                    seat_config
                );
            }
            std::fs::write(tree.join(".git/config"), config).unwrap();
            std::fs::remove_file(included_config).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(tree.join(ledger)).unwrap(),
            "regenerated\n"
        );
        assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
        assert!(git_ok(&tree, &["diff", "--name-only", "--diff-filter=U"]).is_empty());
        let base = git_ok(&tree, &["rev-parse", "MERGE_HEAD"]);
        let journal = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
        assert_eq!(
            journal
                .for_tree(&tree, "feat", &head, &base)
                .unwrap()
                .original_conflict_paths,
            [ledger]
        );
        drop(journal);
        if cloned {
            // An unmatched closing marker is also forbidden in an original
            // conflict path after regeneration. trace:STORY-2710 | ai:codex
            for markers in [
                "<<<<<<< generated\n=======\n>>>>>>> generated\n",
                ">>>>>>> generated\n",
                "<<<<<<< generated\n",
                "<<<<<<< generated\r\n=======\r\n>>>>>>> generated\r\n",
                // Diff3 output from a template master must hit the same gate.
                // trace:STORY-2710 | ai:codex
                "<<<<<<< generated\nours\n||||||| base\nbase\n=======\ntheirs\n>>>>>>> generated\n",
            ] {
                // Each retry starts clean: the first marker gate must pass,
                // leaving the post-generation journal gate to refuse this run.
                // trace:STORY-2710 | ai:codex
                assert_eq!(
                    std::fs::read_to_string(tree.join(ledger)).unwrap(),
                    "regenerated\n"
                );
                let marker_source = if ledger.starts_with(".aida/") {
                    "aida-core/templates/.aida/discipline/repair.md"
                } else {
                    "introduce-markers"
                };
                std::fs::write(tree.join(marker_source), markers).unwrap();
                let why = commit_pending(&fx.main, &tree, "feat", "repair (Refs STORY-2710)")
                    .unwrap_err();
                assert!(
                    format!("{why:#}").contains("unresolved conflict markers"),
                    "{why:#}"
                );
                assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
                assert_eq!(git_ok(&tree, &["rev-parse", "MERGE_HEAD"]), base);
                assert_eq!(std::fs::read_to_string(tree.join(ledger)).unwrap(), markers);
                assert_eq!(
                    git_ok(&tree, &["show", &format!(":{ledger}")]),
                    "regenerated"
                );
                let guard = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
                let entry = guard.for_tree(&tree, "feat", &head, &base).unwrap();
                assert_eq!(entry.original_conflict_paths, [ledger]);
                assert_eq!(entry.regeneration_success, Some(false));
                assert!(entry.regenerated_tree.is_none());
                drop(guard);
                // A failed post-generation gate must invalidate publication
                // even after the operator removes the markers. Resume owns
                // restoring preparation credit; direct retry cannot reuse it.
                // trace:STORY-2710 | ai:codex
                std::fs::write(tree.join(ledger), "regenerated\n").unwrap();
                let index_before_retry = git_ok(&tree, &["ls-files", "--stage"]);
                let retry = commit_pending(&fx.main, &tree, "feat", "repair (Refs STORY-2710)")
                    .unwrap_err();
                assert!(format!("{retry:#}").contains("preparation did not succeed"));
                assert_eq!(git_ok(&tree, &["ls-files", "--stage"]), index_before_retry);
                assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
                assert_eq!(git_ok(&tree, &["rev-parse", "MERGE_HEAD"]), base);
                if ledger.starts_with(".aida/") {
                    std::fs::write(tree.join(marker_source), "regenerated\n").unwrap();
                } else {
                    std::fs::remove_file(tree.join(marker_source)).unwrap();
                }
                prepare_leased_rework_merge(&fx.main, &tree, "feat", true, 3813, "regen-lane")
                    .unwrap();
            }
            std::fs::write(tree.join("reject-regeneration"), "reject").unwrap();
            let why =
                commit_pending(&fx.main, &tree, "feat", "repair (Refs STORY-2710)").unwrap_err();
            assert!(format!("{why:#}").contains("failure after output write"));
            assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
            assert_eq!(git_ok(&tree, &["rev-parse", "MERGE_HEAD"]), base);
            // The refused run's write is rolled back, so no later attempt can
            // stage it. trace:STORY-2710 | ai:claude
            assert!(!tree.join("partial-generator-write").exists());
            let guard = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
            assert_eq!(
                guard
                    .for_tree(&tree, "feat", &head, &base)
                    .unwrap()
                    .regeneration_success,
                Some(false)
            );
            drop(guard);
            // Even fixed generator inputs cannot bypass persisted failure via
            // direct publication. Refuse before staging; resume owns recovery.
            std::fs::remove_file(tree.join("reject-regeneration")).unwrap();
            let index_before_refusal = git_ok(&tree, &["ls-files", "--stage"]);
            let why =
                commit_pending(&fx.main, &tree, "feat", "repair (Refs STORY-2710)").unwrap_err();
            assert!(format!("{why:#}").contains("preparation did not succeed"));
            assert_eq!(
                git_ok(&tree, &["ls-files", "--stage"]),
                index_before_refusal
            );
            assert_eq!(git_ok(&tree, &["rev-parse", "HEAD"]), head);
            assert_eq!(git_ok(&tree, &["rev-parse", "MERGE_HEAD"]), base);
            prepare_leased_rework_merge(&fx.main, &tree, "feat", true, 3813, "regen-lane").unwrap();
            assert!(commit_pending_with(
                &fx.main,
                &tree,
                "feat",
                "repair (Refs STORY-2710)",
                &|_, _, _, _| (vec!["true".into()], Ok(()))
            )
            .unwrap()
            .is_some());
            let guard = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
            assert_eq!(
                guard
                    .for_tree(&tree, "feat", &head, &base)
                    .unwrap()
                    .regeneration_success,
                Some(true)
            );
            assert_eq!(
                guard
                    .for_tree(&tree, "feat", &head, &base)
                    .unwrap()
                    .regenerated_tree
                    .as_deref(),
                Some(git_ok(&tree, &["rev-parse", "HEAD^{tree}"]).as_str())
            );
            drop(guard);
            assert!(git_ok(
                &tree,
                &[
                    "ls-tree",
                    "-r",
                    "--name-only",
                    "HEAD",
                    "--",
                    "partial-generator-write"
                ]
            )
            .is_empty());
        }
        assert!(!fx.main.join(".git/generator-escaped").exists());
    }
}

/// Review round 10 (P1/P2): the registered `make sync-templates` builds its
/// renderer with real Cargo. A configured `build.rustc-wrapper` (sccache on
/// the operator host) must be disabled by a fixed decision rather than
/// reaching an unwritable host cache, and the build must land in the seat's
/// own lease-recorded target instead of a fresh checkout-local one.
// trace:STORY-2710 | ai:claude
#[test]
fn story_2710_cargo_backed_regeneration_disables_wrapper_and_uses_seat_target() {
    if !bwrap_live_or_skip() {
        return;
    }
    let cargo_ok = std::process::Command::new("cargo")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !cargo_ok {
        eprintln!("skipping: cargo unavailable");
        return;
    }
    let fx = fixture();
    let ledger = ".aida/discipline/repair.md";
    for dir in [
        ".aida/discipline",
        "aida-core/templates/.aida/discipline",
        "renderer/src",
        ".cargo",
    ] {
        std::fs::create_dir_all(fx.main.join(dir)).unwrap();
    }
    std::fs::write(
        fx.main
            .join("aida-core/templates/.aida/discipline/repair.md"),
        "regenerated\n",
    )
    .unwrap();
    // A wrapper that cannot run: without the fixed RUSTC_WRAPPER decision the
    // build fails exactly as the host's sccache did on a read-only cache.
    std::fs::write(
        fx.main.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"/nonexistent/aida-test-sccache\"\n",
    )
    .unwrap();
    std::fs::write(
        fx.main.join("renderer/Cargo.toml"),
        "[package]\nname = \"renderer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        fx.main.join("renderer/Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"renderer\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        fx.main.join("renderer/src/main.rs"),
        "fn main() {\n    let master = \
         std::fs::read(\"aida-core/templates/.aida/discipline/repair.md\").unwrap();\n    \
         std::fs::write(\".aida/discipline/repair.md\", master).unwrap();\n}\n",
    )
    .unwrap();
    std::fs::write(
        fx.main.join("Makefile"),
        "sync-templates:\n\tcargo run --offline --locked --quiet --manifest-path renderer/Cargo.toml\n",
    )
    .unwrap();
    std::fs::write(fx.main.join(ledger), "base\n").unwrap();
    git_ok(&fx.main, &["add", "."]);
    git_ok(
        &fx.main,
        &["commit", "-qm", "register cargo renderer fixture"],
    );
    git_ok(&fx.main, &["checkout", "-qb", "feat"]);
    std::fs::write(fx.main.join(ledger), "PR\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "PR mirror"]);
    git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
    git_ok(&fx.main, &["checkout", "main"]);
    std::fs::write(fx.main.join(ledger), "main\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "main mirror"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);

    let id = "c0ffee271010";
    let tree = leased_clone(&fx, "repair-cargo", id);
    git_ok(
        &tree,
        &["reset", "--hard", &git_ok(&fx.main, &["rev-parse", "feat"])],
    );
    // Record the seat's own target, as session start does for a seeded seat.
    let target = fx
        .main
        .canonicalize()
        .unwrap()
        .join("target/worktrees")
        .join(tree.file_name().unwrap());
    std::fs::create_dir_all(&target).unwrap();
    let lease = crate::lease_path(&fx.main, id);
    let mut body = std::fs::read_to_string(&lease).unwrap();
    body.push_str(&format!(
        "cargo_target_dir = {}\n",
        aida_core::toml_quote::toml_string(&target.display().to_string())
    ));
    std::fs::write(&lease, body).unwrap();
    assert_eq!(
        crate::seat_clone::repair_seat_target(&fx.main, &tree).as_deref(),
        Some(target.as_path())
    );

    // Negative control: the fixture's wrapper really breaks an unguarded build.
    let control_target = tempfile::tempdir().unwrap();
    let control = std::process::Command::new("cargo")
        .current_dir(&tree)
        .args([
            "build",
            "--offline",
            "--locked",
            "--quiet",
            "--manifest-path",
            "renderer/Cargo.toml",
        ])
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("CARGO_TARGET_DIR", control_target.path())
        .output()
        .unwrap();
    assert!(
        !control.status.success(),
        "the poisoned wrapper fixture must fail without the fixed decision"
    );

    let files =
        prepare_leased_rework_merge(&fx.main, &tree, "feat", false, 3813, "cargo-lane").unwrap();
    assert_eq!(files, [ledger]);
    let base = git_ok(&tree, &["rev-parse", "MERGE_HEAD"]);
    crate::seat_clone::regenerate_repair_outputs(
        &tree,
        &fx.main,
        &base,
        &[],
        &aida_core::exec_context::Environment::capture(),
        false,
        None,
    )
    .unwrap_or_else(|e| panic!("cargo-backed regeneration: {e:#}"));
    assert_eq!(
        std::fs::read_to_string(tree.join(ledger)).unwrap(),
        "regenerated\n"
    );
    // The renderer was built in the seat's recorded target, not the checkout.
    assert!(target.join("debug/renderer").is_file());
    assert!(!tree.join("renderer/target").exists());
    assert!(git_ok(&tree, &["diff", "--name-only", "--diff-filter=U"]).is_empty());
}

/// A linked worktree's lease target is accepted only at the host-owned
/// `<main>/target/worktrees/<dir>` location, as a real directory.
// trace:STORY-2710 | ai:claude
#[test]
fn story_2710_repair_seat_target_rejects_foreign_or_symlinked_targets() {
    let fx = fixture();
    let tree = fx.root.join("linked-target");
    git_ok(
        &fx.main,
        &["worktree", "add", "-q", tree.to_str().unwrap(), "-b", "lt"],
    );
    let main = fx.main.canonicalize().unwrap();
    let expected = main.join("target/worktrees/linked-target");
    let write_lease = |dir: &Path| {
        let path = crate::lease_path(&fx.main, "c0ffee271011");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "id = \"c0ffee271011\"\nscope = \"STORY-2710\"\nslug = \"story-2710\"\n\
                 owner = \"test\"\nworktree_path = {}\nbranch = \"lt\"\n\
                 started_at = \"2026-11-13T00:00:00Z\"\nhostname = \"h\"\n\
                 cargo_target_dir = {}\n",
                aida_core::toml_quote::toml_string(&tree.display().to_string()),
                aida_core::toml_quote::toml_string(&dir.display().to_string()),
            ),
        )
        .unwrap();
    };
    // Missing directory: no target.
    write_lease(&expected);
    assert_eq!(crate::seat_clone::repair_seat_target(&fx.main, &tree), None);
    // A foreign directory (for example a shared host cache) is refused.
    let foreign = fx.root.join("shared-cache");
    std::fs::create_dir_all(&foreign).unwrap();
    write_lease(&foreign);
    assert_eq!(crate::seat_clone::repair_seat_target(&fx.main, &tree), None);
    // A symlink at the expected place would grant its target: refused.
    std::fs::create_dir_all(expected.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&foreign, &expected).unwrap();
    write_lease(&expected);
    assert_eq!(crate::seat_clone::repair_seat_target(&fx.main, &tree), None);
    std::fs::remove_file(&expected).unwrap();
    std::fs::create_dir_all(&expected).unwrap();
    assert_eq!(
        crate::seat_clone::repair_seat_target(&fx.main, &tree),
        Some(expected)
    );
}

// trace:BUG-2596 | ai:codex
#[test]
fn bug_2596_red_native_gate_never_pushes_or_opens_pr() {
    let fx = fixture();
    let branch = "red-native-gate";
    let (clone, tip) = seat_with_commit(
        &fx,
        "red-gate",
        "c0ffee259601",
        branch,
        "fix: red change (BUG-1)",
    );
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &no_commit,
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| panic!("red gate must not reach review handoff"),
    };
    let _reservation = crate::lane_fast_gate::reserve(&fx.main, branch).unwrap();
    let mut attempts = 0;
    let mut repairs = 0;
    crate::lane_fast_gate::native_rounds(
        &fx.main,
        branch,
        || {
            attempts += 1;
            Ok(Some((
                tip.clone(),
                "fail".into(),
                "E0425: missing function".into(),
            )))
        },
        |_| {
            repairs += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!((attempts, repairs), (2, 1));
    for automatic in [true, false] {
        let error = crate::ship_from_seat::run_from_with_reconciliation(
            &fx.main,
            opts(&clone, false, false),
            &deps,
            true,
            automatic,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("fast gate failed"));
        assert!(!ref_exists(&fx.origin, &format!("refs/heads/{branch}")));
        assert!(forge.opened.lock().unwrap().is_empty());
    }
}

// trace:BUG-2869 | ai:codex
fn exec_context_timeout_repair(
    fx: &Fixture,
    lane: &str,
    branch: &str,
    with_cli_help: bool,
) -> PathBuf {
    let clone = seat_with_publication_pending(fx, "timeout", lane, branch);
    std::fs::write(clone.join("README.md"), "seat change\n").unwrap();
    let message = "fix: repair (Refs BUG-1)";
    let head = commit_pending(&fx.main, &clone, branch, message)
        .unwrap()
        .unwrap();
    publish_rework_merge(&fx.main, &clone, branch, &head).unwrap();
    std::fs::write(fx.main.join("README.md"), "main change\n").unwrap();
    std::fs::create_dir_all(fx.main.join("scripts")).unwrap();
    let ledger = "scripts/exec-context-legacy.json";
    std::fs::write(fx.main.join(ledger), "{}\n").unwrap();
    std::fs::write(
        fx.main.join("scripts/check-exec-context.py"),
        "import sys, time\nfrom pathlib import Path\nledger = Path('scripts/exec-context-legacy.json')\nif '--write-ledger' in sys.argv:\n    ledger.write_text('{\"regenerated\":true}\\n')\nif '--base' in sys.argv:\n    ledger.write_text('partial')\n    Path('README.md').write_text('partial')\n    time.sleep(60)\n",
    ).unwrap();
    if with_cli_help {
        // With no Cargo manifest, the real snapshot command fails before validation.
        let golden = fx
            .main
            .join("aida-cli-lib/src/tests/golden/cli_help_snapshot.txt");
        std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
        std::fs::write(&golden, "main help\n").unwrap();
        git_ok(&fx.main, &["add", golden.to_str().unwrap()]);
    }
    git_ok(&fx.main, &["add", "scripts"]);
    git_ok(&fx.main, &["commit", "-qam", "main change"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    prepare_rework_merge_fixture(&fx.main, &clone, branch, false, 2869, lane).unwrap();
    std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
    clone
}

// trace:BUG-2869 | ai:codex
#[test]
fn bug_2869_exec_context_timeout_keeps_resolved_merge_committable() {
    if !bwrap_live_or_skip() || aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let fx = fixture();
    let branch = "timeout-repair";
    let clone = exec_context_timeout_repair(&fx, "c0ffee286901", branch, false);
    let base = git_ok(&clone, &["rev-parse", "MERGE_HEAD"]);
    let message = "fix: repair (Refs BUG-1)";
    TEST_REPAIR_GENERATION_SECS.with(|secs| secs.set(Some(2)));
    let error = commit_pending_with(&fx.main, &clone, branch, message, &|_, _, _, _| {
        (vec![], Err(crate::lane_job::RepairCompileFailure.into()))
    })
    .unwrap_err()
    .to_string();
    let compile_failure = crate::lane_job::RepairCompileFailure.to_string();
    let path = clone.display().to_string();
    for field in [compile_failure.as_str(), path.as_str(), branch, &base] {
        assert!(error.contains(field), "missing {field}: {error}");
    }

    let staged = git_ok(&clone, &["write-tree"]);
    let journal = fx.main.join(".aida/repair-journal.json");
    let saved = journal.with_extension("saved");
    std::fs::rename(&journal, &saved).unwrap();
    let early = commit_pending(&fx.main, &clone, branch, message)
        .unwrap_err()
        .to_string();
    let reason = "no matching host repair journal evidence";
    for field in [reason, path.as_str(), branch, &base] {
        assert!(early.contains(field), "missing {field}: {early}");
    }
    std::fs::rename(saved, &journal).unwrap();

    // Start again with the old ledger so the timeout rollback needs the generated bytes.
    let ledger = "scripts/exec-context-legacy.json";
    std::fs::write(clone.join(ledger), "{}\n").unwrap();
    commit_pending_with(&fx.main, &clone, branch, message, &|_, _, _, _| {
        (vec![], Ok(()))
    })
    .unwrap()
    .unwrap();
    let committed = crate::test_git::git_command()
        .current_dir(&clone)
        .args(["show", &format!("HEAD:{ledger}")])
        .output()
        .unwrap();
    assert_eq!(committed.stdout, b"{\"regenerated\":true}\n");
    assert_eq!(git_ok(&clone, &["show", "HEAD:README.md"]), "resolved");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^{tree}"]), staged);
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^2"]), base);
}

// trace:BUG-2869 | ai:codex
#[test]
fn bug_2869_combined_deferral_keeps_both_diagnostics_and_requires_compile() {
    if !bwrap_live_or_skip() || aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let fx = fixture();
    let branch = "combined-deferral";
    let clone = exec_context_timeout_repair(&fx, "c0ffee286902", branch, true);
    let base = git_ok(&clone, &["rev-parse", "MERGE_HEAD"]);
    let head = git_ok(&clone, &["rev-parse", "HEAD"]);
    let comment_count = || {
        crate::lane_recovery::storage_for(&fx.main)
            .unwrap()
            .load()
            .unwrap()
            .get_requirement_by_spec_id("BUG-1")
            .unwrap()
            .comments
            .len()
    };
    let comments_before = comment_count();

    TEST_REPAIR_GENERATION_SECS.with(|secs| secs.set(Some(2)));
    let error = commit_pending_with(
        &fx.main,
        &clone,
        branch,
        "fix: repair (Refs BUG-1)",
        &|_, _, _, _| (vec![], Err(crate::lane_job::RepairCompileFailure.into())),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(&crate::lane_job::RepairCompileFailure.to_string()),
        "{error}"
    );
    assert_eq!(git_ok(&clone, &["rev-parse", "MERGE_HEAD"]), base);
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), head);
    assert_eq!(comment_count(), comments_before);

    let journal = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
    let entry = journal.for_tree(&clone, branch, &head, &base).unwrap();
    let warning = entry.snapshot_deferred.as_deref().unwrap();
    assert!(
        warning.starts_with("exec-context validation deferred: "),
        "{warning}"
    );
    assert!(warning.contains("timed out"), "{warning}");
    assert!(
        warning.contains("snapshot regeneration failed: "),
        "missing CLI-help deferral: {warning}"
    );
}

// trace:BUG-2657 | ai:codex
#[test]
fn bug_2657_retained_repair_failure_keeps_lease_and_retry_publishes() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee265701";
    let clone = seat_with_publication_pending(&fx, "repair-retry", id, "feat");
    std::fs::write(clone.join("README.md"), "seat change\n").unwrap();
    let before = commit_pending(&fx.main, &clone, "feat", "fix: seat (BUG-1)")
        .unwrap()
        .unwrap();
    publish_rework_merge(&fx.main, &clone, "feat", &before).unwrap();
    std::fs::write(fx.main.join("README.md"), "main change\n").unwrap();
    // trace:BUG-2756 | ai:codex — real snapshot command fails without a Cargo manifest.
    let golden = "aida-cli-lib/src/tests/golden/cli_help_snapshot.txt";
    std::fs::create_dir_all(fx.main.join(golden).parent().unwrap()).unwrap();
    std::fs::write(fx.main.join(golden), "main help\n").unwrap();
    git_ok(&fx.main, &["add", golden]);
    git_ok(&fx.main, &["commit", "-qam", "main change"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    prepare_rework_merge_fixture(&fx.main, &clone, "feat", false, 2657, id).unwrap();
    std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
    git_ok(&clone, &["add", "README.md"]);
    let lease_path = crate::lease_path(&fx.main, id);
    let lease_before = std::fs::read(&lease_path).unwrap();
    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(2657),
        ..crate::forge::fake::RecordingForge::new()
    };
    let deps = crate::ship_from_seat::Deps {
        bundle: &test_bundle,
        commit: &|main, tree, branch, message| {
            commit_pending_with(main, tree, branch, message, &|_, _, _, _| {
                (
                    vec!["cargo".into(), "check".into()],
                    Err(anyhow::Error::new(crate::lane_job::RepairCompileFailure)),
                )
            })
        },
        forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
        after_open: &|_, _| {},
    };
    let run = || {
        let mut options = opts(&clone, false, false);
        options.commit_pending = Some("fix: repair (BUG-1)".into());
        crate::ship_from_seat::run_from(&fx.main, options, &deps)
    };
    // A real Git failure after merge preparation exercises the retained-index exit.
    std::fs::write(clone.join(".git/index.lock"), "busy").unwrap();
    let error = format!("{:#}", run().unwrap_err());
    assert!(error.contains("pending repair merge retained"), "{error}");
    assert_eq!(std::fs::read(&lease_path).unwrap(), lease_before);
    crate::ship_from_seat::recorded_seat(&fx.main, &clone).unwrap();
    assert!(!git_ok(&clone, &["rev-parse", "MERGE_HEAD"]).is_empty());
    std::fs::remove_file(clone.join(".git/index.lock")).unwrap();
    run().unwrap();
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    assert_eq!(
        git_ok(&clone, &["show", "-s", "--format=%P", &tip])
            .split_whitespace()
            .count(),
        2
    );
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "refs/heads/feat"]), tip);
    assert_eq!(
        git_ok(&fx.origin, &["show", &format!("feat:{golden}")]),
        "main help"
    );
    assert_eq!(git_ok(&fx.origin, &["rev-parse", "feat^1"]), before);
    assert_eq!(
        git_ok(&fx.origin, &["rev-parse", "feat^2"]),
        git_ok(&fx.origin, &["rev-parse", "main"])
    );
    let store = crate::lane_recovery::storage_for(&fx.main)
        .unwrap()
        .load()
        .unwrap();
    assert!(store
        .get_requirement_by_spec_id("BUG-1")
        .unwrap()
        .comments
        .iter()
        .any(|c| c.content.starts_with("snapshot regeneration failed: ")
            && c.content.contains("cargo")
            && c.content.ends_with("; CI will verify")));
    assert_eq!(forge.opened.lock().unwrap().len(), 1);
}

// trace:BUG-2657 | ai:codex
#[test]
fn bug_2657_missing_lease_names_recovery_commands() {
    let fx = fixture();
    let id = "c0ffee265702";
    let clone = leased_clone(&fx, "repair-missing-lease", id);
    std::fs::remove_file(crate::lease_path(&fx.main, id)).unwrap();
    let error = crate::ship_from_seat::recorded_seat(&fx.main, &clone)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("aida session leases --all"), "{error}");
    assert!(
        error.contains("aida queue recover <SPEC> --dry-run"),
        "{error}"
    );
}

// trace:BUG-2633 | ai:codex
#[test]
fn bug_2633_host_rework_refuses_reserved_push_before_import_or_remote_mutation() {
    let fx = fixture();
    let clone = super::s4_host_git_tests::leased_clone_on(
        &fx,
        "reserved-publication",
        "c0ffee263301",
        "promote/integration-15",
    );
    let before = git_ok(&fx.main, &["ls-remote", "origin"]);
    let error = crate::ship_from_seat::run_from(
        &fx.main,
        opts(&clone, false, false),
        &crate::ship_from_seat::Deps {
            bundle: &|_, _, _| panic!("reserved publication must refuse before import"),
            commit: &no_commit,
            forge: &|_| panic!("reserved publication must refuse before forge access"),
            after_open: &|_, _| panic!("reserved publication must not hand off"),
        },
    )
    .unwrap_err();
    assert!(error
        .downcast_ref::<crate::ship_from_seat::PublicationOwnershipRefusal>()
        .is_some());
    let tip = git_ok(&clone, &["rev-parse", "HEAD"]);
    let error = publish_rework_merge(&fx.main, &clone, "promote/integration-15", &tip).unwrap_err();
    assert!(error
        .downcast_ref::<crate::ship_from_seat::PublicationOwnershipRefusal>()
        .is_some());
    assert!(error.to_string().contains("integration seat"));
    assert_eq!(before, git_ok(&fx.main, &["ls-remote", "origin"]));
    let seat = crate::ship_from_seat::recorded_seat(&fx.main, &clone).unwrap();
    assert!(
        crate::ship_from_seat::require_publication_branch(&fx.main, &seat.root, "integration")
            .is_err()
    );
}

// trace:BUG-2633 | ai:codex
#[test]
fn bug_2633_host_publisher_refuses_foreign_pr_title_edit() {
    let fx = fixture();
    let (clone, _) = seat_with_commit(
        &fx,
        "foreign-pr",
        "c0ffee263302",
        "seat-feat",
        "fix: seat change (BUG-1)",
    );
    let mut forge = crate::forge::fake::RecordingForge {
        open_for_branch: crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 15,
            url: "https://example.test/pull/15".into(),
            branch: "seat-feat".into(),
            base: "main".into(),
            title: Some("[AI:codex] fix: address CI failures and review findings (BUG-1)".into()),
        }),
        metadata_branch: "promote/integration-15".into(),
        ..crate::forge::fake::RecordingForge::new()
    };
    for failure in [None, Some("forge unavailable".to_string())] {
        forge.metadata_error = failure;
        let error = crate::ship_from_seat::run_from(
            &fx.main,
            opts(&clone, false, false),
            &crate::ship_from_seat::Deps {
                bundle: &test_bundle,
                commit: &no_commit,
                forge: &|_| Box::new(forge.clone()),
                after_open: &|_, _| panic!("foreign PR must not report successful handoff"),
            },
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(if forge.metadata_error.is_some() {
                    "forge unavailable"
                } else {
                    "integration seat"
                }),
            "{error:#}"
        );
        assert!(forge.retitled.lock().unwrap().is_empty());
        assert!(forge.opened.lock().unwrap().is_empty());
    }
}

// trace:BUG-2633 | ai:codex
fn prepare_leased_rework_merge(
    main: &Path,
    tree: &Path,
    branch: &str,
    resume: bool,
    pr: u64,
    lane: &str,
) -> anyhow::Result<Vec<String>> {
    record_test_publication_lease(main, tree, branch);
    prepare_rework_merge_fixture(main, tree, branch, resume, pr, lane)
}

/// The real lane end: host commit and base probe in the sandbox, no stand-ins.
// trace:BUG-3017 | ai:claude
#[test]
fn bug_3017_undeclared_end_through_native() {
    check_native_exit(false, Some(PRIVATE_WORDS));
    check_native_exit(true, Some(PRIVATE_WORDS)); // trace:BUG-3017 | ai:codex
}

const LANE_LOG: &str = "/some/folder/lane-x.jsonl";
const PRIVATE_WORDS: &str = "private words";

#[test]
fn bug_3019_private_message_and_declared_end() {
    check_native_exit(false, Some(PRIVATE_WORDS));
    check_native_exit(false, None);
    check_native_cases(&["ship"]);
}

#[test]
fn bug_3019_stderr() {
    use crate::lane_fast_gate::last_message_line;
    let log = Path::new(LANE_LOG);
    for quote in [Some(PRIVATE_WORDS), None] {
        let line = last_message_line(log, "lane-x*.jsonl", quote.map(String::from));
        let message = quote.unwrap_or("not captured");
        assert_eq!(
            line,
            format!("Last message of the lane: {message} (newest log: /some/folder/lane-x*.jsonl)")
        );
    }
}

// trace:BUG-3019 | ai:codex
fn check_native_exit(resume: bool, message: Option<&str>) {
    use crate::{lane_fast_gate as gate, punt};
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let (main, spec, branch) = (&fx.main, "BUG-1", "work");
    let tree = &seat_with_publication_pending(&fx, branch, REFUSED_LEASE, branch);
    seed_lane_spec(&fx, aida_core::RequirementStatus::InProgress);
    let _seat = crate::test_env::AmbientGuard::hermetic_with_seat(main, "advisor", &[]);
    let repair = |_: &str| panic!("nothing to repair");
    let log = Path::new(LANE_LOG);
    let quote = || message.map(String::from);
    let last = &gate::LastMessage { log, quote: &quote };
    gate::take_last_messages();
    if resume {
        self_push(tree, branch, "prior (BUG-1)");
        let tip = git_ok(tree, &["rev-parse", "origin/work"]);
        assert_ne!(crate::seat_clone::pinned_base(main, tree).unwrap(), tip);
        assert_eq!(git_ok(tree, &["rev-parse", "HEAD"]), tip);
        let _reservation = gate::reserve(main, branch).unwrap();
        assert!(gate::native(main, tree, spec, REFUSED_LEASE, branch, true, last, repair).unwrap());
        assert!(gate::take_last_messages().is_empty());
        assert!(!punt::signal_path(main, spec).exists());
        assert!(punt::read_ledger(main).is_empty());
        assert_ne!(gate::marker(main, branch), "skipped(pending)");
        assert!(lane_bug_1_status(&fx) == aida_core::RequirementStatus::InProgress);
        std::fs::write(tree.join("work.txt"), "pending").unwrap();
    }
    let _reservation = gate::reserve(main, branch).unwrap();
    assert!(gate::native(main, tree, spec, REFUSED_LEASE, branch, true, last, repair).unwrap());
    let text = message.unwrap_or("not captured");
    let expected =
        format!("Last message of the lane: {text} (newest log: /some/folder/lane-x*.jsonl)");
    assert_eq!(gate::take_last_messages(), [expected]);
    let signal = punt::read_signal(&punt::signal_path(main, spec)).unwrap();
    assert!(signal.detail.contains("without declaring"));
    assert!(signal.detail.contains("lane-x*.jsonl"));
    assert!(!signal.detail.contains("/some/folder"));
    assert!(!signal.detail.contains(PRIVATE_WORDS));
    let ledger = serde_json::to_string(&punt::read_ledger(main)).unwrap();
    assert!(ledger.contains("lane-x*.jsonl"));
    assert!(!ledger.contains(PRIVATE_WORDS));
    let row =
        aida_core::object_store::read_object(&main.join(".aida-store/objects"), spec).unwrap();
    assert!(!serde_json::to_string(&row).unwrap().contains(PRIVATE_WORDS));
    let reason = row.attention_reason.unwrap();
    assert!(reason.detail.contains("lane-x*.jsonl"));
    let needs_attention = aida_core::RequirementStatus::NeedsAttention;
    assert_eq!(lane_bug_1_status(&fx), needs_attention);
    assert_eq!(git_ok(tree, &["show", "HEAD:work.txt"]), "pending");
    assert_eq!(gate::marker(main, branch), "skipped(pending)");
    assert_eq!(ref_exists(&fx.origin, "refs/heads/work"), resume);
}

// trace:BUG-3017 | ai:codex
#[test]
fn bug_3017_native_exit() {
    check_native_cases(&["punt", "ship", "empty", "idle", "bad", "repair"]);
}

fn check_native_cases(cases: &[&str]) {
    use crate::{lane_fast_gate as gate, native_publication as intent, punt};
    use crate::{ship_from_seat::*, standalone_implementer::*};
    use aida_core::{PuntCategory::Other, RequirementStatus::*};
    use clap::Parser;
    for &case in cases {
        let status = if case == "idle" { Approved } else { InProgress };
        let fx = fixture();
        let (main, spec, branch) = (&fx.main, "BUG-1", "work");
        let tree = &seat_with_publication_pending(&fx, branch, REFUSED_LEASE, branch);
        if case == "empty" {
            std::fs::remove_file(tree.join("work.txt")).unwrap();
        }
        seed_lane_spec(&fx, status.clone());
        let _seat = crate::test_env::AmbientGuard::hermetic_with_seat(main, "advisor", &[]);
        let remote = || ref_exists(&fx.origin, "refs/heads/work");
        let declared = std::cell::Cell::new(false);
        intent::prepare(main, tree).unwrap();
        if matches!(case, "ship" | "repair") {
            intent::declare(tree, None, "fix: work (BUG-1)", false, false).unwrap();
        }
        let commit = post_exit_commit(main, tree, spec, REFUSED_LEASE, true, &test_commit);
        assert_eq!(commit == PostExitCommit::Clean, case == "empty");
        if case == "bad" {
            std::fs::write(tree.join(".aida/native-publication.json"), "{").unwrap();
        }
        let tip = git_ok(tree, &["rev-parse", "HEAD"]);
        let work = || Ok(tip != pinned_base(main, tree).unwrap());
        let red = std::cell::Cell::new(case == "repair");
        let _reservation = gate::reserve(main, branch).unwrap();
        let comment = aida_core::Comment::new("advisor".into(), "concurrent".into());
        crate::punt_done::COMMENT_BEFORE_PUNT.set((case == "punt").then_some(comment));
        let result = gate::native_rounds(
            main,
            branch,
            || {
                let quote = || {
                    assert_ne!(case, "ship", "declared end read the quote");
                    None
                };
                let log = Path::new(LANE_LOG);
                let last = &gate::LastMessage { log, quote: &quote };
                gate::take_last_messages();
                if !gate::gate_after_commit(main, tree, spec, &declared, last, work)? {
                    return Ok(None);
                }
                assert!(gate::take_last_messages().is_empty());
                let marker = if red.replace(false) { "fail" } else { "pass" };
                Ok(Some((tip.clone(), marker.into(), String::new())))
            },
            |_| intent::prepare(main, tree),
        );
        let signal = punt::read_signal(&punt::signal_path(main, spec));
        assert!(!punt::signal_path(tree, spec).exists());
        assert!(!remote());
        assert_eq!(result.is_err(), case == "bad", "{case}");
        let parked = case == "punt";
        let expected = if parked { NeedsAttention } else { status };
        assert_eq!(lane_bug_1_status(&fx), expected, "{case}");
        assert_eq!(punt::read_ledger(main).len(), usize::from(parked));
        if case == "bad" {
            assert!(signal.is_none());
            continue;
        }
        result.unwrap();
        let outcome = classify(native_punt(main, tree, spec).unwrap(), None, || None);
        if parked || case == "idle" {
            assert_eq!(gate::marker(main, branch), "skipped(pending)");
            assert_eq!(signal.map(|s| s.category), Some(Other), "{case}");
            assert!(matches!(outcome, Outcome::Punted { .. }));
            assert_eq!(git_ok(tree, &["show", "HEAD:work.txt"]), "pending");
            publish_queue_exit(main, tree, spec, REFUSED_LEASE, true).unwrap();
            assert!(!remote());
            // Walk the printed steps. trace:BUG-3017 | ai:claude
            if parked {
                let objects = main.join(".aida-store/objects");
                let row = aida_core::object_store::read_object(&objects, spec).unwrap();
                assert!(row.comments.iter().any(|c| c.content == "concurrent"));
            }
            let text = gate::way_out(spec, Path::new("/srv/Team Work"), parked);
            assert!(text.contains("`aida ship --from-seat '/srv/Team Work'`"));
            let steps: Vec<_> = text.split('`').filter(|s| s.contains(" edit ")).collect();
            let to = |s| format!("aida edit BUG-1 --status {s}");
            let all = ["in-progress", "needs-attention", "approved"].map(to);
            assert_eq!(steps, all[if parked { 2 } else { 0 }..]);
            for step in steps {
                let cli = crate::TEST_CLI.try_parse_from(step.split(' ')).unwrap();
                let edit = crate::git_backend_cmd::handle_git_backend_command;
                edit(&main.join(".aida-store"), &cli.command).unwrap();
            }
            refuse_publication_veto(main, tree, spec).unwrap();
            continue;
        }
        assert!(signal.is_none(), "{case}");
        if case == "empty" {
            let end = classify_no_change(outcome, true, work).unwrap();
            assert_eq!(end, Outcome::NoChange);
            continue;
        }
        assert_eq!(gate::marker(main, branch), "pass");
        publish_staged_status(&fx, tree, false, &test_bundle).unwrap();
        assert!(remote());
    }
}

#[test]
fn bug_3000_edit_publishes_committed_seat() {
    use crate::ship_from_seat::*;
    use clap::Parser;
    // trace:BUG-3000 | ai:claude — the edit also runs from a linked worktree.
    for (status, linked) in [("approved", 0), ("in-progress", 0), ("approved", 1)] {
        let fx = fixture();
        let main = &fx.main;
        let clone = seat_with_publication_pending(&fx, "return", "c0ffee300001", "work");
        let tip = test_commit(main, &clone, "work", "fix: change (BUG-1)").unwrap();
        seed_lane_spec(&fx, aida_core::RequirementStatus::NeedsAttention);
        let _seat = crate::test_env::AmbientGuard::hermetic_with_seat(main, "advisor", &[]);
        test_punt(main, "BUG-1", "BUG-1");
        test_punt(&clone, "BUG-1", "BUG-1");
        let deps = crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(crate::forge::fake::RecordingForge::new()),
            after_open: &|_, _| {},
        };
        let ship = || run_from(main, opts(&clone, false, true), &deps);
        assert!(ship().unwrap_err().to_string().contains("PUBLISH SKIPPED"));
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "edit", "BUG-1", "--status", status])
            .unwrap();
        let edit = crate::git_backend_cmd::handle_git_backend_command;
        let tree = main.parent().unwrap().join("linked-bug-3000");
        if linked == 1 {
            let path = tree.to_string_lossy();
            git_ok(main, &["worktree", "add", "-q", "-b", "linked", &path]);
            crate::worktree_gc::link_worktree_runtime_state(main, &tree).unwrap();
        }
        edit(&[main, &tree][linked].join(".aida-store"), &cli.command).unwrap();
        ship().unwrap();
        let remote = git_ok(&fx.origin, &["rev-parse", "refs/heads/work"]);
        assert_eq!(remote, tip.unwrap());
        let gone = |root: &Path| !crate::punt::signal_path(root, "BUG-1").exists();
        assert!(gone(main) && gone(&clone), "{linked}");
    }
}

// trace:BUG-2648 | ai:codex
#[test]
fn bug_2648_wrapper_cannot_publish_or_commit_after_punt() {
    for pending in [false, true] {
        let fx = fixture();
        let (clone, _) = seat_with_commit(
            &fx,
            "veto",
            "c0ffee264801",
            "seat-veto",
            "fix: change (BUG-1)",
        );
        crate::punt::write_signal(
            &crate::punt::signal_path(&clone, "BUG-1"),
            &crate::punt::PuntSignal {
                spec: "BUG-1".into(),
                category: aida_core::PuntCategory::DesignFork,
                detail: "do not publish".into(),
                lean: None,
            },
        )
        .unwrap();
        let forge = crate::forge::fake::RecordingForge::new();
        let mut options = opts(&clone, false, false);
        if pending {
            options.commit_pending = Some("fix: wrapper fallback (BUG-1)".into());
        }
        let before = all_refs(&fx.main);
        let err = crate::ship_from_seat::run_from(
            &fx.main,
            options,
            &crate::ship_from_seat::Deps {
                bundle: &|_, _, _| panic!("veto must precede bundle"),
                commit: &|_, _, _, _| panic!("veto must precede commit"),
                forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
                after_open: &|_, _| panic!("veto must precede PR"),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("PUBLISH SKIPPED"), "{err:#}");
        assert_eq!(all_refs(&fx.main), before);
        assert!(forge.opened.lock().unwrap().is_empty());
        assert!(!ref_exists(&fx.origin, "refs/heads/seat-veto"));
    }
}

// trace:BUG-2648 | ai:codex
#[test]
fn bug_2648_failed_queue_exit_preserves_seat_then_clean_exit_can_publish() {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "exit-policy", "c0ffee264802", "exit-policy");
    let before = git_ok(&clone, &["rev-parse", "HEAD"]);
    let pending = git_ok(&clone, &["status", "--porcelain"]);
    crate::ship_from_seat::publish_queue_exit(&fx.main, &clone, "BUG-1", "lane", false).unwrap();
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), before);
    assert_eq!(git_ok(&clone, &["status", "--porcelain"]), pending);
    assert!(!ref_exists(&fx.origin, "refs/heads/exit-policy"));

    let forge = crate::forge::fake::RecordingForge {
        opens_as: Some(77),
        ..crate::forge::fake::RecordingForge::new()
    };
    crate::ship_from_seat::publish_queue_exit_with(
        &fx.main,
        "BUG-1",
        || {
            crate::ship_from_seat::post_exit_commit(
                &fx.main,
                &clone,
                "BUG-1",
                "lane",
                true,
                &test_commit,
            )
        },
        || panic!("pending work must be committed"),
        || {
            crate::ship_from_seat::run_from(
                &fx.main,
                opts(&clone, false, false),
                &crate::ship_from_seat::Deps {
                    bundle: &test_bundle,
                    commit: &no_commit,
                    forge: &|_| Box::new(forge.clone()),
                    after_open: &|_, _| {},
                },
            )
            .map(|_| ())
        },
        || panic!("committed work must publish"),
    )
    .unwrap();
    assert_ne!(git_ok(&clone, &["rev-parse", "HEAD"]), before);
    assert!(ref_exists(&fx.origin, "refs/heads/exit-policy"));
    assert_eq!(forge.opened.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// BUG-2696 round 2: fail-closed completion (advisor amendments A1, A2).
// ---------------------------------------------------------------------------

// trace:TASK-4414 | ai:codex
// trace:TASK-4414 | ai:claude
#[cfg(unix)]
fn task_4414_publish(
    old: &str,
    retitle_error: Option<&str>,
) -> (anyhow::Result<()>, Vec<(u64, String)>) {
    let fx = fixture();
    let branch = "seat-partial";
    let clone = seat_with_publication_pending(&fx, "partial", "c0ffee441401", branch);
    test_commit(&fx.main, &clone, branch, "fix: repair (Refs BUG-1)")
        .unwrap()
        .unwrap();
    let forge = crate::forge::fake::RecordingForge {
        open_for_branch: crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 7,
            url: "https://example.test/pull/7".into(),
            branch: branch.into(),
            base: "main".into(),
            title: Some(old.into()),
        }),
        metadata_branch: branch.into(),
        retitle_error: retitle_error.map(str::to_string),
        ..crate::forge::fake::RecordingForge::new()
    };
    let result = crate::ship_from_seat::run_from(
        &fx.main,
        opts(&clone, false, false),
        &crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(forge.clone()),
            after_open: &|_, _| {},
        },
    );
    assert!(forge.opened.lock().unwrap().is_empty());
    let titles = forge.retitled.lock().unwrap().clone();
    (result, titles)
}

#[cfg(unix)]
#[test]
fn task_4414_partial_push_prints_the_loss_once() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let printed = String::from_utf8(out.stderr).unwrap();
        let lines: Vec<_> = printed
            .lines()
            .filter(|l| l.contains("retitled") || l.contains("until now"))
            .collect();
        assert_eq!(
            lines,
            [
                "  retitled PR-7 to match the push: fix: keep UTF-8 (Refs BUG-1)",
                "PR-7 completed BUG-1 until now and no longer does, because this push was declared a partial slice. If only this repair round is partial, publish again without --partial-slice.",
            ],
            "{printed}"
        );
        return;
    }
    let (result, titles) = task_4414_publish("fix: keep UTF-8 (BUG-1)", None);
    result.unwrap();
    assert_eq!(titles, [(7, "fix: keep UTF-8 (Refs BUG-1)".to_string())]);
}

#[cfg(unix)]
#[test]
fn task_4414_no_line_without_a_lost_completion() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let printed = String::from_utf8(out.stderr).unwrap();
        assert!(!printed.contains("until now"), "{printed}");
        return;
    }
    let (result, titles) = task_4414_publish("fix: work (BUG-1)", Some("title refused"));
    assert!(format!("{:#}", result.unwrap_err()).contains("title refused"));
    assert!(titles.is_empty());
    let (result, titles) = task_4414_publish("fix: work (Refs BUG-1)", None);
    result.unwrap();
    assert!(titles.is_empty());
}

fn bug_1_status(fx: &Fixture) -> aida_core::RequirementStatus {
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-1")
        .unwrap()
        .status
        .clone()
}

fn set_bug_1_status(fx: &Fixture, status: aida_core::RequirementStatus) {
    aida_core::Storage::new(fx.main.join("requirements.yaml"))
        .update_atomically(|s| s.get_requirement_by_spec_id_mut("BUG-1").unwrap().status = status)
        .unwrap();
}

/// F3: the host's slice-plan veto does not depend on the seat-controlled
/// `completes_spec` field. Removing it or setting it null with a child slice
/// outstanding still yields a partial publication; so does a missing field
/// with no outstanding child (A2: missing means not completing), and an
/// unavailable store never yields a completing one.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_f3_declaration_cannot_lift_the_host_slice_veto() {
    let fx = fixture();
    let clone = seat_with_publication_pending(&fx, "veto", "c0ffee269610", "veto");
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    crate::native_publication::declare(
        &clone,
        Some("BUG-1"),
        "[AI:codex] fix: whole (BUG-1)",
        false,
        false,
    )
    .unwrap();
    let path = clone.join(".aida/native-publication.json");
    let declared: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(declared["completes_spec"], true);
    let write = |edit: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>)| {
        let mut value = declared.clone();
        edit(value.as_object_mut().unwrap());
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    };
    let read = || crate::native_publication::read(&fx.main, &clone, "BUG-1");
    let partial = "[AI:codex] fix: whole (Refs BUG-1)";
    let complete = "[AI:codex] fix: whole (BUG-1)";
    assert_eq!(read().unwrap().as_deref(), Some(complete));

    // An advisor decomposes BUG-1: a child slice is outstanding.
    let storage = aida_core::Storage::new(fx.main.join("requirements.yaml"));
    storage
        .update_atomically(|s| {
            let mut child = aida_core::Requirement::new("later slice".into(), String::new());
            child.spec_id = Some("TASK-2".into());
            let child_id = child.id;
            s.requirements.push(child);
            s.get_requirement_by_spec_id_mut("BUG-1")
                .unwrap()
                .relationships
                .push(aida_core::Relationship {
                    rel_type: aida_core::RelationshipType::Parent,
                    target_id: child_id,
                    created_at: None,
                    created_by: None,
                });
        })
        .unwrap();
    for (label, edit) in [
        (
            "true",
            &(|_: &mut serde_json::Map<_, _>| {}) as &dyn Fn(&mut serde_json::Map<_, _>),
        ),
        ("missing", &|m| {
            m.remove("completes_spec");
        }),
        ("null", &|m| {
            m.insert("completes_spec".into(), serde_json::Value::Null);
        }),
    ] {
        write(edit);
        assert_eq!(read().unwrap().as_deref(), Some(partial), "{label}");
    }

    // No child outstanding any more: a missing or null field is still not
    // a completing declaration.
    storage
        .update_atomically(|s| {
            s.get_requirement_by_spec_id_mut("TASK-2").unwrap().status =
                aida_core::RequirementStatus::Completed;
        })
        .unwrap();
    write(&|m| {
        m.remove("completes_spec");
    });
    assert_eq!(read().unwrap().as_deref(), Some(partial));
    write(&|_| {});
    assert_eq!(read().unwrap().as_deref(), Some(complete));

    // Unavailable store: never a completing publication.
    std::fs::rename(
        fx.main.join("requirements.yaml"),
        fx.main.join("requirements.yaml.away"),
    )
    .unwrap();
    match read() {
        Ok(Some(message)) => assert_eq!(message, partial),
        Ok(None) => {}
        Err(e) => assert!(!format!("{e:#}").is_empty()),
    }
}

/// F2: the host's publication subject reads past its own reconciliation
/// merge to the publication commit; an unreadable tip yields nothing.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_f2_publication_subject_skips_host_reconciliation() {
    let fx = fixture();
    std::fs::write(fx.main.join("work.txt"), "work\n").unwrap();
    git_ok(&fx.main, &["add", "work.txt"]);
    git_ok(&fx.main, &["commit", "-qm", "[AI:codex] fix: work (BUG-1)"]);
    git_ok(&fx.main, &["checkout", "-qb", "remote-side", "HEAD~1"]);
    std::fs::write(fx.main.join("remote.txt"), "remote\n").unwrap();
    git_ok(&fx.main, &["add", "remote.txt"]);
    git_ok(&fx.main, &["commit", "-qm", "remote work (Refs BUG-1)"]);
    git_ok(&fx.main, &["checkout", "-q", "main"]);
    let host = format!(
        "{} (Refs BUG-1)",
        crate::ship_from_seat::HOST_RECONCILE_SUBJECT
    );
    git_ok(
        &fx.main,
        &["merge", "-q", "--no-ff", "-m", &host, "remote-side"],
    );
    let tip = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    assert_eq!(
        crate::ship_from_seat::publication_subject(&fx.main, &tip).as_deref(),
        Some("[AI:codex] fix: work (BUG-1)")
    );
    assert_eq!(
        crate::ship_from_seat::publication_subject(&fx.main, &"0".repeat(40)),
        None
    );
    // A round whose only new commit is the reconciliation merge has no
    // publication subject: the walk never reaches default-branch history.
    git_ok(&fx.main, &["checkout", "-qb", "merge-only", "origin/main"]);
    git_ok(
        &fx.main,
        &["merge", "-q", "--no-ff", "-m", &host, "remote-side"],
    );
    let tip = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    assert_eq!(
        crate::ship_from_seat::publication_subject(&fx.main, &tip),
        None
    );
}

/// F2 end to end: a completing rework whose published tip is the host's
/// `(Refs …)` reconciliation merge still sets the spec Done and retitles the
/// existing Refs PR to the completing trailer.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_f2_completing_rework_survives_host_reconciliation() {
    let fx = fixture();
    let branch = "reconciled";
    let clone = seat_with_publication_pending(&fx, "reconciled", "c0ffee269611", branch);
    set_bug_1_status(&fx, aida_core::RequirementStatus::Approved);
    let subject = "[AI:codex] fix: rework (BUG-1)";
    test_commit(&fx.main, &clone, branch, subject)
        .unwrap()
        .unwrap();
    // The remote PR head moved meanwhile (a diverged earlier round).
    git_ok(
        &fx.main,
        &["checkout", "-qb", "remote-round", "origin/main"],
    );
    std::fs::write(fx.main.join("remote.txt"), "remote\n").unwrap();
    git_ok(&fx.main, &["add", "remote.txt"]);
    git_ok(&fx.main, &["commit", "-qm", "earlier round (Refs BUG-1)"]);
    git_ok(
        &fx.main,
        &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
    );
    git_ok(&fx.main, &["checkout", "-q", "main"]);
    // The host reconciliation merge, in the shape `merge_publication_head`
    // leaves: first parent the seat's own tip.
    let origin = fx.origin.to_str().unwrap().to_string();
    git_ok(
        &clone,
        &["fetch", "-q", &origin, &format!("refs/heads/{branch}")],
    );
    let host = format!(
        "{} (Refs BUG-1)",
        crate::ship_from_seat::HOST_RECONCILE_SUBJECT
    );
    git_ok(
        &clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Host",
            "-c",
            "user.email=host@example.com",
            "merge",
            "-q",
            "--no-ff",
            "-m",
            &host,
            "FETCH_HEAD",
        ],
    );
    assert_eq!(git_ok(&clone, &["log", "-1", "--format=%s"]), host);
    let forge = crate::forge::fake::RecordingForge {
        open_for_branch: crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 77,
            url: "https://example.test/pull/77".into(),
            branch: branch.into(),
            base: "main".into(),
            title: Some("[AI:codex] fix: rework (Refs BUG-1)".into()),
        }),
        metadata_branch: branch.into(),
        ..crate::forge::fake::RecordingForge::new()
    };
    crate::ship_from_seat::run_from(
        &fx.main,
        opts(&clone, false, false),
        &crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(forge.clone()),
            after_open: &|_, _| {},
        },
    )
    .unwrap();
    assert_eq!(
        git_ok(
            &fx.origin,
            &["log", "-1", "--format=%s", &format!("refs/heads/{branch}")]
        ),
        host
    );
    assert_eq!(bug_1_status(&fx), aida_core::RequirementStatus::Done);
    assert_eq!(
        forge.retitled.lock().unwrap().as_slice(),
        [(77, "[AI:codex] fix: rework (BUG-1)".to_string())]
    );
}

/// Round-4 finding 1: origin accepts a completing rework push and the forge
/// then fails (the open-PR lookup errors). The PR bookkeeping fails the
/// publication, but the pushed complete work is still Done.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_r4_done_survives_forge_failure_after_confirmed_push() {
    let fx = fixture();
    let branch = "forge-down";
    let clone = seat_with_publication_pending(&fx, "forge-down", "c0ffee269641", branch);
    // A rework round: the spec went back to Approved.
    set_bug_1_status(&fx, aida_core::RequirementStatus::Approved);
    let subject = "[AI:codex] fix: rework (BUG-1)";
    test_commit(&fx.main, &clone, branch, subject)
        .unwrap()
        .unwrap();
    let forge = crate::forge::fake::RecordingForge {
        open_for_branch: crate::forge::ChangeLookup::CliFailed("forge unavailable".into()),
        ..crate::forge::fake::RecordingForge::new()
    };
    let err = crate::ship_from_seat::run_from(
        &fx.main,
        opts(&clone, false, false),
        &crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|_| Box::new(forge.clone()),
            after_open: &|_, _| {},
        },
    )
    .expect_err("the failed PR lookup fails the publication");
    assert!(format!("{err:#}").contains("was pushed"), "{err:#}");
    assert_eq!(
        git_ok(
            &fx.origin,
            &["log", "-1", "--format=%s", &format!("refs/heads/{branch}")]
        ),
        subject,
        "origin accepted the push"
    );
    assert_eq!(bug_1_status(&fx), aida_core::RequirementStatus::Done);
}

/// AC4 / F7: a launch refused before start never sets Done, even with a
/// completing declaration and completing work already committed in the seat.
/// Drives the real standalone implementer launch to its refusal receipt and
/// then reloads the spec.
// trace:BUG-2696 | ai:claude
#[test]
fn bug_2696_f7_refused_before_start_never_sets_done() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::session::HeadlessVendor;
    let fx = fixture();
    std::fs::create_dir_all(fx.main.join(".aida")).unwrap();
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "[contained.vendors]\ncodex = \"native\"\n",
    )
    .unwrap();
    git_ok(&fx.main, &["add", ".aida/config.toml"]);
    git_ok(&fx.main, &["commit", "-qm", "native policy"]);
    git_ok(
        &fx.main,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    let lease = "c0ffee269612";
    let clone = seat_with_publication_pending(&fx, "refused", lease, "refused");
    set_bug_1_status(&fx, aida_core::RequirementStatus::InProgress);
    // Retained publication evidence: a completing declaration and a
    // completing commit already in the seat.
    crate::native_publication::prepare(&fx.main, &clone).unwrap();
    let requested = "[AI:codex] fix: complete (BUG-1)";
    crate::native_publication::declare(&clone, Some("BUG-1"), requested, false, false).unwrap();
    test_commit(&fx.main, &clone, "refused", requested)
        .unwrap()
        .unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_OS_WRAP", Some("0")),
        ("AIDA_CONTAINED", None),
        ("AIDA_AGENT_CMD", Some("/bin/true")),
        ("AIDA_HOME", Some(fx.root.to_str().unwrap())),
        ("HOME", Some(fx.root.to_str().unwrap())),
        ("AIDA_SESSION_GRANT", None),
        ("AIDA_SESSION_ROLE", None),
    ]);
    let _cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    // An unwritable host binding destination refuses the launch before any
    // child can spawn.
    let binding = fx
        .main
        .join(format!(".aida/native-publications/{lease}.json"));
    let _ = std::fs::remove_file(&binding);
    std::fs::create_dir_all(&binding).unwrap();
    let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
        cause: "test".into(),
    };
    let error =
        crate::standalone_implementer::run_for_test(crate::standalone_implementer::Launch {
            project_root: &fx.main,
            vendor: HeadlessVendor::Codex,
            prompt: "go",
            session_id: "test",
            spec: "BUG-1",
            lease_id: lease,
            branch: "refused",
            contained: false,
            child_grant: &grant,
            host_main: Some(&fx.main),
            no_publish: false,
        })
        .expect_err("the launch must be refused before start");
    let receipts: Vec<_> = std::fs::read_dir(fx.main.join(".aida/lane-results"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(receipts.len(), 1, "{error:#}");
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&receipts[0]).unwrap()).unwrap();
    assert_eq!(receipt["result"], "refused-before-start");
    assert_eq!(receipt["started"], false);
    assert_eq!(
        bug_1_status(&fx),
        aida_core::RequirementStatus::InProgress,
        "a refused-before-start launch must never set Done"
    );
}

// The one terminal result line a production lane boundary emitted, checked
// for the retained-seat notice: present, naming `clone`, only when `dirty`.
// trace:BUG-2607 | ai:claude
pub(crate) fn assert_retention_notice(lines: &[String], kind: &str, clone: &Path, dirty: bool) {
    let [line] = lines else {
        panic!("expected exactly one terminal result line, got {lines:?}");
    };
    assert!(line.starts_with(&format!("implementer: {kind} ")), "{line}");
    match line.split_once(" retained: dirty or unpublished work at ") {
        Some((_, rest)) => {
            // Later markers (an os_wrap note) may follow the retained path.
            let path = rest.split_whitespace().next().unwrap_or_default();
            assert!(
                dirty,
                "a clean or removed seat must not be reported: {line}"
            );
            assert_eq!(
                Path::new(path).canonicalize().unwrap(),
                clone.canonicalize().unwrap(),
                "{line}"
            );
        }
        None => assert!(!dirty, "the retained dirty seat must be reported: {line}"),
    }
}

// trace:BUG-2607 | ai:claude
// Fields drop in order: the guards before the fixture they point into.
pub(super) struct RefusedLaunch {
    _cwd: crate::session::contained_cwd_seam::CwdGuard,
    _env: crate::test_env::AmbientGuard,
    pub(super) clone: PathBuf,
    pub(super) fx: Fixture,
}

pub(super) const REFUSED_LEASE: &str = "c0ffee260701";
pub(super) const REFUSED_BRANCH: &str = "early-refusal";

// A leased seat clone whose launch is refused because its vendor is missing.
// `dirty` keeps the seat's pending file; otherwise the clone is clean.
// trace:BUG-2607 | ai:claude
fn refused_launch(dirty: bool) -> RefusedLaunch {
    let launch = lane_seat(dirty, |_, _| {
        vec![("AIDA_AGENT_CMD", Some("/aida-missing-test-vendor".into()))]
    });
    crate::lane_fast_gate::begin(&launch.fx.main, REFUSED_BRANCH).unwrap();
    launch
}

// A leased seat clone for a lane launch; `dirty` keeps the seat's pending
// file, otherwise the clone is clean. `setup` prepares the fixture and
// returns the launcher environment it needs (at least AIDA_AGENT_CMD).
// trace:BUG-2607 | ai:claude
fn lane_seat(
    dirty: bool,
    setup: impl FnOnce(&Fixture, &Path) -> Vec<(&'static str, Option<String>)>,
) -> RefusedLaunch {
    lane_seat_configured(dirty, "", setup)
}

// [`lane_seat`] whose trusted default-branch config also carries `config_extra`
// (e.g. a `[validation]` table), committed before the seat is cloned.
// trace:BUG-2705 | ai:claude
fn lane_seat_configured(
    dirty: bool,
    config_extra: &str,
    setup: impl FnOnce(&Fixture, &Path) -> Vec<(&'static str, Option<String>)>,
) -> RefusedLaunch {
    let fx = fixture();
    // Reach the vendor spawn on a host short of the default disk floor.
    let config = fx.main.join(".aida/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let mut body = std::fs::read_to_string(&config).unwrap_or_default();
    body.push_str("\n[doctor.disk_headroom]\nmin_free_gib = 1\n");
    body.push_str(config_extra);
    std::fs::write(&config, body).unwrap();
    git_ok(&fx.main, &["add", ".aida/config.toml"]);
    git_ok(&fx.main, &["commit", "-qm", "disk floor"]);
    git_ok(
        &fx.main,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    let clone = seat_with_publication_pending(&fx, REFUSED_BRANCH, REFUSED_LEASE, REFUSED_BRANCH);
    if !dirty {
        std::fs::remove_file(clone.join(format!("{REFUSED_BRANCH}.txt"))).unwrap();
    }
    let mut keys = vec![
        ("AIDA_OS_WRAP", Some("0".to_string())),
        ("AIDA_CONTAINED", None),
        ("AIDA_TEE_HEADLESS", Some("0".to_string())),
    ];
    keys.extend(setup(&fx, &clone));
    let keys: Vec<(&'static str, Option<&str>)> = keys
        .iter()
        .map(|(key, value)| (*key, value.as_deref()))
        .collect();
    let env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &fx.main,
        "advisor",
        &["implementer"],
        &keys,
    );
    let cwd = crate::session::contained_cwd_seam::pin(&fx.main);
    RefusedLaunch {
        fx,
        clone,
        _env: env,
        _cwd: cwd,
    }
}

// trace:BUG-2607 | ai:claude
fn run_refused_launch(
    launch: &RefusedLaunch,
    attempt: Option<&crate::lane_result::Attempt>,
) -> anyhow::Error {
    let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
        cause: "test".into(),
    };
    crate::standalone_implementer::run_recorded(
        crate::standalone_implementer::Launch {
            project_root: &launch.fx.main,
            vendor: crate::session::HeadlessVendor::Codex,
            prompt: "go",
            session_id: "test",
            spec: "BUG-1",
            lease_id: REFUSED_LEASE,
            branch: REFUSED_BRANCH,
            contained: false,
            child_grant: &grant,
            host_main: Some(&launch.fx.main),
            no_publish: false,
        },
        crate::lane_admission::Startup::reserve_pickup().unwrap(),
        attempt,
        None,
        None,
    )
    .unwrap_err()
}

// A standalone launch refused before its agent starts reports the seat it
// keeps, through the runner's own terminal boundary.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_refused_standalone_launch_reports_only_a_dirty_retained_seat() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    for dirty in [true, false] {
        let launch = refused_launch(dirty);
        crate::lane_result::take_emitted_lines();
        let error = run_refused_launch(&launch, None);
        assert!(
            !format!("{error:#}").contains("lane launch refused"),
            "the launch must reach its vendor spawn: {error:#}"
        );
        let lines = crate::lane_result::take_emitted_lines();
        assert!(!lines.is_empty(), "no terminal line for {error:#}");
        assert_retention_notice(&lines, "refused-before-start", &launch.clone, dirty);
    }
}

// A queue pickup's refused launch defers its terminal line to the queue,
// which reports it after rollback: a removed seat is not named, a seat the
// rollback kept is named only when dirty.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_queue_refusal_reports_retention_after_rollback() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    for (dirty, rolled_back) in [(true, false), (false, false), (true, true)] {
        let launch = refused_launch(dirty);
        let attempt = crate::lane_result::Attempt::begin(&launch.fx.main, "BUG-1", None).unwrap();
        attempt.set_seat_tree(&launch.clone);
        crate::lane_result::take_emitted_lines();
        let error = run_refused_launch(&launch, Some(&attempt));
        assert!(
            !format!("{error:#}").contains("lane launch refused"),
            "the launch must reach its vendor spawn: {error:#}"
        );
        assert!(
            crate::lane_result::take_emitted_lines().is_empty(),
            "the queue, not the runner, reports a refused pickup: {error:#}"
        );
        if rolled_back {
            std::fs::remove_file(crate::lease_path(&launch.fx.main, REFUSED_LEASE)).unwrap();
            std::fs::remove_dir_all(&launch.clone).unwrap();
        }
        attempt.finish_result(&Err(error)).unwrap();
        assert_retention_notice(
            &crate::lane_result::take_emitted_lines(),
            "refused-before-start",
            &launch.clone,
            dirty && !rolled_back,
        );
    }
}

// A lane on a leased seat clone whose (mock Claude) agent starts and runs
// `body`. `setup` prepares anything else the path needs and returns further
// launcher environment.
// trace:BUG-2607 | ai:claude
fn started_lane(
    dirty: bool,
    body: impl FnOnce(&Fixture, &Path) -> String,
    setup: impl FnOnce(&Fixture, &Path) -> Vec<(&'static str, Option<String>)>,
) -> RefusedLaunch {
    started_lane_configured(dirty, "", body, setup)
}

// [`started_lane`] with `config_extra` in the trusted default-branch config.
// trace:BUG-2705 | ai:claude
pub(super) fn started_lane_configured(
    dirty: bool,
    config_extra: &str,
    body: impl FnOnce(&Fixture, &Path) -> String,
    setup: impl FnOnce(&Fixture, &Path) -> Vec<(&'static str, Option<String>)>,
) -> RefusedLaunch {
    lane_seat_configured(dirty, config_extra, |fx, clone| {
        let vendor = fx.root.join("mock-claude");
        crate::test_exec::write_executable(
            &vendor,
            format!(
                "#!/bin/sh\n{}\necho '{{\"type\":\"result\",\"is_error\":false,\"result\":\"Stopped.\"}}'\n",
                body(fx, clone)
            ),
        );
        let mut keys = vec![(
            "AIDA_AGENT_CMD",
            Some(vendor.to_string_lossy().into_owned()),
        )];
        keys.extend(setup(fx, clone));
        keys
    })
}

// Run a started lane through the runner's own terminal boundaries; its
// error and the result lines it emitted.
// trace:BUG-2607 | ai:claude
fn run_started_lane(lane: &RefusedLaunch) -> (anyhow::Error, Vec<String>) {
    let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
        cause: "test".into(),
    };
    crate::lane_result::take_emitted_lines();
    let error =
        crate::standalone_implementer::run_for_test(crate::standalone_implementer::Launch {
            project_root: &lane.fx.main,
            vendor: crate::session::HeadlessVendor::Claude,
            prompt: "go",
            session_id: "019e0000-0000-7000-8000-000000002607",
            spec: "BUG-1",
            lease_id: REFUSED_LEASE,
            branch: REFUSED_BRANCH,
            contained: false,
            child_grant: &grant,
            host_main: Some(&lane.fx.main),
            no_publish: false,
        })
        .expect_err("an early terminal lane is not a success");
    (error, crate::lane_result::take_emitted_lines())
}

// trace:BUG-2607 | ai:claude
fn no_setup(_: &Fixture, _: &Path) -> Vec<(&'static str, Option<String>)> {
    Vec::new()
}

// Empty-rework routing: the rework PR is unchanged and still conflicting,
// so the lane is routed back; its result line names the seat only when the
// seat holds work. A clean exit's leftover edits get the host post-exit
// commit (BUG-2705), so the dirty seat's child holds the index lock: the host
// commit is refused and the work stays retained in the seat.
// trace:BUG-2607 | ai:claude
// trace:BUG-2705 | ai:claude
#[test]
fn bug_2607_empty_rework_reports_only_a_dirty_retained_seat() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    for dirty in [true, false] {
        let lane = started_lane(
            dirty,
            |_, clone| {
                if dirty {
                    format!("cd '{}' && : > .git/index.lock", clone.display())
                } else {
                    String::new()
                }
            },
            |fx, clone| {
                let config = fx.main.join(".aida/config.toml");
                let mut body = std::fs::read_to_string(&config).unwrap();
                body.push_str("\n[forge]\nprovider = \"github\"\n");
                std::fs::write(&config, body).unwrap();
                crate::test_env::enroll_synthetic_home(&fx.main).unwrap();
                let mut req = aida_core::Requirement::new("Rework".into(), String::new());
                req.spec_id = Some("BUG-1".into());
                req.status = aida_core::RequirementStatus::InProgress;
                aida_core::object_store::write_object(&fx.main.join(".aida-store/objects"), &req)
                    .unwrap();
                // The forge still has the launch head, conflicting, unchecked.
                let head = git_ok(clone, &["rev-parse", "HEAD"]);
                let bin = fx.root.join("gh-bin");
                std::fs::create_dir_all(&bin).unwrap();
                crate::test_exec::write_executable(
                    &bin.join("gh"),
                    format!(
                        "#!/bin/sh\ncase \"$2\" in\n\
                         view) printf '%s' '{{\"state\":\"OPEN\",\"headRefOid\":\"{head}\",\"mergeable\":\"CONFLICTING\"}}' ;;\n\
                         checks) echo 'no checks reported on the rework branch' >&2; exit 1 ;;\n\
                         *) exit 1 ;;\nesac\n"
                    ),
                );
                let path = format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display());
                vec![
                    ("PATH", Some(path)),
                    ("AIDA_USER", Some("queue-fixture-user".into())),
                ]
            },
        );
        let head = git_ok(&lane.clone, &["rev-parse", "HEAD"]);
        crate::standalone_implementer::TEST_PR
            .with(|p| *p.borrow_mut() = Some(Some((7, Some(head)))));
        let (error, lines) = run_started_lane(&lane);
        crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = None);
        assert_eq!(
            crate::exit_code_for_error(&error),
            crate::standalone_implementer::EMPTY_REWORK_EXIT_CODE,
            "{error:#}"
        );
        assert!(
            lines.iter().all(|l| l.contains(" reason=empty-rework ")),
            "{lines:?}"
        );
        assert_retention_notice(&lines, "no-change-with-reason", &lane.clone, dirty);
    }
}

// A started child's punt or hold, when mirroring it to the host then fails,
// is finalized from the seat's own signal; that result line names the seat
// only when the seat holds work.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_started_signal_handling_reports_only_a_dirty_retained_seat() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    for (signal, body, host_dir, kind, reason, code) in [
        (
            "AIDA_PUNT_SIGNAL_FILE",
            r#"{"spec":"BUG-1","category":"design-fork","detail":"two valid designs"}"#,
            "punt-signals",
            "punted",
            "explicit-punt",
            crate::standalone_implementer::PUNTED_EXIT_CODE,
        ),
        (
            "AIDA_HOLD_SIGNAL_FILE",
            r#"{"spec":"BUG-1","branch":"early-refusal"}"#,
            "pr-holds",
            "held",
            "explicit-hold",
            crate::standalone_implementer::HELD_EXIT_CODE,
        ),
    ] {
        for dirty in [true, false] {
            // The child signals, then leaves a file where the host's mirror
            // directory belongs, so the runner fails after the start.
            let lane = started_lane(
                dirty,
                |fx, _| {
                    let host = fx.main.join(".aida").join(host_dir);
                    format!(
                        "printf '%s' '{body}' > \"${signal}\"\nrm -rf \"{host}\"\n: > \"{host}\"",
                        host = host.display()
                    )
                },
                no_setup,
            );
            let (error, lines) = run_started_lane(&lane);
            assert_eq!(crate::exit_code_for_error(&error), code, "{error:#}");
            assert!(
                lines
                    .iter()
                    .all(|l| l.contains(&format!(" reason={reason} "))),
                "{lines:?}"
            );
            assert_retention_notice(&lines, kind, &lane.clone, dirty);
        }
    }
}

// A pending merge the agent leaves in its seat is retained before any
// publication; the result line adds the dirty-seat notice only when the
// seat holds work.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_pending_merge_reports_only_a_dirty_retained_seat() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    for dirty in [true, false] {
        let lane = started_lane(
            dirty,
            |_, clone| {
                let head = git_ok(clone, &["rev-parse", "HEAD"]);
                format!(
                    "printf '%s\\n' {head} > \"{}\"",
                    clone.join(".git/MERGE_HEAD").display()
                )
            },
            no_setup,
        );
        let (error, lines) = run_started_lane(&lane);
        assert!(
            format!("{error:#}").contains("pending merge retained at"),
            "{error:#}"
        );
        assert!(
            lines.iter().all(|l| l.contains(" reason=retained-merge ")
                && l.contains(" retained: pending merge retained at ")),
            "{lines:?}"
        );
        assert_retention_notice(&lines, "failed-after-start", &lane.clone, dirty);
    }
}

// A started lane that fails without a usable signal is finalized as
// failed-after-start, naming the seat only when the seat holds work.
// trace:BUG-2607 | ai:claude
#[test]
fn bug_2607_failed_after_start_reports_only_a_dirty_retained_seat() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    for dirty in [true, false] {
        // An unreadable punt signal fails reconciliation after the start.
        let lane = started_lane(
            dirty,
            |_, _| "printf 'not json' > \"$AIDA_PUNT_SIGNAL_FILE\"".into(),
            no_setup,
        );
        let (error, lines) = run_started_lane(&lane);
        assert_ne!(
            crate::exit_code_for_error(&error),
            crate::standalone_implementer::PUNTED_EXIT_CODE,
            "{error:#}"
        );
        assert!(
            lines.iter().all(|l| l.contains(" reason=lane-failed ")),
            "{lines:?}"
        );
        assert_retention_notice(&lines, "failed-after-start", &lane.clone, dirty);
    }
}

// Commit `subject` in the seat and push the seat's own branch to origin, as
// an earlier self-published lane round did.
// trace:BUG-2696 | ai:claude
fn self_push(clone: &Path, branch: &str, subject: &str) {
    std::fs::write(clone.join("self-pushed.txt"), format!("{subject}\n")).unwrap();
    git_ok(clone, &["add", "-A"]);
    git_ok(
        clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Lane",
            "-c",
            "user.email=lane@example.com",
            "commit",
            "-qm",
            subject,
        ],
    );
    git_ok(
        clone,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "-q",
            "origin",
            &format!("HEAD:{branch}"),
        ],
    );
}

// Shell for a mock lane child that commits `subject` in its seat and pushes
// its own branch to origin, as a self-publishing Claude lane does.
// trace:BUG-2696 | ai:claude
pub(super) fn self_push_body(clone: &Path, subject: &str) -> String {
    format!(
        "cd '{clone}' && printf '%s\\n' '{subject}' > self-pushed.txt && \
         git -c maintenance.auto=false -c gc.auto=0 add -A && \
         git -c maintenance.auto=false -c gc.auto=0 -c core.hooksPath=/dev/null \
         -c user.name=Lane -c user.email=lane@example.com commit -qm '{subject}' && \
         git -c maintenance.auto=false -c gc.auto=0 -c core.hooksPath=/dev/null \
         push -q origin HEAD:{REFUSED_BRANCH}",
        clone = clone.display()
    )
}

// BUG-1's status in the store the lane host's Done write resolves.
// trace:BUG-2696 | ai:claude
pub(super) fn lane_bug_1_status(fx: &Fixture) -> aida_core::RequirementStatus {
    crate::lane_recovery::storage_for(&fx.main)
        .unwrap()
        .load()
        .unwrap()
        .get_requirement_by_spec_id("BUG-1")
        .unwrap()
        .status
        .clone()
}

// Seed BUG-1 at `status` in both stores a lane host may resolve: the seat's
// hermetic host reads the distributed store, as the empty-rework lane test
// does.
// trace:BUG-2696 | ai:claude
pub(super) fn seed_lane_spec(fx: &Fixture, status: aida_core::RequirementStatus) {
    crate::test_env::enroll_synthetic_home(&fx.main).unwrap();
    let mut req = title_spec("Repair seat publication");
    req.status = status.clone();
    aida_core::object_store::write_object(&fx.main.join(".aida-store/objects"), &req).unwrap();
    set_bug_1_status(fx, status);
}

/// BUG-2696 reopen (D3, AC1): a self-publishing lane pushes its own branch,
/// so the host never runs seat publication. Driven through the real
/// standalone implementer runner `aida queue work` launches (a mock Claude
/// child commits and pushes), its completing push sets the spec Done. A
/// `(Refs ...)` push and a round that pushed nothing new (origin already at a
/// completing tip from an earlier round) leave the spec where it was. A
/// rework round (the spec back at Approved via `aida queue rework`) whose
/// push completes it also reaches Done, and so does the production failure:
/// a rework round from InProgress over an earlier round's PR head. A spec
/// already terminal never moves.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_self_published_lane_completing_push_sets_done() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    let complete = "[AI:claude] fix: complete (BUG-1)";
    let partial = "[AI:claude] fix: one slice (Refs BUG-1)";
    use aida_core::RequirementStatus::{Approved, Completed, Done, InProgress};
    for (case, seed, want) in [
        ("completing self-push", InProgress, Done),
        ("rework completing self-push", Approved, Done),
        ("rework from in-progress", InProgress, Done),
        ("terminal spec", Completed, Completed),
        ("refs self-push", InProgress, InProgress),
        ("no new push", InProgress, InProgress),
    ] {
        let lane = started_lane(
            false,
            |_, clone| match case {
                "completing self-push"
                | "rework completing self-push"
                | "rework from in-progress"
                | "terminal spec" => self_push_body(clone, complete),
                "refs self-push" => self_push_body(clone, partial),
                _ => String::new(),
            },
            |fx, clone| {
                if case == "no new push" {
                    // An earlier round already pushed a completing tip; this
                    // round starts there and pushes nothing.
                    self_push(clone, REFUSED_BRANCH, complete);
                }
                if case == "rework from in-progress" {
                    // The production failure: an earlier round's PR head is
                    // on origin, `aida queue rework` put the spec back to
                    // InProgress, and this round pushes a completing commit.
                    self_push(clone, REFUSED_BRANCH, partial);
                }
                seed_lane_spec(fx, seed.clone());
                Vec::new()
            },
        );
        assert_eq!(lane_bug_1_status(&lane.fx), seed, "{case}: seeded");
        crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = Some(Some((7, None))));
        let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
            cause: "test".into(),
        };
        let result =
            crate::standalone_implementer::run_for_test(crate::standalone_implementer::Launch {
                project_root: &lane.fx.main,
                vendor: crate::session::HeadlessVendor::Claude,
                prompt: "go",
                session_id: "019e0000-0000-7000-8000-000000002696",
                spec: "BUG-1",
                lease_id: REFUSED_LEASE,
                branch: REFUSED_BRANCH,
                contained: false,
                child_grant: &grant,
                host_main: Some(&lane.fx.main),
                no_publish: false,
            });
        crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = None);
        if case != "no new push" {
            assert_eq!(
                git_ok(
                    &lane.fx.origin,
                    &[
                        "log",
                        "-1",
                        "--format=%s",
                        &format!("refs/heads/{REFUSED_BRANCH}")
                    ]
                ),
                if case == "refs self-push" {
                    partial
                } else {
                    complete
                },
                "{case}: the child pushed its own branch"
            );
        }
        assert_eq!(
            lane_bug_1_status(&lane.fx),
            want,
            "{case}: lane result {result:?}"
        );
    }
}

/// BUG-2696 reopen (D3, A2): the self-published Done write fails closed. An
/// unknown launch head, a failed exit and a publication hold each set
/// nothing for a completing push the lane did make; the positive control
/// with the same push sets Done.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_self_published_done_fails_closed() {
    if !bwrap_live_or_skip() {
        return;
    }
    for case in ["unknown launch head", "failed exit", "held", "control"] {
        let fx = fixture();
        let clone = seat_with_publication_pending(&fx, "self-push", "c0ffee269620", "self-push");
        std::fs::remove_file(clone.join("self-push.txt")).unwrap();
        set_bug_1_status(&fx, aida_core::RequirementStatus::InProgress);
        let launch = git_ok(&clone, &["rev-parse", "HEAD"]);
        self_push(&clone, "self-push", "[AI:claude] fix: complete (BUG-1)");
        if case == "held" {
            crate::punt::write_hold_signal(
                &crate::punt::hold_signal_path(&fx.main, "BUG-1"),
                &crate::punt::HoldSignal {
                    spec: "BUG-1".into(),
                    branch: "self-push".into(),
                    reason: Some("manual gate".into()),
                    spec_key: None,
                },
            )
            .unwrap();
        }
        let completes = crate::ship_from_seat::mark_done_after_self_published_round(
            &fx.main,
            &clone,
            "BUG-1",
            "self-push",
            (case != "unknown launch head").then_some(launch.as_str()),
            case != "failed exit",
        );
        let want = if case == "control" {
            aida_core::RequirementStatus::Done
        } else {
            aida_core::RequirementStatus::InProgress
        };
        assert_eq!(completes, case == "control", "{case}");
        assert_eq!(bug_1_status(&fx), want, "{case}");
    }
}

// Merge a side commit into the seat with the host's reconciliation subject
// and push the seat's branch, as a round that only reconciled a diverged
// remote PR head does.
// trace:BUG-2696 | ai:claude
fn reconcile_push(clone: &Path, branch: &str) {
    let git = |args: &[&str]| {
        let mut full = vec![
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Host",
            "-c",
            "user.email=host@example.com",
        ];
        full.extend_from_slice(args);
        git_ok(clone, &full)
    };
    let seat_branch = git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    git(&["checkout", "-qb", "remote-side", "HEAD~1"]);
    std::fs::write(clone.join("remote-side.txt"), "remote\n").unwrap();
    git(&["add", "remote-side.txt"]);
    git(&["commit", "-qm", "remote work (Refs BUG-1)"]);
    git(&["checkout", "-q", &seat_branch]);
    let host = format!(
        "{} (Refs BUG-1)",
        crate::ship_from_seat::HOST_RECONCILE_SUBJECT
    );
    git(&["merge", "-q", "--no-ff", "-m", &host, "remote-side"]);
    git(&["push", "-q", "origin", &format!("HEAD:{branch}")]);
}

/// BUG-2696 round 9, finding 1: the self-published completion declaration
/// is bounded to THIS round. An earlier round's completing commit stays on
/// the branch, the spec is reopened to Approved, and this round pushes only
/// a host reconciliation merge: the moved, origin-confirmed tip carries no
/// completion of its own, so the status stays put. The control pushes a new
/// completing commit beneath the reconciliation merge and reaches Done.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_self_published_done_is_bounded_to_the_round() {
    if !bwrap_live_or_skip() {
        return;
    }
    use aida_core::RequirementStatus::{Approved, Done};
    for (case, want) in [("reconcile only", Approved), ("new completion", Done)] {
        let fx = fixture();
        let clone = seat_with_publication_pending(&fx, "self-push", "c0ffee269621", "self-push");
        std::fs::remove_file(clone.join("self-push.txt")).unwrap();
        // The earlier round's completing push, then the reopen.
        self_push(&clone, "self-push", "[AI:claude] fix: complete (BUG-1)");
        set_bug_1_status(&fx, Approved);
        let launch = git_ok(&clone, &["rev-parse", "HEAD"]);
        if case == "new completion" {
            self_push(
                &clone,
                "self-push",
                "[AI:claude] fix: complete the rework (BUG-1)",
            );
        }
        reconcile_push(&clone, "self-push");
        assert_ne!(git_ok(&clone, &["rev-parse", "HEAD"]), launch, "{case}");
        let completes = crate::ship_from_seat::mark_done_after_self_published_round(
            &fx.main,
            &clone,
            "BUG-1",
            "self-push",
            Some(&launch),
            true,
        );
        assert_eq!(completes, case == "new completion", "{case}");
        assert_eq!(bug_1_status(&fx), want, "{case}");
        // The unbounded walk still reaches the old round's completing
        // commit; only the round bound keeps it from counting.
        let tip = git_ok(&fx.origin, &["rev-parse", "refs/heads/self-push"]);
        assert!(
            crate::ship_from_seat::publication_subject(&fx.main, &tip).is_some(),
            "{case}"
        );
        assert_eq!(
            crate::ship_from_seat::publication_subject_since(&fx.main, &tip, Some(&launch))
                .is_some(),
            case == "new completion",
            "{case}"
        );
    }
}

// Run `path` (a queue resume or a drain lane) for a mock Claude child on the
// lane seat, with this run's PR stubbed; the runner's result.
// trace:BUG-2696 | ai:claude
fn run_self_published_exit(lane: &RefusedLaunch, path: &str) -> anyhow::Result<()> {
    use crate::session::{HeadlessResume, HeadlessVendor};
    let grant = crate::gate::seat_authority::HeadlessChildGrant::Baseline {
        cause: "test".into(),
    };
    let tee = crate::headless_tee::TeeOptions {
        enabled: false,
        label: None,
    };
    let session = "019e0000-0000-7000-8000-000000002697";
    let log = lane.fx.root.join(format!("{}.log", path.replace(' ', "-")));
    crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = Some(Some((7, None))));
    let result = match path {
        "queue resume" => crate::queue_cmd::run_queue_resume_to_exit(
            Some(&lane.fx.main),
            &HeadlessResume {
                vendor: HeadlessVendor::Claude,
                session_id: session,
                resume_id: session,
            },
            "go",
            &log,
            &lane.clone,
            &tee,
            false,
            "implementer",
            (&lane.fx.main, "BUG-1", REFUSED_LEASE),
            false,
        ),
        _ => crate::session::run_vendor_headless_to_exit(
            Some(&lane.fx.main),
            HeadlessVendor::Claude,
            "go",
            session,
            &log,
            &tee,
            false,
            Some(REFUSED_LEASE),
            "implementer",
            &grant,
            Some((&lane.clone, REFUSED_BRANCH)),
            true,
            None,
        ),
    };
    crate::standalone_implementer::TEST_PR.with(|p| *p.borrow_mut() = None);
    result.map(|_| ())
}

/// BUG-2696 round 9, finding 2: the two other self-publication exits, a
/// queue resume (`run_queue_resume_to_exit`) and a drain lane
/// (`run_vendor_headless_to_exit`), each driven end to end with a mock
/// Claude child that commits and pushes its own branch. A completing push
/// sets the spec Done (from InProgress, the rework state), which also proves
/// each runner captured its launch head BEFORE the child ran: a head read
/// after the child would equal the pushed tip and set nothing. A `(Refs …)`
/// push and a held (vetoed) completing push leave the spec InProgress.
// trace:BUG-2696 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2696_resume_and_drain_self_published_exits_set_done() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live_or_skip() {
        return;
    }
    let complete = "[AI:claude] fix: complete (BUG-1)";
    let partial = "[AI:claude] fix: one slice (Refs BUG-1)";
    use aida_core::RequirementStatus::{Done, InProgress};
    for path in ["queue resume", "drain"] {
        for (case, want) in [
            ("completing", Done),
            ("refs", InProgress),
            ("held", InProgress),
        ] {
            let lane = started_lane(
                false,
                |fx, clone| match case {
                    "refs" => self_push_body(clone, partial),
                    "held" => {
                        // The child records a manual gate, then pushes.
                        let template = fx.root.join("hold-template.json");
                        crate::punt::write_hold_signal(
                            &template,
                            &crate::punt::HoldSignal {
                                spec: "BUG-1".into(),
                                branch: REFUSED_BRANCH.into(),
                                reason: Some("manual gate".into()),
                                spec_key: None,
                            },
                        )
                        .unwrap();
                        let signal = crate::punt::hold_signal_path(clone, "BUG-1");
                        format!(
                            "mkdir -p '{dir}' && cp '{template}' '{signal}' && {push}",
                            dir = signal.parent().unwrap().display(),
                            template = template.display(),
                            signal = signal.display(),
                            push = self_push_body(clone, complete)
                        )
                    }
                    _ => self_push_body(clone, complete),
                },
                |fx, clone| {
                    seed_lane_spec(fx, InProgress);
                    // A queue resume revalidates the parent seat grant from
                    // the seat; a real seat clone names the host store, so
                    // this one does too (the child commits it with its work).
                    let config = clone.join(".aida/config.toml");
                    // Top-level key: it goes before any table header.
                    let body = format!(
                        "store_path = \"{}\"\n{}",
                        fx.main.join(".aida-store").display(),
                        std::fs::read_to_string(&config).unwrap_or_default()
                    );
                    std::fs::write(&config, body).unwrap();
                    Vec::new()
                },
            );
            let result = run_self_published_exit(&lane, path);
            let pushed = crate::test_git::git_command()
                .arg("-C")
                .arg(&lane.fx.origin)
                .args(["log", "-1", "--format=%s"])
                .arg(format!("refs/heads/{REFUSED_BRANCH}"))
                .output()
                .unwrap();
            let log = std::fs::read_to_string(
                lane.fx.root.join(format!("{}.log", path.replace(' ', "-"))),
            )
            .unwrap_or_default();
            assert_eq!(
                String::from_utf8_lossy(&pushed.stdout).trim(),
                if case == "refs" { partial } else { complete },
                "{path}/{case}: the child pushed its own branch ({result:?}; log {log})"
            );
            assert_eq!(
                lane_bug_1_status(&lane.fx),
                want,
                "{path}/{case}: runner result {result:?}"
            );
        }
    }
}

/// Commit MAIN's union driver, its attribute and a ratchet manifest, push
/// them, and return a writer for the manifest's single test list.
// trace:BUG-2784 | ai:claude
#[cfg(target_os = "linux")]
fn bug_2784_json_list_fixture(fx: &Fixture) -> impl Fn(&Path, &[&str]) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    std::fs::create_dir_all(fx.main.join("scripts")).unwrap();
    for file in [".gitattributes", "scripts/json-union-merge.py"] {
        std::fs::copy(repo.join(file), fx.main.join(file)).unwrap();
    }
    let write = |tree: &Path, tests: &[&str]| {
        let body = serde_json::json!({"groups": [{"filter": "f", "tests": tests}]});
        let body = serde_json::to_string_pretty(&body).unwrap() + "\n";
        std::fs::write(tree.join("scripts/ratchet-set.json"), body).unwrap();
    };
    write(&fx.main, &["a"]);
    git_ok(&fx.main, &["add", "-A"]);
    git_ok(&fx.main, &["commit", "-qm", "ratchet manifest"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    write
}

// Rework preparation runs the union driver from MAIN inside the commit
// sandbox: disjoint ratchet additions merge, and no seat hook runs.
// trace:BUG-2784 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2784_rework_unions_json_list_additions_in_sandbox_without_seat_hooks() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let write = bug_2784_json_list_fixture(&fx);
    let id = "c0ffee278401";
    let clone = seat_with_publication_pending(&fx, "ratchet-union", id, "feat");
    write(&clone, &["a", "left"]);
    let tip = commit_pending(&fx.main, &clone, "feat", "fix: seat (BUG-1)")
        .unwrap()
        .unwrap();
    publish_rework_merge(&fx.main, &clone, "feat", &tip).unwrap();
    write(&fx.main, &["a", "right"]);
    git_ok(&fx.main, &["commit", "-qam", "main ratchet"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    let sentinel = fx.root.join("rework-hook-ran");
    plant_hooks(&clone, &sentinel, &fx.root);
    let body = format!("#!/bin/sh\necho \"$0\" >> '{}'\n", sentinel.display());
    crate::test_exec::write_executable(&clone.join(".git/hooks/post-merge"), &body);
    let conflicts =
        prepare_rework_merge_fixture(&fx.main, &clone, "feat", false, 2784, id).unwrap();
    assert!(conflicts.is_empty(), "{conflicts:?}");
    let merged = std::fs::read_to_string(clone.join("scripts/ratchet-set.json")).unwrap();
    assert!(
        merged.contains("\"left\"") && merged.contains("\"right\""),
        "{merged}"
    );
    assert!(!merged.contains("<<<<<<<"), "{merged}");
    assert!(
        !sentinel.exists(),
        "a seat hook ran during the rework merge"
    );
}

// The publication merge of a moved PR head uses the same driver.
// trace:BUG-2784 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2784_publication_merge_unions_json_list_additions() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let write = bug_2784_json_list_fixture(&fx);
    let clone = seat_with_pending(&fx, "ratchet-publish", "c0ffee278402", "ratchet-publish");
    write(&clone, &["a", "left"]);
    test_commit(
        &fx.main,
        &clone,
        "ratchet-publish",
        "lane work (Refs BUG-1)",
    )
    .unwrap();
    write(&fx.main, &["a", "right"]);
    git_ok(&fx.main, &["commit", "-qam", "remote ratchet"]);
    let remote = git_ok(&fx.main, &["rev-parse", "HEAD"]);
    let message = "merge remote PR head (Refs BUG-1)";
    let pinned =
        crate::ship_from_seat::pending_commit_preflight(&fx.main, &clone, Some("BUG-1"), message)
            .unwrap();
    crate::seat_clone::merge_publication_head(
        &fx.main,
        &clone,
        "ratchet-publish",
        &remote,
        message,
        pinned.pinned,
    )
    .unwrap();
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^2"]), remote);
    let merged = git_ok(&clone, &["show", "HEAD:scripts/ratchet-set.json"]);
    assert!(
        merged.contains("\"left\"") && merged.contains("\"right\""),
        "{merged}"
    );
}

/// BUG-2835: a leased seat clone on branch `name` whose HEAD tracks `files`
/// (added with `-f`, since the seat ignores `/.aida/*`) and, when given,
/// `link` as a symbolic link; then one real change, `fix.txt`, left pending.
// trace:BUG-2835 | ai:claude
#[cfg(target_os = "linux")]
fn bug_2835_seat(
    fx: &Fixture,
    name: &str,
    id: &str,
    files: &[&str],
    link: Option<&str>,
) -> PathBuf {
    let clone = super::s4_host_git_tests::leased_clone_on(fx, name, id, name);
    for path in files {
        let file = clone.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "scaffold\n").unwrap();
        git_ok(&clone, &["add", "-f", "--", path]);
    }
    if let Some(link) = link {
        std::os::unix::fs::symlink("elsewhere", clone.join(link)).unwrap();
        git_ok(&clone, &["add", "--", link]);
    }
    if !files.is_empty() || link.is_some() {
        git_ok(
            &clone,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Seat",
                "-c",
                "user.email=seat@example.com",
                "commit",
                "-qm",
                "scaffold",
            ],
        );
    }
    std::fs::write(clone.join("fix.txt"), "real fix\n").unwrap();
    clone
}

/// The paths a commit changed, as `<status>\t<path>` lines.
#[cfg(target_os = "linux")]
fn bug_2835_changed(clone: &Path, tip: &str) -> String {
    git_ok(
        clone,
        &["diff-tree", "--no-commit-id", "--name-status", "-r", tip],
    )
}

/// a and d: a seat whose tracked `.claude/` is gone is refused with the
/// directory and its count; HEAD, the index and the real change stay. Once
/// `.claude/` is restored the next run commits only the real change.
// trace:BUG-2835 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2835_missing_claude_dir_is_refused_until_restored() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let files = [".claude/a.md", ".claude/b.md", ".claude/c.md"];
    let clone = bug_2835_seat(&fx, "gone", "c0ffee283501", &files, None);
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let index = git_ok(&clone, &["write-tree"]);
    std::fs::remove_dir_all(clone.join(".claude")).unwrap();
    let message = "fix: real (Refs BUG-1)";
    let err = format!(
        "{:#}",
        commit_pending(&fx.main, &clone, "gone", message).unwrap_err()
    );
    assert!(err.contains(".claude (3 tracked files)"), "{err}");
    assert!(err.contains("Nothing was committed"), "{err}");
    let restore = format!("git -C {} checkout HEAD -- .claude", clone.display());
    assert!(err.contains(&restore), "{err}");
    assert!(err.contains("commit it in the seat by hand"), "{err}");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
    assert_eq!(git_ok(&clone, &["write-tree"]), index, "the index moved");
    assert!(clone.join("fix.txt").exists(), "the real change is kept");

    git_ok(&clone, &["checkout", "HEAD", "--", ".claude"]);
    let tip = commit_pending(&fx.main, &clone, "gone", message)
        .unwrap()
        .unwrap();
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD^"]), base);
    assert_eq!(bug_2835_changed(&clone, &tip), "A\tfix.txt");
}

/// b: one deleted file of three is ordinary work and is committed.
// trace:BUG-2835 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2835_single_scaffold_deletion_is_committed() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let files = [".claude/a.md", ".claude/b.md", ".claude/c.md"];
    let clone = bug_2835_seat(&fx, "one", "c0ffee283502", &files, None);
    std::fs::remove_file(clone.join(".claude/b.md")).unwrap();
    let tip = commit_pending(&fx.main, &clone, "one", "fix: real (Refs BUG-1)")
        .unwrap()
        .unwrap();
    assert_eq!(
        bug_2835_changed(&clone, &tip),
        "D\t.claude/b.md\nA\tfix.txt"
    );
}

/// c: without a tracked `.claude/` in HEAD the seat commits as before.
// trace:BUG-2835 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2835_untracked_scaffold_commits() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let clone = bug_2835_seat(&fx, "none", "c0ffee283503", &[], None);
    let tip = commit_pending(&fx.main, &clone, "none", "fix: real (Refs BUG-1)")
        .unwrap()
        .unwrap();
    assert_eq!(bug_2835_changed(&clone, &tip), "A\tfix.txt");
}

/// e: the same refusal for a missing `.aida` (its ignored seat marker still
/// there) and a missing `.codex` tracked as one symbolic link.
// trace:BUG-2835 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2835_missing_aida_and_codex_link_are_refused() {
    if !bwrap_live_or_skip() {
        return;
    }
    let fx = fixture();
    let files = [".aida/config.toml", ".aida/rules/one.md"];
    let clone = bug_2835_seat(&fx, "both", "c0ffee283504", &files, Some(".codex"));
    let base = git_ok(&clone, &["rev-parse", "HEAD"]);
    let index = git_ok(&clone, &["write-tree"]);
    std::fs::remove_file(clone.join(".aida/config.toml")).unwrap();
    std::fs::remove_dir_all(clone.join(".aida/rules")).unwrap();
    std::fs::remove_file(clone.join(".codex")).unwrap();
    let err = format!(
        "{:#}",
        commit_pending(&fx.main, &clone, "both", "fix: real (Refs BUG-1)").unwrap_err()
    );
    assert!(err.contains(".codex (1 tracked file)"), "{err}");
    assert!(err.contains(".aida (2 tracked files)"), "{err}");
    assert!(err.contains("checkout HEAD -- .codex .aida"), "{err}");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), base);
    assert_eq!(git_ok(&clone, &["write-tree"]), index, "the index moved");
}

/// f: the merge-repair path refuses before its compile check; the merge
/// stays pending and HEAD does not move.
// trace:BUG-2835 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2835_merge_repair_refuses_a_missing_claude_dir() {
    if !bwrap_live_or_skip() {
        return;
    }
    let _mail = crate::test_aida_exe::set("/bin/true".into());
    let fx = fixture();
    let clone = leased_clone(&fx, "scaffold-repair", "c0ffee283505");
    git_ok(&fx.main, &["branch", "feat"]);
    git_ok(&fx.main, &["push", "-q", "origin", "feat"]);
    std::fs::create_dir_all(clone.join(".claude")).unwrap();
    for name in ["a.md", "b.md", "c.md"] {
        std::fs::write(clone.join(".claude").join(name), "scaffold\n").unwrap();
    }
    std::fs::write(clone.join("README.md"), "rework\n").unwrap();
    let message = "fix: repair (Refs BUG-1)";
    let head = commit_pending(&fx.main, &clone, "feat", message)
        .unwrap()
        .unwrap();
    publish_rework_merge(&fx.main, &clone, "feat", &head).unwrap();
    std::fs::write(fx.main.join("README.md"), "main moved\n").unwrap();
    git_ok(&fx.main, &["commit", "-qam", "main moved"]);
    git_ok(&fx.main, &["push", "-q", "origin", "main"]);
    prepare_leased_rework_merge(&fx.main, &clone, "feat", false, 2835, "test-lane").unwrap();
    let base = git_ok(&clone, &["rev-parse", "MERGE_HEAD"]);
    std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
    std::fs::remove_dir_all(clone.join(".claude")).unwrap();

    let err = commit_pending_with(&fx.main, &clone, "feat", message, &|_, _, _, _| {
        panic!("compiled a repair that deletes .claude")
    })
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains(".claude (3 tracked files)"), "{err}");
    assert!(err.contains("Nothing was committed"), "{err}");
    assert!(err.contains("pending repair merge retained"), "{err}");
    assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_ok(&clone, &["rev-parse", "MERGE_HEAD"]), base);
}

/// A failed read refuses; the count comes from HEAD and the index alone.
// trace:BUG-2835 | ai:claude
#[test]
fn bug_2835_scaffold_check_refuses_on_a_failed_read() {
    let seat = Path::new("/seat");
    let err = refuse_missing_scaffold(seat, &|_| anyhow::bail!("sandbox down")).unwrap_err();
    assert!(format!("{err:#}").contains("sandbox down"), "{err:#}");
    let head_only = |args: &[&std::ffi::OsStr]| -> anyhow::Result<String> {
        let claude_in_head =
            args[0] == "ls-tree" && args.last().and_then(|a| a.to_str()) == Some(".claude");
        Ok(if claude_in_head { "a\0b\0" } else { "" }.to_string())
    };
    let err = format!(
        "{:#}",
        refuse_missing_scaffold(seat, &head_only).unwrap_err()
    );
    assert!(err.contains(".claude (2 tracked files)"), "{err}");
    assert!(refuse_missing_scaffold(seat, &|_| Ok("x\0".into())).is_ok());
}

// trace:BUG-3151 | ai:codex
#[test]
fn bug_3151_publication() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(!log.contains("no repair text posted"), "{log}");
        return;
    }
    bug_3151_cases(&[
        "text",
        "retry",
        "other",
        "middle",
        "thread",
        "note",
        "merge",
        "large",
        "review",
        "orders",
        "many orders",
        "long order",
    ]);
}

#[test]
fn bug_3151_empty() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let log = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            log.lines()
                .filter(|s| *s == "no repair text posted: the lane gave none")
                .count(),
            12,
            "{log}"
        );
        return;
    }
    bug_3151_cases(&[
        "merge only",
        "",
        "Refs: X",
        "(Refs X)",
        "Signed-off-by:Jane <j@example.org>",
        "note only",
    ]);
}

#[test]
fn bug_3151_warnings() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let log = String::from_utf8_lossy(&out.stderr);
        let warnings: Vec<_> = log
            .lines()
            .filter(|s| s.starts_with("warning: no repair text posted:"))
            .collect();
        assert_eq!(warnings.len(), 8, "{log}");
        for reason in [
            "listing failed",
            "post failed",
            "stale head",
            "branch `wrong`",
        ] {
            assert_eq!(
                warnings.iter().filter(|s| s.contains(reason)).count(),
                2,
                "{log}"
            );
        }
        assert_eq!(log.matches("The comments could not be read:").count(), 2);
        return;
    }
    bug_3151_cases(&["listing", "post", "stale", "wrong"]);
}

// A fork: the note goes to origin's project and host, and only that is asked.
// trace:BUG-3151 | ai:claude
#[test]
fn bug_3151_one_project() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(!log.contains("no repair text posted"), "{log}");
        return;
    }
    bug_3151_cases(&["project", "mixed"]);
}

// GitLab runs a line that begins with `/` with the account that posts it.
// trace:BUG-3151 | ai:claude
const ORDERS: &str = "/approve\na/b and /merge\n  /close\n\t/label x\r\n/merge\ry\r /unlabel\n```\n/shrug\n```\nend\n/close";
const HARMLESS: &str = "\\/approve\na/b and /merge\n  \\/close\n\t\\/label x\n\\/merge\ry\r \\/unlabel\n```\n\\/shrug\n```\nend\n\\/close";

fn bug_3151_cases(cases: &[&str]) {
    use crate::forge::{fake::RecordingForge, ChangeLookup, ChangeRef};
    use crate::ship_from_seat::{run_from, Deps, HOST_RECONCILE_SUBJECT};
    use std::fs;
    let mut hosts = vec![("github.com", "gh"), ("gitlab.com", "glab")];
    if cases.contains(&"project") {
        hosts.push(("gitlab.example.org", "glab"));
    }
    for (provider, cli) in hosts {
        let fx = fixture();
        let root = &fx.root;
        let _path = crate::test_env::EnvVarGuard::prepend_path(root);
        let url = format!("https://{provider}/a/b.git");
        fs::write(root.join("host"), provider).unwrap();
        crate::test_exec::write_executable(
            &root.join(cli),
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
[ "$1" = --version ] && exit 0
mode=$(cat mode)
case "$*" in *--include*) printf 'HTTP/1.1 200 OK\r\n\r\n';; esac
# Left alone, glab takes the upstream: it has a number 77 of this branch too.
case "$0 $* " in
  *"glab api -X GET user "*) ;;
  *"glab api "*" projects/a%2Fb/merge_requests"*" --hostname $(cat host) "*) ;;
  *"glab api -X GET "*"/merge_requests "*)
    echo "$*" >> wrong; echo '[{"iid":77,"source_branch":"fresh"}]'; exit;;
  *"glab "*) echo "$*" >> wrong; echo "no project: $*" >&2; exit 1;;
esac
case "$*" in
  "api user "*|"api -X GET user "*) echo '{"login":"host","username":"host"}';;
  *"page=2"|*"&page=2 "*|*"/reviews?"*) echo '[]';;
  *"/comments?"*|*"/notes?"*)
    if [ "$mode" = listing ]; then echo 'listing failed' >&2; exit 1; fi
    echo 'human edit' > body
    case "$*" in
      *"pulls/"*) if [ "$mode" != thread ]; then echo '[]'; exit; fi;;
      *"issues/"*) if [ "$mode" = thread ]; then echo '[]'; exit; fi;;
    esac
    cat comments;;
  *"/merge_requests "*) echo '[{"iid":77,"source_branch":"fresh"}]';;
  "pr view "*|"api -X GET "*)
    head=$(cat head)
    branch=fresh
    echo read >> reads
    if [ "$mode" = stale ] || { [ "$mode" = text ] && [ "$(wc -l < reads)" = 1 ]; }; then
      head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    fi
    if [ "$mode" = wrong ]; then branch=wrong; fi
    jq -n --arg head "$head" --arg branch "$branch" '{headRefOid:$head,sha:$head,headRefName:$branch,source_branch:$branch,isCrossRepository:false,source_project_id:1,target_project_id:1}' ;;
  "pr edit "*|"api -X PUT "*) echo overwritten > body;;
  "pr comment "*|"api -X POST "*"/merge_requests/77/notes "*)
    echo comment >> order
    if [ "$mode" = post ]; then echo 'post failed' >&2; exit 1; fi
    if [ "$1" = pr ]; then cat > posted; else jq -j .body > posted; fi
    jq -n --rawfile body posted '[{id:5,body:$body,user:{login:"host"},author:{username:"host"}}]' > comments;;
  *) echo "unexpected $*" >&2; exit 1;;
esac
"#,
        );
        let kind = if cli == "gh" {
            crate::forge::ForgeKind::GitHub
        } else {
            crate::forge::ForgeKind::GitLab
        };
        assert_eq!(crate::resolve_forge_cli(kind), Some(root.join(cli)));
        let lease = "c0ffee315100";
        let (clone, initial) =
            seat_with_commit(&fx, "publish", lease, "fresh", "work (Refs BUG-1)");
        let initial = if cases.contains(&"orders") {
            let message = format!("work (Refs BUG-1)\n\n{ORDERS}");
            let args = [
                "commit",
                "--amend",
                "-q",
                "--cleanup=verbatim",
                "-m",
                &message,
            ];
            git_ok(&clone, &args);
            git_ok(&clone, &["rev-parse", "HEAD"])
        } else {
            initial
        };
        let forge = RecordingForge {
            opens_as: Some(77),
            metadata_branch: "fresh".into(),
            open_for_branch: ChangeLookup::Found(ChangeRef {
                id: 77,
                url: String::new(),
                branch: "fresh".into(),
                base: "main".into(),
                title: None,
            }),
            ..RecordingForge::new()
        };
        let write = |file: &str, data: &str| fs::write(root.join(file), data).unwrap();
        let read = |file: &str| fs::read_to_string(root.join(file)).unwrap();
        let deps = Deps {
            bundle: &test_bundle,
            commit: &no_commit,
            forge: &|main| {
                assert_eq!(git_ok(&fx.origin, &["rev-parse", "fresh"]), read("head"));
                write("order", "push\n");
                git_ok(main, &["remote", "set-url", "origin", &url]);
                Box::new(forge.clone())
            },
            after_open: &|main, _| {
                write("order", &format!("{}after\n", read("order")));
                git_ok(
                    main,
                    &["remote", "set-url", "origin", fx.origin.to_str().unwrap()],
                );
            },
        };
        let publish = || run_from(&fx.main, opts(&clone, false, false), &deps).unwrap();
        write("head", &initial);
        for draft in [false, true] {
            if draft {
                let dir = crate::lane_job::results_dir(&fx.main, "host-commits");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(&initial), "").unwrap();
            }
            forge
                .branch_lookups
                .lock()
                .unwrap()
                .push_back(ChangeLookup::NoChange);
            publish();
            let opened = forge.opened.lock().unwrap().pop().unwrap();
            assert_eq!(opened.draft, draft);
            let footer = "Later rounds: see the comments headed 'Repair round'.";
            assert!(opened.body.ends_with(footer));
            assert_eq!(opened.body.matches(footer).count(), 1);
            if cases.contains(&"orders") {
                assert!(opened.body.contains(HARMLESS), "{}", opened.body);
            }
            assert_eq!(
                opened
                    .body
                    .contains("The lane did not say that the work is finished."),
                draft
            );
        }
        for &mode in cases {
            let large = "x".repeat(70000);
            let note = "Host committed pending work after the last targeted test failed: test.";
            let text = match mode {
                "text" => "new\nRepair round, commit 0123456789ab\n\nRefs: X",
                "note" => &format!("{note}\n\nlane"),
                "note only" => note,
                "large" => &format!("first\n{large}"),
                "orders" => ORDERS,
                "mixed" => "text\n\nSigned-off-by: Jane <j@example.org>\nFollow-up work remains.\nCo-Authored-By:X <x@example.org>\n folded\nfolded",
                "many orders" => &"/approve\n".repeat(8000),
                "long order" => &format!("first\n/approve {large}"),
                _ => mode,
            };
            if mode != "merge only" {
                git_ok(
                    &clone,
                    &[
                        "commit",
                        "--allow-empty",
                        "--cleanup=verbatim",
                        "-qm",
                        &format!("work (Refs BUG-1)\n\n{text}"),
                    ],
                );
            }
            if mode.starts_with("merge") {
                let base = if mode == "merge" { "HEAD^" } else { "HEAD" };
                git_ok(&clone, &["checkout", "-qb", "other", base]);
                git_ok(
                    &clone,
                    &["commit", "--allow-empty", "-qm", "other (Refs BUG-1)"],
                );
                git_ok(&clone, &["checkout", "-q", "fresh"]);
                let host = format!("{HOST_RECONCILE_SUBJECT} (Refs BUG-1)");
                git_ok(&clone, &["merge", "-q", "--no-ff", "-m", &host, "other"]);
            }
            let head = git_ok(&clone, &["rev-parse", "HEAD"]);
            if mode.starts_with("note") {
                let dir = crate::lane_job::results_dir(&fx.main, lease);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("host-pending-commit"), &head).unwrap();
            }
            let heading = format!("Repair round, commit {}", &head[..12]);
            let comment = |id, author: &str, body: &str| {
                serde_json::json!({
                    "id":id, "body":body, "author":{"username":author}, "user":{"login":author},
                    "type": if mode == "thread" {"DiffNote"} else {"Note"}
                })
            };
            let comments = match mode {
                "other" => vec![comment(1, "other", &heading)],
                "middle" => vec![comment(2, "host", &format!("hello\n{heading}"))],
                "thread" => vec![comment(3, "host", &heading)],
                _ => vec![],
            };
            write("comments", &serde_json::to_string(&comments).unwrap());
            write("mode", mode);
            write("head", &head);
            write("reads", "");
            write("body", "original");
            write("posted", "");
            write("wrong", "");
            publish();
            assert_eq!(read("wrong"), "", "{provider} {mode}");
            if mode.starts_with("note") {
                assert_eq!(
                    forge.commented.lock().unwrap().pop(),
                    Some((77, format!("Published commit `{head}`. {note}")))
                );
            }
            if mode == "listing" || mode == "review" {
                let newest = "Repair round, commit 123456789abc\n\nnewest (BUG-900)\nSlice-Scope: BUG-1 AC2 deferred";
                let rows = [
                    comment(1, "host", "Repair round, commit aaaaaaaaaaaa\n\noldest"),
                    comment(2, "host", "Repair round, commit bbbbbbbbbbbb\n\nsecond"),
                    comment(3, "host", newest),
                    comment(4, "someone", &heading),
                ];
                write("comments", &serde_json::to_string(&rows).unwrap());
                git_ok(&fx.main, &["remote", "set-url", "origin", &url]);
                let (coverage, body, prompt) = crate::review_prompt::review_inputs(
                    &fx.main,
                    77,
                    &[],
                    Ok(("work (Refs BUG-1)".into(), "original".into())),
                );
                assert!(coverage.delivered.is_empty());
                assert!(coverage.referenced.is_empty());
                assert_eq!(coverage.slice_refs, ["BUG-1"]);
                assert_eq!(body.unwrap(), "original");
                if mode == "listing" {
                    assert!(
                        prompt.contains("The comments could not be read:")
                            && prompt.contains("listing failed"),
                        "{prompt}"
                    );
                } else {
                    assert!(prompt.contains("Text of the latest repair round, written by the lane. A claim, not a proof."));
                    assert!(
                        prompt.contains("123456789abc (older commit")
                            && prompt.contains("newest (BUG-900)"),
                        "{prompt}"
                    );
                    assert!(!prompt.contains("oldest") && !prompt.contains("second"));
                }
                git_ok(
                    &fx.main,
                    &["remote", "set-url", "origin", fx.origin.to_str().unwrap()],
                );
            }
            if mode == "stale" {
                assert_eq!(read("reads").lines().count(), 3);
            }
            let expected = match mode {
                "text" => "new\n Repair round, commit 0123456789ab",
                "note" => "lane",
                "large" | "long order" => "first\n(cut here: the rest is in the commit message)",
                "orders" => HARMLESS,
                "mixed" => "text\n\nFollow-up work remains.\nfolded",
                "many orders" => {
                    let sent = read("posted");
                    assert!((65000..=65536).contains(&sent.len()), "{}", sent.len());
                    let mut lines: Vec<_> = sent.lines().skip(2).collect();
                    assert_eq!(
                        lines.pop(),
                        Some("(cut here: the rest is in the commit message)")
                    );
                    assert!(lines.iter().all(|line| *line == "\\/approve"));
                    continue;
                }
                "retry" | "other" | "middle" | "thread" | "merge" | "review" | "project" => mode,
                _ => {
                    assert_eq!(read("posted"), "", "{provider} {mode}");
                    let order = if mode == "post" {
                        "push\ncomment\nafter\n"
                    } else {
                        "push\nafter\n"
                    };
                    assert_eq!(read("order"), order);
                    continue;
                }
            };
            assert_eq!(read("order"), "push\ncomment\nafter\n", "{provider} {mode}");
            assert_eq!(read("posted"), format!("{heading}\n\n{expected}"));
            assert_eq!(read("body"), "human edit\n");
            if mode == "retry" {
                publish();
                assert_eq!(read("order"), "push\nafter\n");
            }
        }
    }
}
