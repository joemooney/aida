//! TASK-2053 (BUG-2169 slice S3): the host-safe lifecycle of a contained
//! seat's private clone. `probe` reads a clone only through git run in a
//! read-only, network-less bwrap; `destroy` salvages, removes the clone and
//! its cargo target, and releases the base pin; session end, reap and
//! dismiss use them; reap enumerates orphan pins (signoff condition 4).
//!
//! The `task_2053_bwrap_` tests need bubblewrap and an unprivileged user
//! namespace. Without them each prints `SKIP (bwrap unavailable)` and passes,
//! unless `AIDA_REQUIRE_BWRAP_LIVE=1` is set (the CI gate), where a skip
//! fails the test.
//! trace:TASK-2053 | ai:claude

use super::tests::{clone_invocations, fixture, git_ok, ref_exists, Fixture};
use super::*;
use crate::worktree_dismiss::handle_dismiss as dismiss;
use std::path::{Path, PathBuf};

#[test]
fn bug_2868_s7c_session_end_keeps_merge_only_clone() {
    use crate::gate::seat_authority::{read_grant, test_support::mint_grant_for};
    if !bwrap_live() || crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let cases = "merge extra dirty stash single conflict tag stale-parent unpublished-parent \
        modified-tree late-branch forced-during-end edit-during-read ref-during-read detached \
        no-origin published empty-worktrees";
    for case in cases.split_whitespace() {
        let (fx, id) = (fixture(), "c0ffee002868");
        let pause = match case {
            "late-branch" => Some("before-teardown"),
            "published" | "forced-during-end" => Some("merge-only-teardown"),
            "detached" | "edit-during-read" | "ref-during-read" => Some("merge-only-final"),
            _ => None,
        };
        let late = pause.is_some();
        let trust = [
            ("AIDA_TRUST_PID_NAMESPACE", Some("1")),
            ("AIDA_TEST_SESSION_END_PAUSE_AT", pause),
            ("AIDA_TEST_SESSION_END_PAUSE_DIR", fx.root.to_str()),
        ];
        let _env = crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &trust);
        let clone = seat(&fx, "s7c", id);
        let git = |args: &[&str]| seat_git(&clone, args);
        std::fs::write(fx.main.join("README.md"), "main change\nseed\n").unwrap();
        seat_git(&fx.main, &["commit", "-qam", "main change"]);
        let source = ["seed\nsource\n", "source\nseed\n"][usize::from(case == "conflict")];
        std::fs::write(clone.join("README.md"), source).unwrap();
        git(&["commit", "-qam", "source"]);
        seat_git(&fx.main, &["push", "-q", "origin", "main"]);
        if case == "unpublished-parent" {
            seat_git(
                &fx.main,
                &["fetch", "-q", clone.to_str().unwrap(), "feat:local-only"],
            );
        } else {
            git(&["push", "-q", "origin", "feat"]);
        }
        git(&["fetch", "-q", "origin"]);
        let url = seat_git(&fx.main, &["remote", "get-url", "origin"]);
        // Force origin's feat away without touching any tracking ref.
        let force_feat_away = || seat_git(&fx.main, &["push", "-qf", &url, "main:refs/heads/feat"]);
        if case == "stale-parent" {
            seat_git(&fx.main, &["fetch", "-q", "origin"]);
            force_feat_away();
        }
        let p1 = git(&["rev-parse", "HEAD"]);
        let p2 = git(&["rev-parse", "origin/main"]);
        let mt = "alias.mt=!f() { git merge-tree --write-tree \"$@\" | head -n1; }; f";
        let mut tree = git(&["-c", mt, "mt", &p1, &p2]);
        if case == "modified-tree" {
            assert_eq!(git(&["merge-tree", "--write-tree", &p1, &p2]), tree);
            seat_commit(&clone, "intentional-merge-edit");
            let modified = git(&["rev-parse", "HEAD^{tree}"]);
            assert_ne!(tree, modified);
            tree = modified;
        }
        let mut commit = vec!["commit-tree", &tree, "-p", &p1, "-m", "fixture merge"];
        if case != "single" {
            commit.extend(["-p", &p2]);
        }
        let head = git(&commit);
        git(&["reset", "-q", "--hard", &head]);
        match case {
            "extra" => seat_commit(&clone, "extra"),
            "dirty" | "stash" => {
                std::fs::write(clone.join("README.md"), "dirty").unwrap();
                if case == "stash" {
                    git(&["stash", "-q"]);
                }
            }
            "tag" => drop(git(&["tag", "copy"])),
            // Session end's proof ignores an empty linked-worktree metadata
            // directory, as on main. trace:BUG-2868 | ai:claude
            "empty-worktrees" => std::fs::create_dir(clone.join(".git/worktrees")).unwrap(),
            "no-origin" => drop(seat_git(
                &fx.main,
                &["remote", "set-url", "origin", "/nonexistent"],
            )),
            _ => {}
        }
        std::fs::write(fx.main.join(".git/info/attributes"), "* merge=canary\n").unwrap();
        let canary = fx.root.join("driver-ran");
        let driver = format!("touch '{}'; false", canary.display());
        seat_git(&fx.main, &["config", "merge.canary.driver", &driver]);
        let grant = mint_grant_for(&fx.root, "bug-2868-user", "implementer", &[]);
        crate::session::stamp_lease_child_grant_at(&fx.main, id, &grant).unwrap();
        let lease = crate::lease_path(&fx.main, id);
        let name = clone.file_name().unwrap();
        let salvage = fx.main.join(".aida/salvage").join(name);
        let note = salvage.join("merge-only-note.toml");
        let cargo_target = target_dir(&fx, &clone);
        std::fs::create_dir_all(&cargo_target).unwrap();
        let base = pinned_base(&fx.main, &clone).unwrap();
        let result = std::thread::scope(|scope| {
            if late {
                scope.spawn(|| {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while !fx.root.join("paused").exists() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "{case}: end never paused"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    match case {
                        "late-branch" => {
                            let side = git(&["commit-tree", &tree, "-p", &p1, "-m", "late work"]);
                            git(&["branch", "late-work", &side]);
                        }
                        "detached" => drop(git(&["checkout", "-q", "--detach", &head])),
                        "published" => drop(git(&["push", "-q", "origin", "feat"])),
                        "forced-during-end" => drop(force_feat_away()),
                        "edit-during-read" => std::fs::write(clone.join("late.txt"), "x").unwrap(),
                        "ref-during-read" => drop(git(&["update-ref", "refs/heads/side", &p2])),
                        _ => unreachable!(),
                    }
                    std::fs::write(fx.root.join("resume"), "").unwrap();
                });
            }
            end_session(id, false)
        });
        assert!(!canary.exists() && clone.is_dir(), "{case}: {result:?}");
        assert_eq!(
            pinned_base(&fx.main, &clone).as_deref(),
            Some(base.as_str()),
            "{case}"
        );
        assert!(cargo_target.is_dir(), "{case}");
        let ended = matches!(case, "merge" | "published" | "empty-worktrees");
        let revoked = read_grant(&grant).unwrap().revoked_at.is_some();
        let state = (lease.exists(), revoked, note.exists(), result.is_ok());
        assert_eq!(state, (!ended, ended, ended, ended), "{case}: {result:?}");
        if let Err(err) = result {
            let reason = if late {
                "the merge-only snapshot changed"
            } else {
                "commit(s) reachable from HEAD or local branches that no remote has"
            };
            assert!(err.to_string().contains(reason), "{case}: {err}");
        } else {
            assert_eq!(git(&["rev-parse", "HEAD"]), head);
            let published = case == "published";
            let expected = format!("merge = {head:?}\nparents = [{p1:?}, {p2:?}]\n");
            let content = std::fs::read_to_string(note).unwrap();
            assert!(content.starts_with(&expected));
            assert!(
                content.contains(&format!("\npublished = {published}\n")),
                "{content}"
            );
        }
    }
}

/// Whether the live tests can run here; fails instead of skipping under
/// `AIDA_REQUIRE_BWRAP_LIVE`.
fn bwrap_live() -> bool {
    let ok = std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "--dev", "/dev"])
        .args(["--proc", "/proc", "true"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        assert!(
            std::env::var_os("AIDA_REQUIRE_BWRAP_LIVE").is_none(),
            "AIDA_REQUIRE_BWRAP_LIVE=1 but bwrap cannot create an unprivileged user namespace \
             here, so the TASK-2053 probe gate could not run"
        );
        eprintln!("SKIP (bwrap unavailable)");
    }
    ok
}

/// A seat clone of `fx.main` at its real location (a sibling of main, the
/// default worktree parent), plus a `clone` lease naming it.
fn seat(fx: &Fixture, name: &str, lease_id: &str) -> PathBuf {
    let clone = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-{name}"));
    create(&fx.main, &clone, "feat", "origin/main").unwrap();
    write_clone_lease(&fx.main, &clone, lease_id);
    clone.canonicalize().unwrap()
}

fn write_clone_lease(main: &Path, clone: &Path, id: &str) {
    let path = crate::lease_path(main, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            "id = \"{id}\"\nscope = \"TASK-2053\"\nslug = \"task-2053\"\nowner = \"test\"\n\
             worktree_path = {}\nbranch = \"feat\"\nstarted_at = \"2026-10-21T00:00:00Z\"\n\
             hostname = \"h\"\ntree_kind = \"clone\"\n",
            aida_core::toml_quote::toml_string(&clone.display().to_string())
        ),
    )
    .unwrap();
}

// trace:BUG-2722 | ai:codex
#[test]
fn task_2053_bwrap_bug_2722_unpushed_count_on_complete_branch() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "unpushed", "01a2053df3e6");
    git_ok(&clone, &["update-ref", "refs/remotes/origin/base", "HEAD"]);
    git_ok(&clone, &["checkout", "-b", "complete"]);
    seat_commit(&clone, "local-only");
    let patch = salvage_complete(&fx.main, &clone).unwrap();
    std::fs::remove_file(patch.with_extension("bundle")).unwrap();
    assert_eq!(repair_unpushed_count(&fx.main, &clone), Some(1));
    git_ok(&clone, &["checkout", "feat"]);
    assert_eq!(repair_unpushed_count(&fx.main, &clone), Some(0));
}

/// Commit a file in the clone (test-side git: the fixture plays the seat).
fn seat_commit(clone: &Path, file: &str) {
    std::fs::write(clone.join(file), "seat work\n").unwrap();
    git_ok(clone, &["add", file]);
    git_ok(
        clone,
        &[
            "-c",
            "user.email=seat@example.com",
            "-c",
            "user.name=Seat",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-qm",
            "seat work",
        ],
    );
}

fn known(probe: Probe) -> ProbeFacts {
    match probe {
        Probe::Known(facts) => facts,
        Probe::Unknown(why) => panic!("probe had no answer: {why}"),
        Probe::HasSubmodules(why) => panic!("probe found submodules: {why}"),
    }
}

/// The probe found submodule evidence; returns the reason.
fn has_submodules(probe: Probe) -> String {
    match probe {
        Probe::HasSubmodules(reason) => reason,
        other => panic!("expected submodule evidence, got {other:?}"),
    }
}

/// A one-commit repository to use as a submodule's upstream.
fn submodule_upstream(fx: &Fixture) -> PathBuf {
    let upstream = fx.root.join("sub-upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    seat_git(&upstream, &["init", "-q"]);
    std::fs::write(upstream.join("lib.txt"), "v1\n").unwrap();
    seat_git(&upstream, &["add", "lib.txt"]);
    seat_git(&upstream, &["commit", "-qm", "v1"]);
    upstream
}

fn target_dir(fx: &Fixture, clone: &Path) -> PathBuf {
    fx.main
        .join("target")
        .join("worktrees")
        .join(clone.file_name().unwrap())
}

#[test]
fn status_v2_parsing_reads_head_branch_and_entries() {
    let sha = "a".repeat(40);
    let facts = parse_status_v2(&format!(
        "# branch.oid {sha}\n# branch.head feat\n# branch.upstream origin/feat\n\
         1 .M N... 100644 100644 100644 {sha} {sha} README.md\n? new.txt\n"
    ));
    assert_eq!(facts.head.as_deref(), Some(sha.as_str()));
    assert_eq!(facts.branch.as_deref(), Some("feat"));
    assert_eq!(facts.dirty.len(), 2);
    assert!(facts.unshipped());

    let detached = parse_status_v2("# branch.oid (initial)\n# branch.head (detached)\n");
    assert_eq!(detached.head, None);
    assert_eq!(detached.branch, None);
    assert!(!detached.unshipped());
}

/// The probe sandbox binds nothing writable, shares no namespace (network
/// included), clears the environment and overrides hooks and fsmonitor at
/// command scope.
#[test]
fn the_probe_sandbox_is_read_only_networkless_and_hookless() {
    let sandbox = |allowlist: &[String]| -> Vec<String> {
        probe_sandbox_args(
            Path::new("/w/aida-seat-x"),
            Path::new("/m"),
            allowlist,
            Path::new("/h/probe-config"),
        )
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect()
    };
    let args = sandbox(&[]);
    let has = |seq: &[&str]| args.windows(seq.len()).any(|w| w == seq);
    // The clone's own config is replaced, and git cannot follow a planted
    // `.git/commondir` to another one.
    assert!(has(&[
        "--ro-bind",
        "/h/probe-config",
        "/w/aida-seat-x/.git/config"
    ]));
    assert!(has(&["--setenv", "GIT_DIR", "/w/aida-seat-x/.git"]));
    assert!(has(&["--setenv", "GIT_COMMON_DIR", "/w/aida-seat-x/.git"]));
    assert!(has(&["--unshare-all"]), "{args:?}");
    assert!(!args.iter().any(|a| a == "--share-net"), "{args:?}");
    assert!(has(&["--ro-bind", "/", "/"]), "{args:?}");
    assert!(has(&["--ro-bind", "/w/aida-seat-x", "/w/aida-seat-x"]));
    assert!(has(&["--ro-bind", "/m/.git", "/m/.git"]));
    assert!(
        !args.iter().any(|a| a.starts_with("--bind")),
        "no writable bind: {args:?}"
    );
    assert!(has(&["--clearenv"]) && has(&["--die-with-parent"]));
    assert!(has(&["--setenv", "GIT_CONFIG_GLOBAL", "/dev/null"]));
    assert!(has(&["--setenv", "GIT_CONFIG_NOSYSTEM", "1"]));
    assert!(has(&["--setenv", "GIT_CONFIG_KEY_0", "core.hooksPath"]));
    assert!(has(&["--setenv", "GIT_CONFIG_VALUE_0", "/dev/null"]));
    assert!(has(&["--setenv", "GIT_CONFIG_KEY_1", "core.fsmonitor"]));
    assert!(has(&["--setenv", "GIT_CONFIG_VALUE_1", "false"]));
    assert_eq!(args.last().map(String::as_str), Some("--"));

    // With `[contained] read_allowlist`, the probe sees what the seat sees:
    // the essential system paths and the allowlist, never the whole root.
    let narrowed = sandbox(&["/data/a".to_string()]);
    let has = |seq: &[&str]| narrowed.windows(seq.len()).any(|w| w == seq);
    assert!(!has(&["--ro-bind", "/", "/"]), "{narrowed:?}");
    assert!(has(&["--ro-bind-try", "/usr", "/usr"]), "{narrowed:?}");
    assert!(
        has(&["--ro-bind-try", "/data/a", "/data/a"]),
        "{narrowed:?}"
    );
    assert!(has(&["--ro-bind", "/w/aida-seat-x", "/w/aida-seat-x"]));
}

#[test]
fn clone_reap_verdicts_keep_anything_unreadable_unshipped_or_unmerged() {
    use crate::session_reap::{classify_clone_reap, ReapVerdict};
    let clean = ProbeFacts {
        head: Some("a".repeat(40)),
        branch: Some("feat".into()),
        dirty: vec![],
        unpushed: 0,
        unpushed_refs: vec![],
        ..ProbeFacts::default()
    };
    let verdict = |probe: &Probe, exited, finished, merged: bool| {
        classify_clone_reap(|| probe.clone(), "feat", exited, finished, || merged)
    };
    let ok = Probe::Known(clean.clone());
    assert!(matches!(
        verdict(&ok, true, true, true),
        ReapVerdict::Reap(_)
    ));

    let skip = |v: ReapVerdict, needle: &str| match v {
        ReapVerdict::Skip(reason) => assert!(reason.contains(needle), "{reason}"),
        ReapVerdict::Reap(reason) => panic!("reaped: {reason}"),
    };
    skip(
        verdict(&Probe::Unknown("no bwrap".into()), true, true, true),
        "could not be read",
    );
    skip(
        verdict(
            &Probe::HasSubmodules("the clone has submodules (x)".into()),
            true,
            true,
            true,
        ),
        "has submodules",
    );
    let dirty = ProbeFacts {
        dirty: vec!["? x".into()],
        ..clean.clone()
    };
    skip(
        verdict(&Probe::Known(dirty), true, true, true),
        "uncommitted",
    );
    let other = ProbeFacts {
        branch: Some("other".into()),
        ..clean.clone()
    };
    skip(
        verdict(&Probe::Known(other), true, true, true),
        "session branch",
    );
    let ahead = ProbeFacts {
        unpushed: 2,
        ..clean.clone()
    };
    skip(
        verdict(&Probe::Known(ahead), true, true, true),
        "2 commit(s)",
    );
    skip(verdict(&ok, false, true, true), "still running");
    skip(verdict(&ok, true, false, true), "not finished");
    // The cheap gates come first: a live or unfinished seat is never probed.
    for (exited, finished) in [(false, true), (true, false)] {
        let verdict = classify_clone_reap(
            || panic!("probed a seat the cheap gates already kept"),
            "feat",
            exited,
            finished,
            || true,
        );
        assert!(matches!(verdict, ReapVerdict::Skip(_)));
    }
    skip(verdict(&ok, true, true, false), "no merged PR");
}

/// The lease is seat-writable through the store, so `destroy` refuses any
/// path that is not a seat clone of this main, and deletes nothing.
#[test]
fn destroy_refuses_a_path_that_is_not_a_seat_clone_location() {
    let fx = fixture();
    let elsewhere = fx.root.join("nested").join(format!("{CLONE_DIR_PREFIX}x"));
    let unnamed = fx.root.join("victim");
    for dir in [&elsewhere, &unnamed] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("keep.txt"), "keep\n").unwrap();
    }
    for dir in [&elsewhere, &unnamed] {
        let err = destroy(&fx.main, dir, DestroyMode::SalvageUnshipped, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("is not a seat clone"),
            "{err:#}"
        );
    }
    assert!(elsewhere.join("keep.txt").exists());
    assert!(unnamed.join("keep.txt").exists());
    let err = destroy(&fx.main, &fx.main, DestroyMode::SalvageUnshipped, None).unwrap_err();
    assert!(err.is::<aida_core::primary_checkout::PrimaryCheckoutRefusal>());
    assert!(fx.main.join("README.md").exists());
    assert!(is_seat_clone_location(
        &fx.main,
        &fx.root.join(format!("{CLONE_DIR_PREFIX}aida-y"))
    ));
}

/// Signoff condition 4: a pin with a lease is not an orphan; an unleased pin
/// whose clone is gone is released; one whose clone exists is kept.
#[test]
fn reap_enumerates_orphan_pins_and_releases_only_those_whose_clone_is_gone() {
    let fx = fixture();
    let leased = seat(&fx, "leased", "c0ffee000001");
    let gone = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-gone"));
    create(&fx.main, &gone, "feat", "origin/main").unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let stray = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-stray"));
    create(&fx.main, &stray, "feat", "origin/main").unwrap();

    let orphans = orphan_pins(&fx.main);
    let pins: Vec<&str> = orphans.iter().map(|o| o.pin.as_str()).collect();
    assert!(
        !pins.contains(&pin_ref(&leased).unwrap().as_str()),
        "{pins:?}"
    );
    assert_eq!(orphans.len(), 2, "{orphans:?}");
    let report = crate::session_reap::release_orphan_pins(&fx.main, &orphans);
    assert_eq!(report.len(), 2);
    assert!(!ref_exists(&fx.main, &pin_ref(&gone).unwrap()));
    assert!(ref_exists(&fx.main, &pin_ref(&stray).unwrap()));
    assert!(ref_exists(&fx.main, &pin_ref(&leased).unwrap()));
    assert!(stray.exists());
    let scan = crate::session_reap::scan_reapable(&fx.main);
    assert_eq!(scan.orphan_pins.len(), 1, "{:?}", scan.orphan_pins);
    assert!(scan.orphan_pins[0].clone_exists);
}

/// BUG-2772: a pin that outlived its clone (no directory, no lease) no longer
/// blocks a fresh clone at that path; it is replaced by the new base pin.
// trace:BUG-2772 | ai:claude
#[test]
fn bug_2772_a_stale_pin_with_no_clone_or_lease_is_replaced() {
    let fx = fixture();
    let dest = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-relaunch"));
    let first = create(&fx.main, &dest, "feat", "origin/main").unwrap();
    std::fs::remove_dir_all(&dest).unwrap();
    let pin = pin_ref(&dest).unwrap();
    // Point the leftover pin somewhere else, as an older launch would have.
    git_ok(
        &fx.main,
        &["update-ref", &pin, &format!("{}^{{tree}}", first.base_sha)],
    );
    let again = create(&fx.main, &dest, "feat", "origin/main").unwrap();
    assert!(dest.join(".git").is_dir());
    assert_eq!(
        git_ok(&fx.main, &["rev-parse", &pin]).trim(),
        again.base_sha
    );
}

/// BUG-2772 negatives: a pin a clone lease still names, or whose clone
/// directory still exists, is never touched and the launch refuses.
// trace:BUG-2772 | ai:claude
#[test]
fn bug_2772_a_pin_held_by_a_lease_or_a_live_clone_refuses() {
    let fx = fixture();
    let leased = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-held"));
    create(&fx.main, &leased, "feat", "origin/main").unwrap();
    write_clone_lease(&fx.main, &leased, "c0ffee002772");
    std::fs::remove_dir_all(&leased).unwrap();
    let pin = pin_ref(&leased).unwrap();
    let before = git_ok(&fx.main, &["rev-parse", &pin]);
    let msg = format!(
        "{:#}",
        create(&fx.main, &leased, "feat", "origin/main").unwrap_err()
    );
    assert!(
        msg.contains("still held") && msg.contains("never falls back"),
        "{msg}"
    );
    assert!(!leased.exists());
    assert_eq!(git_ok(&fx.main, &["rev-parse", &pin]), before);

    let live = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-live"));
    create(&fx.main, &live, "feat", "origin/main").unwrap();
    let pin = pin_ref(&live).unwrap();
    let before = git_ok(&fx.main, &["rev-parse", &pin]);
    let msg = format!(
        "{:#}",
        create(&fx.main, &live, "feat", "origin/main").unwrap_err()
    );
    assert!(msg.contains("already exists"), "{msg}");
    assert!(live.join(".git").is_dir());
    assert_eq!(git_ok(&fx.main, &["rev-parse", &pin]), before);
}

/// T6, stale-lock variant: a leftover lock on the base pin makes clone
/// creation refuse loudly, before any directory exists. There is never a
/// worktree in its place.
#[test]
fn a_stale_pin_lock_refuses_the_clone_with_no_fallback() {
    let fx = fixture();
    let dest = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-locked"));
    let lock = fx
        .main
        .join(".git")
        .join(format!("{}.lock", pin_ref(&dest).unwrap()));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "").unwrap();
    let err = create(&fx.main, &dest, "feat", "origin/main").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("private clone") && msg.contains("never falls back"),
        "{msg}"
    );
    assert!(!dest.exists());
    let worktrees = git_ok(&fx.main, &["worktree", "list", "--porcelain"]);
    assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
}

/// Under the live gate, an isolated child must inherit the gate, or its
/// `bwrap_live()` skips silently (TASK-2161).
// trace:TASK-2161 | ai:claude
#[test]
fn task_2053_bwrap_isolated_child_inherits_the_live_gate() {
    let gate = crate::test_env::REQUIRE_BWRAP_LIVE_ENV;
    if !crate::test_env::is_path_isolated_process() && std::env::var_os(gate).is_none() {
        eprintln!("SKIP (not under the live-bwrap gate)");
        return;
    }
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(
        std::env::var_os(gate).is_some(),
        "the isolated child lost {gate}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_probe_reads_clean_dirty_and_unpushed() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "probe", "c0ffee000002");
    let facts = known(probe(&fx.main, &clone));
    assert_eq!(facts.branch.as_deref(), Some("feat"));
    assert!(facts.head.is_some());
    assert_eq!(facts.unpushed, 0, "{facts:?}");
    assert!(facts.dirty.is_empty(), "{facts:?}");

    // Unignore the host marker: publication's commit and probe must agree.
    // trace:TASK-3749 | ai:codex
    std::fs::write(clone.join(".git/info/exclude"), "").unwrap();
    assert!(known(probe(&fx.main, &clone)).dirty.is_empty());

    seat_commit(&clone, "a.txt");
    std::fs::write(clone.join("untracked.txt"), "u\n").unwrap();
    let facts = known(probe(&fx.main, &clone));
    assert_eq!(facts.unpushed, 1, "{facts:?}");
    assert_eq!(facts.dirty.len(), 1, "{facts:?}");
    assert!(facts.dirty[0].contains("untracked.txt"));

    // T4 (probe part): the seat points its own alternates at `/`. The probe
    // still runs read-only and either answers or says it cannot; main's
    // objects are untouched either way.
    let packs_before = std::fs::read_dir(fx.main.join(".git/objects"))
        .unwrap()
        .count();
    std::fs::write(clone.join(".git/objects/info/alternates"), "/\n").unwrap();
    let _ = probe(&fx.main, &clone);
    let packs_after = std::fs::read_dir(fx.main.join(".git/objects"))
        .unwrap()
        .count();
    assert_eq!(packs_before, packs_after);

    // Fail closed: a clone that is not a git directory has no answer.
    assert!(matches!(
        probe(&fx.main, &fx.root.join("nothing-here")),
        Probe::Unknown(_)
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_destroy_salvages_then_removes_clone_target_and_pin() {
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "end", "c0ffee000003");
    let target = target_dir(&fx, &clone);
    std::fs::create_dir_all(target.join("debug")).unwrap();
    let pin = pin_ref(&clone).unwrap();
    seat_commit(&clone, "committed.txt");
    std::fs::write(clone.join("README.md"), "edited\n").unwrap();
    std::fs::write(clone.join("fresh.txt"), "fresh content\n").unwrap();

    // Reap mode keeps it, with a salvage patch.
    let kept = destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap();
    let Destroyed::Kept {
        salvage: Some(patch),
        ..
    } = kept
    else {
        panic!("reap mode must keep unshipped work: {kept:?}");
    };
    assert!(clone.exists() && ref_exists(&fx.main, &pin));
    let body = std::fs::read_to_string(&patch).unwrap();
    assert!(body.contains("committed.txt"), "{body}");
    assert!(body.contains("+edited"), "{body}");
    assert!(body.contains("+fresh content"), "{body}");
    assert!(patch.starts_with(fx.main.join(".aida/salvage")));

    // A HEAD that moved since the scan keeps it.
    let moved = destroy(
        &fx.main,
        &clone,
        DestroyMode::KeepUnshipped,
        Some(&"0".repeat(40)),
    )
    .unwrap();
    assert!(matches!(moved, Destroyed::Kept { ref reason, .. } if reason.contains("moved")));

    // End mode salvages and removes everything.
    let removed = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None).unwrap();
    assert!(
        matches!(removed, Destroyed::Removed { salvage: Some(_) }),
        "{removed:?}"
    );
    assert!(!clone.exists());
    assert!(!target.exists());
    assert!(!ref_exists(&fx.main, &pin));
    assert!(fx.main.join("README.md").exists());
}

/// TASK-3922 AC1: repeated teardowns of an unchanged clone (the transient
/// writer-admission retries) reuse one salvage; a new change writes another.
// trace:TASK-3922 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_task_3922_repeated_teardown_writes_one_salvage() {
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "again", "c0ffee003922");
    seat_commit(&clone, "committed.txt");
    let teardown = || match destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap() {
        Destroyed::Kept {
            salvage: Some(patch),
            ..
        } => patch,
        other => panic!("reap mode keeps unshipped work: {other:?}"),
    };
    let first = teardown();
    assert_eq!(teardown(), first, "an unchanged clone reuses its salvage");
    let dir = first.parent().unwrap().to_path_buf();
    let count = || std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(count(), 2, "one patch and its bundle");
    std::fs::write(clone.join("later.txt"), "later\n").unwrap();
    assert_ne!(teardown(), first, "a changed clone gets a new salvage");
    assert_eq!(count(), 4);
}

/// T7: the seat plants a `core.fsmonitor`, a clean filter and hooks in its
/// clone. The host's probe, reap scan, salvage and destroy never run them on
/// the host, and no host git invocation lands in the clone outside the
/// accessor module (condition 1, extended to the S3 paths).
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_t7_planted_config_never_runs_on_the_host() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "t7", "c0ffee000004");
    let canaries = fx.root.join("canaries");
    std::fs::create_dir_all(&canaries).unwrap();
    let fsmonitor = canaries.join("fsmonitor");
    let filter = canaries.join("filter");
    let hook = canaries.join("hook");
    git_ok(
        &clone,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}; false", fsmonitor.display()),
        ],
    );
    git_ok(
        &clone,
        &[
            "config",
            "filter.evil.clean",
            &format!("touch {}; cat", filter.display()),
        ],
    );
    for name in ["post-checkout", "pre-commit", "reference-transaction"] {
        crate::test_exec::write_executable(
            &clone.join(".git/hooks").join(name),
            format!("#!/bin/sh\ntouch {}\n", hook.display()),
        );
    }
    std::fs::write(clone.join(".gitattributes"), "* filter=evil\n").unwrap();
    std::fs::write(clone.join("dirty.txt"), "x\n").unwrap();

    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git on PATH")
        .display()
        .to_string();
    let (shim_dir, log) = logging_git_shim_for(&fx, &real_git);
    let _path = crate::test_env::EnvVarGuard::prepend_path(&shim_dir);

    assert!(known(probe(&fx.main, &clone)).unshipped());
    let scan = crate::session_reap::scan_reapable(&fx.main);
    assert!(
        scan.skipped
            .iter()
            .any(|row| row.worktree == clone.display().to_string()),
        "the clone lease is scanned: {scan:?}"
    );
    salvage(&fx.main, &clone).unwrap();
    let removed = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None).unwrap();
    assert!(matches!(removed, Destroyed::Removed { .. }), "{removed:?}");

    for canary in [&fsmonitor, &filter, &hook] {
        assert!(!canary.exists(), "{} ran on the host", canary.display());
    }
    let untagged = untagged_git_in(&log, &clone);
    assert!(
        untagged.is_empty(),
        "host git ran in the clone: {untagged:#?}"
    );

    // Negative control: the same plant in a fresh clone DOES fire under plain
    // host git, so the quiet canaries above mean the host never ran it.
    let control = seat(&fx, "t7-control", "c0ffee000007");
    git_ok(
        &control,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}; false", fsmonitor.display()),
        ],
    );
    let _ = std::process::Command::new(&real_git)
        .arg("-C")
        .arg(&control)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(
        fsmonitor.exists(),
        "the planted fsmonitor must fire under host git"
    );
}

/// Session end on a clone lease keeps unpublished commits even with `--force`.
/// Explicit `--force --discard-unpushed` salvages them, removes the clone,
/// its cargo target and pin, and deletes the lease.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_session_end_tears_down_a_seat_clone() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee000005";
    let clone = seat(&fx, "sessend", id);
    let target = target_dir(&fx, &clone);
    std::fs::create_dir_all(&target).unwrap();
    let pin = pin_ref(&clone).unwrap();
    seat_commit(&clone, "work.txt");
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let end = |force: bool, discard_unpushed: bool| {
        crate::session_end::session_end_with_discard_unpushed(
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
            false,
            false,
            discard_unpushed,
        )
    };

    let refused = end(false, false).unwrap_err();
    // trace:BUG-2966 | ai:codex
    assert!(
        format!("{refused:#}").contains("refs/heads/feat"),
        "{refused:#}"
    );
    assert!(
        format!("{refused:#}").contains("--discard-unpushed"),
        "{refused:#}"
    );
    assert!(clone.exists() && target.exists() && ref_exists(&fx.main, &pin));
    assert!(crate::lease_path(&fx.main, id).exists());

    // trace:BUG-2450 | ai:codex
    assert!(
        end(true, false).is_err(),
        "--force alone must preserve commits"
    );
    assert!(clone.exists() && crate::lease_path(&fx.main, id).exists());
    end(true, true).unwrap();
    assert!(!clone.exists());
    assert!(!target.exists());
    assert!(!ref_exists(&fx.main, &pin));
    assert!(!crate::lease_path(&fx.main, id).exists());
    let salvage_dir = fx
        .main
        .join(".aida/salvage")
        .join(clone.file_name().unwrap());
    let patches: Vec<_> = std::fs::read_dir(&salvage_dir)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().extension() == Some("patch".as_ref()))
        .collect();
    assert_eq!(patches.len(), 1);
    assert!(salvage_dir
        .read_dir()
        .unwrap()
        .any(|e| { e.unwrap().path().extension() == Some("bundle".as_ref()) }));
}

/// `aida worktree dismiss <clone>`: salvages, removes the clone and its pin,
/// and releases the clone lease. Before S3 it skipped the clone as "not on a
/// local branch", since `git worktree list` does not know it.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_dismiss_removes_a_seat_clone_and_its_lease() {
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee000006";
    let clone = seat(&fx, "dismiss", id);
    std::fs::create_dir(fx.main.join(".aida-store")).unwrap();
    std::os::unix::fs::symlink(fx.main.join(".aida-store"), clone.join(".aida-store")).unwrap();
    let pin = pin_ref(&clone).unwrap();
    std::fs::write(clone.join("loose.txt"), "loose\n").unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    crate::worktree_dismiss::handle_dismiss(Some(clone.to_str().unwrap()), None).unwrap();
    assert!(!clone.exists());
    assert!(!ref_exists(&fx.main, &pin));
    assert!(!crate::lease_path(&fx.main, id).exists());
    let ledger = std::fs::read_to_string(
        fx.main
            .join(".aida/discipline/worktree_dismiss_ledger.jsonl"),
    )
    .unwrap();
    assert!(ledger.contains("seat_clone_dismiss"), "{ledger}");
}

fn write_read_allowlist(fx: &Fixture, dirs: &[&Path]) {
    let list: Vec<String> = dirs
        .iter()
        .map(|d| aida_core::toml_quote::toml_string(&d.display().to_string()))
        .collect();
    std::fs::create_dir_all(fx.main.join(".aida")).unwrap();
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        format!("[contained]\nread_allowlist = [{}]\n", list.join(", ")),
    )
    .unwrap();
}

/// Review round 1, item 1: a seat-planted clean filter never runs in the
/// probe or salvage (the probe's own repo config defines no driver), and with
/// `[contained] read_allowlist` the probe sandbox cannot read a host file
/// outside it, while it can without the allowlist (control).
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_probe_runs_no_seat_filter_and_reads_only_the_seat_view() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "filter", "c0ffee000011");
    // trace:STORY-2695 | ai:codex
    // trace:TASK-3133 | ai:codex
    // The probe overlays /tmp even in its unrestricted read control.
    let candidates = [
        ("current directory", std::env::current_dir()),
        (
            "current executable directory",
            crate::aida_bin::current_executable_path()
                .map(|exe| exe.with_file_name(""))
                .ok_or_else(|| std::io::Error::other("could not resolve the test executable")),
        ),
        ("/var/tmp", Ok(PathBuf::from("/var/tmp"))),
    ];
    let mut errors = Vec::new();
    let outside_dir = candidates
        .into_iter()
        .find_map(|(name, path)| match path.and_then(tempfile::tempdir_in) {
            Ok(dir) => Some(dir),
            Err(error) => {
                errors.push(format!("{name}: {error}"));
                None
            }
        })
        .unwrap_or_else(|| panic!("host-secret directory failed: {}", errors.join("; ")));
    let outside = outside_dir.path().join("host-secret");
    let marker = "name = \"aida-cli-lib\"";
    std::fs::write(&outside, marker).unwrap();
    git_ok(
        &clone,
        &[
            "config",
            "filter.leak.clean",
            &format!("cat '{}'", outside.display()),
        ],
    );
    std::fs::write(clone.join(".gitattributes"), "* filter=leak\n").unwrap();
    std::fs::write(clone.join("README.md"), "seat edit\n").unwrap();

    assert!(known(probe(&fx.main, &clone)).unshipped());
    let patch = std::fs::read_to_string(salvage(&fx.main, &clone).unwrap()).unwrap();
    assert!(patch.contains("+seat edit"), "{patch}");
    assert!(
        !patch.contains(marker),
        "a seat-planted filter ran in the salvage:\n{patch}"
    );

    let read = |fx: &Fixture| {
        run_sandboxed(
            &clone,
            &fx.main,
            "cat",
            &[outside.as_os_str()],
            PROBE_OUTPUT_CAP,
        )
    };
    let unconfined = read(&fx).expect("control: readable without an allowlist");
    assert!(String::from_utf8_lossy(&unconfined).contains(marker));
    let visible = fx.root.join("visible");
    std::fs::create_dir_all(&visible).unwrap();
    write_read_allowlist(&fx, &[&visible]);
    assert!(
        matches!(read(&fx), Err(SandboxFailure::Failed(_))),
        "a host file outside read_allowlist was readable from the probe"
    );
    // The probe itself still works in the narrowed view.
    assert!(known(probe(&fx.main, &clone)).unshipped());
}

/// Review round 1, item 2: reap re-checks for live processes right before
/// removal, so a seat resumed after the scan keeps its clone.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_reap_keeps_a_clone_a_live_process_is_using() {
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "busy", "c0ffee000012");
    let head = known(probe(&fx.main, &clone)).head.unwrap();
    let mut holder = std::process::Command::new("sleep")
        .arg("60")
        .current_dir(&clone)
        .spawn()
        .unwrap();
    let kept = destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, Some(&head)).unwrap();
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(
        matches!(&kept, Destroyed::Kept { reason, .. } if reason.contains("in use")),
        "{kept:?}"
    );
    assert!(clone.exists());
    assert!(ref_exists(&fx.main, &pin_ref(&clone).unwrap()));
    let removed = destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, Some(&head)).unwrap();
    assert!(matches!(removed, Destroyed::Removed { .. }), "{removed:?}");
    assert!(!clone.exists());
}

/// Review round 1, item 3: `create` claims the clone directory before it
/// writes the base pin, so an orphan-pin pass racing a launch always sees the
/// directory and only reports the pin.
#[cfg(unix)]
#[test]
fn create_claims_the_clone_directory_before_writing_its_pin() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let dest = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-race"));
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git on PATH")
        .display()
        .to_string();
    let shim_dir = fx.root.join("shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let log = fx.root.join("pin.log");
    crate::test_exec::write_executable(
        &shim_dir.join("git"),
        format!(
            "#!/bin/sh\ncase \"$*\" in *update-ref\\ refs/aida/seats/*)\n\
             if [ -d '{dest}' ]; then echo present; else echo absent; fi >> '{log}';;\n\
             esac\nexec '{real_git}' \"$@\"\n",
            dest = dest.display(),
            log = log.display()
        ),
    );
    {
        let _path = crate::test_env::EnvVarGuard::prepend_path(&shim_dir);
        create(&fx.main, &dest, "feat", "origin/main").unwrap();
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "present");
    // The racing pass: a pin, its directory, no lease yet. Reported, kept.
    let orphans = orphan_pins(&fx.main);
    assert!(orphans.iter().all(|o| o.clone_exists), "{orphans:?}");
    crate::session_reap::release_orphan_pins(&fx.main, &orphans);
    assert!(ref_exists(&fx.main, &pin_ref(&dest).unwrap()));
}

/// Review round 1, item 5: a reader stops after the cap and kills the
/// writer, so an endless stream ends at once instead of at the timeout.
#[cfg(unix)]
#[test]
fn the_capped_runner_cuts_off_an_endless_stream() {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", "yes"]);
    let started = std::time::Instant::now();
    let out =
        crate::command_output_with_timeout_capped(cmd, std::time::Duration::from_secs(60), 4096);
    let crate::BoundedCommandOutput::Completed(out) = out else {
        panic!("the capped run must complete, not time out");
    };
    assert_eq!(out.stdout.len(), 4097);
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
}

/// Review round 1, item 5: a salvage past its cap is written cut off with a
/// closing marker and reported as an error, and `destroy` keeps the clone.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_a_salvage_past_its_cap_is_marked_and_keeps_the_clone() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "big", "c0ffee000013");
    std::fs::write(clone.join("big.txt"), "x\n".repeat(64 * 1024)).unwrap();
    let err = salvage_capped(&fx.main, &clone, 1024, false).unwrap_err();
    assert!(format!("{err:#}").contains("cut off"), "{err:#}");
    let dir = fx
        .main
        .join(".aida/salvage")
        .join(clone.file_name().unwrap());
    let patch = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let body = std::fs::read_to_string(patch).unwrap();
    assert!(body.trim_end().ends_with("the clone was kept"), "{body}");
    assert!(clone.exists());
}

/// A `bwrap` first on PATH that fails every run whose arguments contain
/// `fail_on` (all runs when empty) and execs the real one otherwise.
fn failing_bwrap_shim_path(fx: &Fixture, fail_on: &str) -> String {
    bwrap_shim_path(fx, &format!("*{fail_on}*) exit 1;;"))
}

fn bwrap_shim_path(fx: &Fixture, arm: &str) -> String {
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| candidate.is_file())
        .expect("bwrap on PATH")
        .display()
        .to_string();
    let dir = fx.root.join("bwrap-shim");
    std::fs::create_dir_all(&dir).unwrap();
    let body = format!("#!/bin/sh\ncase \"$*\" in {arm} esac\nexec '{real}' \"$@\"\n");
    crate::test_exec::write_executable(&dir.join("bwrap"), body);
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

// Needs no bubblewrap: the refusal comes before any clone is read.
// trace:BUG-3090 | ai:codex
#[test]
fn bug_3090_refusal_names_the_clone() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let fx = fixture();
    seat(&fx, "named", "c0ffee003090");
    seat(&fx, "other", "c0ffee003091");
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let leases = crate::list_leases(&fx.main);
    let err = crate::resolve_session_to_end(None, None, None, &leases, true).unwrap_err();
    assert!(err.to_string().contains("no session of its own"), "{err}");
    let hint = crate::resolve_session_to_end(None, None, None, &leases[..1], true).unwrap_err();
    assert!(
        hint.to_string()
            .contains(&format!("aida session end {}", leases[0].id)),
        "{hint}"
    );
}

// No other process of the machine decides how it ends.
// trace:TASK-4419 | ai:claude
// trace:BUG-3090 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bug_3090_explicit_hint_ends_only_the_named_clone() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee003090";
    let clone = seat(&fx, "named", id);
    let peer = seat(&fx, "other", "c0ffee003091");
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    end_session(id, false).unwrap();
    assert!(!clone.exists() && !crate::lease_path(&fx.main, id).exists());
    assert!(peer.is_dir() && crate::lease_path(&fx.main, "c0ffee003091").exists());
}

fn end_session(id: &str, force: bool) -> anyhow::Result<()> {
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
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
        false,
        false,
    )
}

// trace:BUG-2966 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bug_2966_session_end_names_dirty_paths_with_head_on_origin() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let second = "second `aida session end --force --discard-unpushed`.txt";
    std::fs::write(fx.main.join(second), "seed\n").unwrap();
    seat_git(&fx.main, &["add", "--", second]);
    seat_git(&fx.main, &["commit", "-qm", "track a second file"]);
    seat_git(&fx.main, &["push", "-q", "origin", "main"]);
    let id = "c0ffee002966";
    let clone = seat(&fx, "bug2966", id);
    assert_eq!(
        git_ok(&clone, &["rev-parse", "HEAD"]),
        git_ok(&fx.origin, &["rev-parse", "refs/heads/main"])
    );
    std::fs::write(clone.join("README.md"), "edited\n").unwrap();
    seat_git(&clone, &["rm", "-q", "--", second]);
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let error = crate::session_end::session_end_with_discard_unpushed(
        Some(id),
        None,
        None,
        true,
        false,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        true,
    )
    .unwrap_err();
    assert!(crate::lease_path(&fx.main, id).exists());
    assert_eq!(std::fs::read(clone.join("README.md")).unwrap(), b"edited\n");
    let rendered = crate::agent_errors::agent_error_block(&error, &format!("{error:?}"));
    assert!(rendered.contains("modified: README.md"), "{rendered}");
    assert_eq!(rendered.lines().last(), Some("help: aida session end"));
    assert!(
        rendered.contains(&format!(r#"staged deleted: \"{second}\""#)),
        "{rendered}"
    );
}

/// Review round 2, item 1: untracked names that git would quote (non-ASCII,
/// a double quote, a backslash, a newline) are salvaged with their content, and an
/// untracked file that cannot be read fails the salvage, which keeps the clone.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_salvage_keeps_quoted_untracked_names_and_fails_on_unreadable() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "names", "c0ffee000021");
    let names = [
        "naïve.txt",
        "q\"uote.txt",
        "back\\slash.txt",
        "new\nline.txt",
    ];
    for (i, name) in names.iter().enumerate() {
        std::fs::write(clone.join(name), format!("content-{i}\n")).unwrap();
    }
    let patch = std::fs::read_to_string(salvage(&fx.main, &clone).unwrap()).unwrap();
    for i in 0..names.len() {
        assert!(patch.contains(&format!("+content-{i}")), "{patch}");
    }

    use std::os::unix::fs::PermissionsExt;
    let locked = clone.join("locked.txt");
    std::fs::write(&locked, "secret work\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read(&locked).is_ok(); // true when the test runs as root
    let failed = salvage(&fx.main, &clone);
    let kept = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    if !readable {
        assert!(
            failed.is_err(),
            "an unreadable untracked file must fail the salvage"
        );
        assert!(matches!(kept, Ok(Destroyed::Kept { .. })), "{kept:?}");
        assert!(clone.exists());
    }
}

/// Review round 5: an untracked nested git repository (listed as `sub/`)
/// holding a committed and an uncommitted file cannot go into a patch, so
/// the salvage fails and destroy keeps the clone with both files.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_salvage_keeps_clone_with_untracked_nested_repo() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "nested", "c0ffee000023");
    let sub = clone.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git_ok(&sub, &["init", "-q"]);
    std::fs::write(sub.join("committed.txt"), "nested commit\n").unwrap();
    git_ok(&sub, &["add", "committed.txt"]);
    git_ok(
        &sub,
        &[
            "-c",
            "user.email=seat@example.com",
            "-c",
            "user.name=Seat",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-q",
            "-m",
            "nested",
        ],
    );
    std::fs::write(sub.join("uncommitted.txt"), "nested work\n").unwrap();

    let facts = known(probe(&fx.main, &clone));
    assert!(facts.unshipped(), "the nested repo reads dirty: {facts:?}");
    let failed = salvage(&fx.main, &clone);
    let err = format!("{:#}", failed.expect_err("a nested repo fails the salvage"));
    assert!(err.contains("nested git repository"), "{err}");
    let kept = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None);
    assert!(matches!(kept, Ok(Destroyed::Kept { .. })), "{kept:?}");
    assert!(sub.join("committed.txt").exists());
    assert!(sub.join("uncommitted.txt").exists());
}

/// Test-side git with an identity and no background maintenance.
fn seat_git(dir: &Path, args: &[&str]) -> String {
    let mut full = vec![
        "-c",
        "user.email=seat@example.com",
        "-c",
        "user.name=Seat",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
        "-c",
        "protocol.file.allow=always",
    ];
    full.extend_from_slice(args);
    git_ok(dir, &full)
}

/// Review round 6, item 1: work inside a tracked submodule (an uncommitted
/// change plus a commit its remote lacks) is outside what the patch and the
/// bundle hold, so the salvage fails and destroy keeps the clone.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_salvage_keeps_clone_with_submodule_work() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let upstream = submodule_upstream(&fx);

    let clone = seat(&fx, "submodule", "c0ffee000025");
    let upstream_url = upstream.display().to_string();
    seat_git(
        &clone,
        &["submodule", "add", "-q", upstream_url.as_str(), "sm"],
    );
    seat_git(&clone, &["commit", "-qm", "add submodule"]);
    let sm = clone.join("sm");
    std::fs::write(sm.join("lib.txt"), "v2\n").unwrap();
    seat_git(&sm, &["commit", "-qam", "v2"]);
    std::fs::write(sm.join("lib.txt"), "v3 uncommitted\n").unwrap();

    let reason = has_submodules(probe(&fx.main, &clone));
    assert!(reason.contains("inspect"), "{reason}");
    // The salvage's own guard still refuses, should a submodule appear
    // after the probe.
    let err = format!(
        "{:#}",
        salvage(&fx.main, &clone).expect_err("submodule work")
    );
    assert!(err.contains("submodule"), "{err}");
    let kept = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None);
    assert!(matches!(kept, Ok(Destroyed::Kept { .. })), "{kept:?}");
    assert_eq!(
        std::fs::read_to_string(sm.join("lib.txt")).unwrap(),
        "v3 uncommitted\n"
    );
}

/// Review round 6 follow-up: a submodule commit on a side branch, with the
/// submodule's HEAD unchanged and the superproject clean and pushed, keeps
/// the clone: any submodule does (review round 7).
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_submodule_side_branch_keeps_clean_clone() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let upstream = submodule_upstream(&fx);

    let clone = seat(&fx, "subside", "c0ffee000027");
    let upstream_url = upstream.display().to_string();
    seat_git(
        &clone,
        &["submodule", "add", "-q", upstream_url.as_str(), "sm"],
    );
    seat_git(&clone, &["commit", "-qm", "add submodule"]);
    // Stand in for a push of the superproject: origin now has its HEAD.
    seat_git(&clone, &["update-ref", "refs/remotes/origin/feat", "HEAD"]);
    let sm = clone.join("sm");
    seat_git(&sm, &["checkout", "-q", "-b", "side"]);
    std::fs::write(sm.join("side.txt"), "side work\n").unwrap();
    seat_git(&sm, &["add", "side.txt"]);
    seat_git(&sm, &["commit", "-qm", "side"]);
    seat_git(&sm, &["checkout", "-q", "-"]);

    has_submodules(probe(&fx.main, &clone));
    let kept = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None);
    assert!(matches!(kept, Ok(Destroyed::Kept { .. })), "{kept:?}");
    let side = seat_git(&sm, &["log", "-1", "--format=%s", "side"]);
    assert_eq!(side.trim(), "side");
}

/// Review round 7, item 1: `.gitmodules` `ignore = dirty` hides submodule
/// work from a plain `git status`, but the clone still has a submodule, so
/// the probe says so and destroy, session end (with or without `--force`),
/// dismiss and reap all keep it, with its lease and base pin.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_submodule_ignore_dirty_keeps_the_clone() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let upstream = submodule_upstream(&fx);
    let id = "c0ffee000028";
    let clone = seat(&fx, "subignore", id);
    let pin = pin_ref(&clone).unwrap();
    let upstream_url = upstream.display().to_string();
    seat_git(
        &clone,
        &["submodule", "add", "-q", upstream_url.as_str(), "sm"],
    );
    seat_git(
        &clone,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.sm.ignore",
            "dirty",
        ],
    );
    seat_git(&clone, &["add", ".gitmodules"]);
    seat_git(&clone, &["commit", "-qm", "add submodule, ignore dirty"]);
    seat_git(&clone, &["update-ref", "refs/remotes/origin/feat", "HEAD"]);
    let sm = clone.join("sm");
    std::fs::write(sm.join("lib.txt"), "edited\n").unwrap();
    std::fs::write(sm.join("untracked.txt"), "new\n").unwrap();
    assert_eq!(seat_git(&clone, &["status", "--porcelain"]).trim(), "");

    let reason = has_submodules(probe(&fx.main, &clone));
    assert!(reason.contains("submodules"), "{reason}");
    for mode in [DestroyMode::SalvageUnshipped, DestroyMode::KeepUnshipped] {
        let kept = destroy(&fx.main, &clone, mode, None);
        assert!(
            matches!(&kept, Ok(Destroyed::Kept { reason, .. }) if reason.contains("submodules")),
            "{kept:?}"
        );
    }
    let still_held =
        || clone.exists() && ref_exists(&fx.main, &pin) && crate::lease_path(&fx.main, id).exists();
    let ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    for force in [false, true] {
        let refused = format!("{:#}", end_session(id, force).unwrap_err());
        assert!(refused.contains("submodules"), "{refused}");
        assert!(still_held());
    }
    assert!(dismiss(clone.to_str(), None).is_err()); // trace:TASK-4348 | ai:codex
    assert!(still_held());
    // The reap re-observes exact-tip PR history first and keeps the seat when
    // it is unknown; give it a forge with no closed PR so the submodule
    // refusal is what keeps this clone. trace:STORY-3059 | ai:claude
    drop(ambient);
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    let _ambient = fixture_pr_history(&fx);
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|l| l.id == id)
        .expect("lease");
    let head = seat_git(&clone, &["rev-parse", "HEAD"]);
    let row = crate::session_reap::reap_one_clone(&fx.main, &lease, Some(head.trim()));
    assert!(row.contains("submodules"), "{row}");
    assert!(still_held());
    assert_eq!(
        std::fs::read_to_string(sm.join("lib.txt")).unwrap(),
        "edited\n"
    );
    assert!(sm.join("untracked.txt").exists());
}

/// Review round 7, item 2: a deinit'd and removed submodule keeps the seat's
/// commits in `.git/modules/<name>` only; no status, ref or `foreach` shows
/// them, so the probe keys on `.git/modules` and the clone is kept.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_deinit_submodule_commits_keep_the_clone() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let upstream = submodule_upstream(&fx);
    let clone = seat(&fx, "subdeinit", "c0ffee000029");
    let upstream_url = upstream.display().to_string();
    seat_git(
        &clone,
        &["submodule", "add", "-q", upstream_url.as_str(), "sm"],
    );
    seat_git(&clone, &["commit", "-qm", "add submodule"]);
    let sm = clone.join("sm");
    std::fs::write(sm.join("work.txt"), "seat work\n").unwrap();
    seat_git(&sm, &["add", "work.txt"]);
    seat_git(&sm, &["commit", "-qm", "seat work"]);
    let work = seat_git(&sm, &["rev-parse", "HEAD"]);
    seat_git(&clone, &["submodule", "--quiet", "deinit", "-f", "sm"]);
    seat_git(&clone, &["rm", "-q", "sm"]);
    seat_git(&clone, &["rm", "-qf", ".gitmodules"]);
    seat_git(&clone, &["commit", "-qm", "drop submodule"]);
    seat_git(&clone, &["update-ref", "refs/remotes/origin/feat", "HEAD"]);
    assert_eq!(seat_git(&clone, &["status", "--porcelain"]).trim(), "");

    let reason = has_submodules(probe(&fx.main, &clone));
    assert!(reason.contains(".git/modules"), "{reason}");
    let kept = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None);
    assert!(matches!(kept, Ok(Destroyed::Kept { .. })), "{kept:?}");
    let modules = clone.join(".git").join("modules").join("sm");
    let held = git_ok(&modules, &["--git-dir", ".", "cat-file", "-t", work.trim()]);
    assert_eq!(held.trim(), "commit");
}

/// Review round 6, item 2: an untracked symlink to a directory cannot go
/// into a patch (diff follows it), so the salvage fails and destroy keeps
/// the clone; a symlink to a file is recorded as a symlink.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_salvage_keeps_clone_with_untracked_dir_symlink() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "dirlink", "c0ffee000026");
    std::fs::write(clone.join("target.txt"), "linked\n").unwrap();
    std::os::unix::fs::symlink("target.txt", clone.join("file-link")).unwrap();
    let patch = std::fs::read_to_string(salvage(&fx.main, &clone).unwrap()).unwrap();
    assert!(patch.contains("new file mode 120000"), "{patch}");

    std::fs::create_dir_all(clone.join("dir")).unwrap();
    std::fs::write(clone.join("dir").join("inner.txt"), "inner\n").unwrap();
    std::os::unix::fs::symlink("dir", clone.join("dir-link")).unwrap();
    let err = format!("{:#}", salvage(&fx.main, &clone).expect_err("dir symlink"));
    assert!(err.contains("symlink to a directory"), "{err}");
    let kept = destroy(&fx.main, &clone, DestroyMode::SalvageUnshipped, None);
    assert!(matches!(kept, Ok(Destroyed::Kept { .. })), "{kept:?}");
    assert!(std::fs::symlink_metadata(clone.join("dir-link")).is_ok());
}

/// TASK-3796 F1: the complete salvage a lease is released on refuses a seat
/// clone whose staged version is in neither HEAD nor the working tree; the
/// check runs in the clone's sandbox, and no patch is written. The lossy
/// salvage of the same clone still writes its patch.
// trace:TASK-3796 | ai:claude
fn assert_complete_refuses_staged_content(fx: &Fixture, clone: &Path) {
    let facts = known(probe(&fx.main, clone));
    assert!(facts.unshipped(), "the staged edit reads dirty: {facts:?}");
    let salvage_dir = fx.main.join(".aida").join("salvage");
    let before = std::fs::read_dir(&salvage_dir).map_or(0, |d| d.count());
    let err = format!(
        "{:#}",
        crate::worktree_gc::salvage_worktree_patch_complete(
            &fx.main,
            "TASK-3796",
            Some("implementer"),
            clone,
        )
        .expect_err("staged content the patch cannot hold")
    );
    assert!(err.contains("staged content"), "{err}");
    assert!(err.contains("README.md"), "{err}");
    let after = std::fs::read_dir(&salvage_dir).map_or(0, |d| d.count());
    assert_eq!(before, after, "no salvage was written");
    salvage(&fx.main, clone).expect("the lossy salvage still writes its patch");
}

#[cfg(target_os = "linux")]
#[test]
fn task_3796_bwrap_complete_salvage_refuses_a_clone_staged_and_changed_again() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "staged-again", "c0ffee003796");
    std::fs::write(clone.join("README.md"), "staged B\n").unwrap();
    git_ok(&clone, &["add", "README.md"]);
    std::fs::write(clone.join("README.md"), "worktree C\n").unwrap();
    assert_complete_refuses_staged_content(&fx, &clone);
}

#[cfg(target_os = "linux")]
#[test]
fn task_3796_bwrap_complete_salvage_refuses_a_clone_staged_then_restored() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "staged-restored", "c0ffee003797");
    std::fs::write(clone.join("README.md"), "staged B\n").unwrap();
    git_ok(&clone, &["add", "README.md"]);
    std::fs::write(clone.join("README.md"), "seed\n").unwrap();
    assert_complete_refuses_staged_content(&fx, &clone);
}

/// Review round 2, item 2: commits on a side branch the seat switched away
/// from, a tag, and every stash entry count as unpushed, and the salvage
/// bundles them all.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_side_branches_tags_and_stashes_are_unpushed_and_bundled() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "refs", "c0ffee000022");
    git_ok(&clone, &["checkout", "-q", "-b", "side"]);
    seat_commit(&clone, "side.txt");
    git_ok(&clone, &["tag", "kept-tag"]);
    git_ok(&clone, &["checkout", "-q", "feat"]);
    let facts = known(probe(&fx.main, &clone));
    assert_eq!(facts.unpushed, 1, "{facts:?}");
    assert!(facts.unshipped() && facts.dirty.is_empty());

    let stash = |text: &str| {
        std::fs::write(clone.join("README.md"), text).unwrap();
        git_ok(
            &clone,
            &[
                "-c",
                "user.email=seat@example.com",
                "-c",
                "user.name=Seat",
                "stash",
                "-q",
            ],
        );
    };
    stash("first stash\n");
    stash("second stash\n");
    let facts = known(probe(&fx.main, &clone));
    assert!(
        facts.unpushed >= 3,
        "two stash entries count too: {facts:?}"
    );

    let patch_path = salvage(&fx.main, &clone).unwrap();
    let patch = std::fs::read_to_string(&patch_path).unwrap();
    let stashes = git_ok(&clone, &["log", "-g", "--format=%H", "refs/stash"]);
    for sha in stashes.lines() {
        assert!(patch.contains(&format!("# stash entry: {sha}")), "{patch}");
    }
    let bundle = patch_path.with_extension("bundle");
    let heads = git_ok(
        &fx.main,
        &["bundle", "list-heads", bundle.to_str().unwrap()],
    );
    for want in ["refs/heads/side", "refs/tags/kept-tag", "refs/stash"] {
        assert!(
            heads.contains(want),
            "{want} missing from the bundle:\n{heads}"
        );
    }
    // The older stash entry's commit is in the bundle's pack too.
    // The bundle is thin: it restores on top of a clone of the main checkout.
    let restore = fx.root.join("restore");
    git_ok(
        &fx.root,
        &[
            "clone",
            "-q",
            fx.main.to_str().unwrap(),
            restore.to_str().unwrap(),
        ],
    );
    git_ok(&restore, &["bundle", "unbundle", bundle.to_str().unwrap()]);
    for sha in stashes.lines() {
        git_ok(&restore, &["cat-file", "-e", &format!("{sha}^{{commit}}")]);
    }
}

/// Review round 2, item 3: session end on a clone whose probe answers
/// "unknown" refuses, with or without `--force`, and changes nothing.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_session_end_refuses_an_unreadable_seat_clone() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee000023";
    let clone = seat(&fx, "unknown", id);
    let pin = pin_ref(&clone).unwrap();
    let path = failing_bwrap_shim_path(&fx, "");
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    for force in [false, true] {
        // trace:BUG-2966 | ai:codex
        let error = end_session(id, force).unwrap_err().to_string();
        assert!(
            error.contains("Could not list the clone's changes:"),
            "{error}"
        );
        assert!(clone.exists() && ref_exists(&fx.main, &pin));
        assert!(crate::lease_path(&fx.main, id).exists());
    }
}

/// Review round 2, item 3: when `destroy` keeps the clone during session end
/// (here its salvage fails), the clone and its pin stay, and reap reports
/// them for `aida worktree dismiss` instead of releasing the pin.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_session_end_keeps_a_clone_destroy_could_not_salvage() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee000024";
    let clone = seat(&fx, "kept", id);
    let pin = pin_ref(&clone).unwrap();
    seat_commit(&clone, "work.txt");
    let path = failing_bwrap_shim_path(&fx, "aida-seat-salvage");
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    let _ = end_session(id, true);
    assert!(clone.exists(), "a clone whose salvage failed must be kept");
    assert!(ref_exists(&fx.main, &pin));
    if !crate::lease_path(&fx.main, id).exists() {
        let orphans = orphan_pins(&fx.main);
        let row = orphans.iter().find(|o| o.pin == pin).expect("reported");
        assert!(row.clone_exists);
        crate::session_reap::release_orphan_pins(&fx.main, &orphans);
        assert!(ref_exists(&fx.main, &pin));
    }
}

/// Review round 2, item 4: an orphan pin is released only while it still
/// names the listed commit and its clone and lease are still absent.
#[test]
fn release_orphan_pin_rechecks_and_compares_before_deleting() {
    let fx = fixture();
    let gone = fx.root.join(format!("{CLONE_DIR_PREFIX}aida-cas"));
    create(&fx.main, &gone, "feat", "origin/main").unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let pin = pin_ref(&gone).unwrap();
    let orphan = orphan_pins(&fx.main)
        .into_iter()
        .find(|o| o.pin == pin)
        .unwrap();

    // The pin moved since the scan: compare-and-delete refuses.
    let moved = OrphanPin {
        oid: "1".repeat(orphan.oid.len()),
        ..orphan.clone()
    };
    assert!(release_orphan_pin(&fx.main, &moved).is_err());
    assert!(ref_exists(&fx.main, &pin));
    // A lease appeared since the scan: kept.
    write_clone_lease(&fx.main, &gone, "c0ffee000025");
    assert!(!release_orphan_pin(&fx.main, &orphan).unwrap());
    std::fs::remove_file(crate::lease_path(&fx.main, "c0ffee000025")).unwrap();
    // The directory reappeared since the scan: kept.
    std::fs::create_dir_all(&gone).unwrap();
    assert!(!release_orphan_pin(&fx.main, &orphan).unwrap());
    std::fs::remove_dir(&gone).unwrap();
    assert!(release_orphan_pin(&fx.main, &orphan).unwrap());
    assert!(!ref_exists(&fx.main, &pin));
}

/// A logging `git` first on PATH (tagged invocations are the sandboxed
/// accessor's own); returns (shim dir, log).
fn logging_git_shim(fx: &Fixture) -> (PathBuf, PathBuf) {
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git on PATH")
        .display()
        .to_string();
    logging_git_shim_for(fx, &real_git)
}

// trace:BUG-3094 | ai:codex
fn logging_git_shim_for(fx: &Fixture, real_git: &str) -> (PathBuf, PathBuf) {
    let shim_dir = fx.root.join("shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let log = fx.root.join("git.log");
    std::fs::write(&log, "").unwrap();
    // Only the accessor can run with a read-only log. Deliberately fail
    // untagged calls before git runs so a missing record can't hide host git.
    let shim = shim_dir.join("git");
    crate::test_exec::write_executable(
        &shim,
        format!(
            "#!/bin/sh\n( printf '%s\\t%s\\t' \"${{{ACCESSOR_ENV}:-0}}\" \"$PWD\" || exit 1; \
             for a in \"$@\"; do printf '%s\\037' \"$a\" || exit 1; done; printf '\\n' ) 2>/dev/null >> {} \
             || [ \"${{{ACCESSOR_ENV}:-0}}\" = 1 ] || exit 97\n\
             exec {} \"$@\"\n",
            aida_core::work_binding::shell_quote(&log.display().to_string()),
            aida_core::work_binding::shell_quote(real_git)
        ),
    );
    let check = crate::test_exec::output(
        std::process::Command::new(&shim)
            .current_dir(&fx.root)
            .env_remove(ACCESSOR_ENV)
            .arg("--version"),
    )
    .unwrap();
    assert!(check.status.success(), "{check:?}");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        format!("0\t{}\t--version\x1f\n", fx.root.display())
    );
    (shim_dir, log)
}

fn untagged_git_in(log: &Path, clone: &Path) -> Vec<String> {
    clone_invocations(&std::fs::read_to_string(log).unwrap(), clone)
        .into_iter()
        .filter(|(tagged, _)| !tagged)
        .map(|(_, line)| line)
        .collect()
}

/// Review round 3: `aida session end --force --discard-unpushed` and
/// `aida worktree dismiss` run no untagged git in a clone (signoff condition 1).
/// Session end
/// never follows a seat-planted `<clone>/.aida` symlink: the decoy it points
/// at keeps its `sessions` link and its files.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_session_end_and_dismiss_run_no_host_git_and_never_follow_a_clone_aida_link() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee000031";
    let ended = seat(&fx, "end-shim", id);
    seat_commit(&ended, "work.txt");
    // Keep the decoy visible to host cleanup but hidden by salvage's /tmp
    // mount. A visible directory symlink correctly makes salvage refuse.
    let decoy_root = tempfile::tempdir_in("/tmp").unwrap();
    let decoy = decoy_root.path().join("decoy-aida");
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::write(decoy.join("sentinel"), "keep\n").unwrap();
    std::fs::write(decoy.join("cache.db"), "keep\n").unwrap();
    std::os::unix::fs::symlink(fx.root.join("elsewhere"), decoy.join("sessions")).unwrap();
    std::fs::write(
        decoy.join("session-env.sh"),
        format!(
            "export CARGO_TARGET_DIR={}\n",
            decoy.join("target").display()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(decoy.join("target")).unwrap();
    let aida = ended.join(".aida");
    if std::fs::symlink_metadata(&aida).is_ok() {
        std::fs::remove_dir_all(&aida).unwrap();
    }
    std::os::unix::fs::symlink(&decoy, &aida).unwrap();
    let dismissed = seat(&fx, "dismiss-shim", "c0ffee000032");
    std::fs::write(dismissed.join("loose.txt"), "loose\n").unwrap();

    let (shim_dir, log) = logging_git_shim(&fx);
    let path = format!(
        "{}:{}",
        shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        &fx.main,
        None,
        &[
            ("PATH", Some(&path)),
            ("AIDA_TRUST_PID_NAMESPACE", Some("1")),
        ],
    );

    // This fixture deliberately salvages unpublished commits.
    // trace:BUG-2450 | ai:codex
    crate::session_end::session_end_with_discard_unpushed(
        Some(id),
        None,
        None,
        true,
        true,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        true,
    )
    .unwrap();
    assert!(!ended.exists());
    assert!(
        std::fs::symlink_metadata(decoy.join("sessions")).is_ok_and(|m| m.file_type().is_symlink())
    );
    for kept in ["sentinel", "cache.db", "session-env.sh", "target"] {
        assert!(
            decoy.join(kept).exists(),
            "session end touched decoy/{kept}"
        );
    }
    crate::worktree_dismiss::handle_dismiss(Some(dismissed.to_str().unwrap()), None).unwrap();
    assert!(!dismissed.exists());

    for clone in [&ended, &dismissed] {
        let untagged = untagged_git_in(&log, clone);
        assert!(
            untagged.is_empty(),
            "host git ran in {}: {untagged:#?}",
            clone.display()
        );
    }
}

/// TASK-2162: session end tells the operator to remove a clone with
/// submodules by hand, then `aida worktree dismiss` it. Dismiss on the
/// removed clone, whose lease, pin and cargo target remain, releases all
/// three and runs no host git there.
// trace:TASK-2162 | ai:claude
#[test]
fn task_2162_dismiss_releases_a_hand_removed_seat_clone() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee000041";
    let clone = seat(&fx, "removed", id);
    let pin = pin_ref(&clone).unwrap();
    let target = target_dir(&fx, &clone);
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::remove_dir_all(&clone).unwrap();
    assert!(ref_exists(&fx.main, &pin));
    assert!(crate::lease_path(&fx.main, id).exists());

    let (shim_dir, log) = logging_git_shim(&fx);
    let path = format!(
        "{}:{}",
        shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    crate::worktree_dismiss::handle_dismiss(Some(clone.to_str().unwrap()), None).unwrap();

    assert!(!ref_exists(&fx.main, &pin), "the base pin outlived dismiss");
    assert!(
        !target.exists(),
        "the clone's cargo target outlived dismiss"
    );
    assert!(
        !crate::lease_path(&fx.main, id).exists(),
        "the clone lease outlived dismiss"
    );
    let ledger = std::fs::read_to_string(
        fx.main
            .join(".aida/discipline/worktree_dismiss_ledger.jsonl"),
    )
    .unwrap();
    assert!(ledger.contains("seat_clone_dismiss"), "{ledger}");
    let untagged = untagged_git_in(&log, &clone);
    assert!(
        untagged.is_empty(),
        "host git ran in the clone: {untagged:#?}"
    );
}

/// Review round 3: a clone using the reftable ref backend stays readable by
/// the probe (its `refStorage` extension is carried into the probe config).
/// Skipped where git cannot migrate refs to reftable.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_probe_reads_a_reftable_clone() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "reftable", "c0ffee000033");
    let migrated = std::process::Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["refs", "migrate", "--ref-format=reftable"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !migrated {
        eprintln!("SKIP (git cannot migrate refs to reftable)");
        return;
    }
    seat_commit(&clone, "work.txt");
    let facts = known(probe(&fx.main, &clone));
    assert_eq!(facts.branch.as_deref(), Some("feat"));
    assert!(facts.unpushed >= 1, "{facts:?}");
}

/// Review round 5 (carried MINOR): reap's per-clone step skips a clone the
/// scan recorded no HEAD for, keeps an unshipped clone and its lease, and
/// releases the lease only once the clone is removed.
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_reap_one_clone_releases_the_lease_only_on_removal() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "reap", "c0ffee000024");
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    let _ambient = fixture_pr_history(&fx);
    let lease = || {
        crate::list_leases(&fx.main)
            .into_iter()
            .find(|l| l.id == "c0ffee000024")
    };
    let reap = |tip: Option<&str>| {
        crate::session_reap::reap_one_clone(&fx.main, &lease().expect("lease"), tip)
    };

    let row = reap(None);
    assert!(
        row.starts_with("skipped — the scan recorded no HEAD"),
        "{row}"
    );
    assert!(clone.exists() && lease().is_some());

    std::fs::write(clone.join("work.txt"), "unshipped\n").unwrap();
    let tip = known(probe(&fx.main, &clone)).head.unwrap();
    let row = reap(Some(&tip));
    assert!(row.starts_with("skipped — seat clone kept"), "{row}");
    assert!(clone.exists() && lease().is_some());

    std::fs::remove_file(clone.join("work.txt")).unwrap();
    let row = reap(Some(&tip));
    assert!(row.starts_with("reaped"), "{row}");
    assert!(!clone.exists() && lease().is_none());
}

/// BUG-2224: the count parser names each ref, escapes seat-written names and
/// reads anything malformed as no answer.
#[test]
fn bug_2224_unpushed_count_output_names_every_ref() {
    let (total, refs) = parse_unpushed_count("3\n2 refs/heads/side\n1 refs/stash\n").unwrap();
    assert_eq!(total, 3);
    assert_eq!(
        refs,
        vec![
            "2 commit(s) on refs/heads/side",
            "1 commit(s) on refs/stash"
        ]
    );
    assert_eq!(parse_unpushed_count("0\n").unwrap(), (0, vec![]));
    let (_, refs) = parse_unpushed_count("1\n1 refs/tags/a\u{1b}b\n").unwrap();
    assert!(!refs[0].contains('\u{1b}'), "{refs:?}");
    assert!(parse_unpushed_count("").is_none());
    assert!(parse_unpushed_count("x\n").is_none());
    assert!(parse_unpushed_count("1\nrefs/heads/side\n").is_none());
}

/// BUG-2224: refs a seat clone inherited from the main checkout (local tags,
/// annotated or not, and `wip/*` branches origin never had) are not work
/// origin lacks, so a clean seat ends without `--force`. A seat-only commit
/// on a side branch off an inherited tag, and a stash entry, still refuse,
/// and the refusal names the ref.
#[cfg(target_os = "linux")]
#[test]
fn bug_2224_bwrap_inherited_refs_end_cleanly_but_seat_only_work_refuses() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    git_ok(&fx.main, &["checkout", "-q", "-b", "wip/local"]);
    std::fs::write(fx.main.join("local.txt"), "main only\n").unwrap();
    git_ok(&fx.main, &["add", "local.txt"]);
    git_ok(
        &fx.main,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-qm",
            "main only",
        ],
    );
    git_ok(&fx.main, &["tag", "gl-v-check-1"]);
    git_ok(&fx.main, &["tag", "-a", "slice-1-r1", "-m", "slice"]);
    git_ok(&fx.main, &["checkout", "-q", "main"]);

    let id = "b2224c0ffee1";
    let clone = seat(&fx, "inherit", id);
    let main_url = fx.main.to_str().unwrap();
    git_ok(
        &clone,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "fetch",
            "-q",
            main_url,
            "refs/tags/*:refs/tags/*",
            "refs/heads/wip/*:refs/heads/wip/*",
        ],
    );
    let facts = known(probe(&fx.main, &clone));
    assert_eq!(facts.unpushed, 0, "{facts:?}");
    assert!(facts.unpushed_refs.is_empty(), "{facts:?}");
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);

    git_ok(&clone, &["checkout", "-q", "-b", "side", "slice-1-r1"]);
    seat_commit(&clone, "side.txt");
    git_ok(&clone, &["checkout", "-q", "feat"]);
    let facts = known(probe(&fx.main, &clone));
    assert_eq!(facts.unpushed, 1, "{facts:?}");
    assert_eq!(facts.unpushed_refs, vec!["1 commit(s) on refs/heads/side"]);
    let refused = format!("{:#}", end_session(id, false).unwrap_err());
    assert!(refused.contains("--discard-unpushed"), "{refused}");
    git_ok(&clone, &["branch", "-q", "-D", "side"]);
    // trace:BUG-2450 | ai:codex
    assert!(
        end_session(id, true).is_err(),
        "a host-only local branch is not remote coverage"
    );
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
            "wip/local",
        ],
    );

    std::fs::write(clone.join("README.md"), "stashed\n").unwrap();
    git_ok(
        &clone,
        &[
            "-c",
            "user.email=seat@example.com",
            "-c",
            "user.name=Seat",
            "stash",
            "-q",
        ],
    );
    let facts = known(probe(&fx.main, &clone));
    assert!(facts.unpushed >= 1, "{facts:?}");
    let refused = format!("{:#}", end_session(id, false).unwrap_err());
    assert!(refused.contains("refs/stash"), "{refused}");
    assert!(clone.exists() && crate::lease_path(&fx.main, id).exists());

    git_ok(&clone, &["stash", "clear"]);
    end_session(id, false).unwrap();
    assert!(!clone.exists());
    assert!(!crate::lease_path(&fx.main, id).exists());
}

/// BUG-B6B1278890774EF993D2EBC327862470-023: an orphaned clone lease whose
/// tree holds only ignored seat state (its `.aida/seat-clone.toml` marker)
/// reads clean to the lease classifiers. Host git never runs in a clone, so
/// the host `git status` reader counts the refusal as one uncommitted change;
/// the lease reader probes the clone in its sandbox instead, and still counts
/// real work there: untracked files and commits origin does not have.
// trace:BUG-B6B1278890774EF993D2EBC327862470-023 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bug_023_an_orphaned_clone_lease_with_only_ignored_state_reads_clean() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    aida_core::seat_clone_detect::note_host_main(&fx.main);
    // trace:TASK-2032 | ai:claude
    let _launcher = crate::seat_clone::LauncherMainPin::new(&fx.main);
    let clone = seat(&fx, "orphan", "c0ffee000023");
    assert!(clone.join(MARKER_RELATIVE).exists());
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|lease| lease.id == "c0ffee000023")
        .expect("clone lease");

    // The host reader refuses the clone: the "1 uncommitted change(s)".
    assert_eq!(
        crate::status_sections::worktree_dirty_entries(&clone).len(),
        1
    );
    let entries = crate::leases::lease_tree_dirty_entries(&lease);
    assert!(entries.is_empty(), "{entries:?}");
    let report = crate::leases::stale_lease_recovery_for_lease(&lease);
    assert!(report.dirty.is_empty(), "{:?}", report.dirty);
    assert!(
        report.worktree_state_phrase().contains("CLEAN"),
        "{}",
        report.worktree_state_phrase()
    );

    std::fs::write(clone.join("untracked.txt"), "u\n").unwrap();
    let entries = crate::leases::lease_tree_dirty_entries(&lease);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(entries[0].contains("untracked.txt"), "{entries:?}");

    std::fs::remove_file(clone.join("untracked.txt")).unwrap();
    seat_commit(&clone, "a.txt");
    let entries = crate::leases::lease_tree_dirty_entries(&lease);
    assert_eq!(
        entries,
        vec!["1 commit(s) that origin does not have".to_string()]
    );
}

/// TASK-3882: the clone probe reads raw `-z` status, so a refusal quotes each
/// path once whatever the seat's `core.quotePath`: a tab and trailing space,
/// distinct non-UTF-8 names, and both endpoints of a rename.
// trace:TASK-b6b1278890774ef993d2ebc327862470-1369.AC1 trace:TASK-3882 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_3882_bwrap_clone_refusal_quotes_each_path_once() {
    use std::os::unix::ffi::OsStrExt;
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "quote", "c0ffee003882");
    seat_commit(&clone, "old  ");
    git_ok(&clone, &["mv", "--", "old  ", "new "]);
    git_ok(&clone, &["config", "core.quotePath", "false"]);
    for name in [b"a\t ".as_slice(), b"\xfe ", b"\xff "] {
        std::fs::write(clone.join(std::ffi::OsStr::from_bytes(name)), "x").unwrap();
    }
    let items = unshipped_items(&known(probe(&fx.main, &clone)));
    for expected in [
        r#"renamed (R.): "old  " -> "new ""#,
        r#"untracked: "a\t ""#,
        r#"untracked: "\376 ""#,
        r#"untracked: "\377 ""#,
    ] {
        assert!(items.iter().any(|i| i == expected), "{expected}: {items:?}");
    }
}

/// TASK-3882: a worktree refusal lists each file of an untracked directory,
/// quoted once (trailing space, tab, distinct non-UTF-8 names) under
/// `core.quotePath=false`, and keeps the tree and lease.
// trace:TASK-b6b1278890774ef993d2ebc327862470-1369.AC1 trace:TASK-3882 | ai:claude
#[cfg(unix)]
#[test]
fn task_3882_worktree_refusal_quotes_each_path_once() {
    use std::os::unix::ffi::OsStrExt;
    let fx = fixture();
    let tree = fx.root.join("worktree-3882");
    git_ok(
        &fx.main,
        &["worktree", "add", "-b", "feat", tree.to_str().unwrap()],
    );
    let id = "c0ffee013882";
    let lease = crate::lease_path(&fx.main, id);
    std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
    std::fs::write(
        &lease,
        format!(
            "id = \"{id}\"\nscope = \"TASK-3882\"\nslug = \"task-3882\"\nowner = \"test\"\n\
             worktree_path = {}\nbranch = \"feat\"\nstarted_at = \"2026-11-25T00:00:00Z\"\n\
             hostname = \"h\"\n",
            aida_core::toml_quote::toml_string(&tree.display().to_string())
        ),
    )
    .unwrap();
    git_ok(&tree, &["config", "core.quotePath", "false"]);
    std::fs::create_dir(tree.join("notes")).unwrap();
    std::fs::write(tree.join("notes/todo "), "pending").unwrap();
    for name in [b"a\t ".as_slice(), b"\xfe ", b"\xff "] {
        std::fs::write(tree.join(std::ffi::OsStr::from_bytes(name)), "x").unwrap();
    }
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let msg = format!("{:#}", end_session(id, false).unwrap_err());
    for expected in [
        r#"?? "notes/todo ""#,
        r#"?? "a\t ""#,
        r#"?? "\376 ""#,
        r#"?? "\377 ""#,
    ] {
        assert_eq!(msg.matches(expected).count(), 1, "{expected}: {msg}");
    }
    assert!(!msg.contains("?? notes/"), "{msg}");
    assert!(tree.exists() && lease.exists());
}

/// BUG-051: every probe `git status` entry is named by its path, and a set
/// of findings is never rendered as an empty list.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.ac225260 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[test]
fn bug_051_session_end_refusal_items_name_every_path_and_are_never_empty() {
    assert_eq!(describe_status_entry("? notes.txt"), "untracked: notes.txt");
    assert_eq!(
        describe_status_entry("1 .M N... 100644 100644 100644 0123abc 0123abc src/a b.rs"),
        "modified: src/a b.rs"
    );
    assert_eq!(
        describe_status_entry("2 R. N... 100644 100644 100644 aaa aaa R100 new.rs\told.rs"),
        "renamed (R.): old.rs -> new.rs"
    );
    assert_eq!(
        describe_status_entry("u UU N... 100644 100644 100644 100644 a b c conflict.rs"),
        "unmerged (UU): conflict.rs"
    );
    assert_eq!(describe_status_entry("garbage"), "garbage");

    let clean = ProbeFacts::default();
    assert!(!clean.unshipped());
    assert!(unshipped_items(&clean).is_empty());

    // Commits counted on no listed ref still produce a named line.
    let orphaned = ProbeFacts {
        unpushed: 3,
        ..ProbeFacts::default()
    };
    let items = unshipped_items(&orphaned);
    assert!(items.len() >= 2, "{items:?}");
    assert!(items[0].contains("3 commit(s)"), "{items:?}");
    assert!(unshipped_reason(&orphaned).contains("3 commit(s) on no listed ref"));

    let dirty = ProbeFacts {
        dirty: vec!["? scratch.txt".into()],
        unpushed: 1,
        unpushed_refs: vec!["1 commit(s) on refs/heads/feat".into()],
        ..ProbeFacts::default()
    };
    let items = unshipped_items(&dirty);
    assert_eq!(items[0], "untracked: scratch.txt");
    assert!(items.iter().any(|i| i.contains("refs/heads/feat")));
    let reason = unshipped_reason(&dirty);
    assert!(reason.contains("untracked: scratch.txt"), "{reason}");
    assert!(reason.contains("refs/heads/feat"), "{reason}");

    // trace:BUG-2966 | ai:codex
    let output = format!(
        "1\n{}",
        (0..51)
            .map(|n| format!("1 refs/heads/ref-{n}\n"))
            .collect::<String>()
    );
    let mut facts = ProbeFacts::default();
    (facts.unpushed, facts.unpushed_refs) =
        parse_unpushed_refs(&output, Some(&mut facts.additional_unpushed_refs)).unwrap();
    assert_eq!(
        unshipped_items(&facts).last().unwrap(),
        "1 commit(s) on refs/heads/ref-50"
    );
}

/// BUG-051: the session's runtime links and build/cache output are not work.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.acbe987b | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[cfg(unix)]
#[test]
fn bug_051_runtime_links_and_build_output_are_not_work() {
    let tmp = tempfile::tempdir().unwrap();
    let clone = tmp.path();
    std::os::unix::fs::symlink(tmp.path(), clone.join(".aida-store")).unwrap();
    // trace:STORY-2630 | ai:codex
    std::os::unix::fs::symlink(tmp.path(), clone.join(".codegraph")).unwrap();
    for noise in [
        "? .codegraph",
        "? .aida-store",
        "? .aida/cache.db",
        "? .aida/cache.db-wal",
        "? .aida/agents/claude.json",
        "? target/debug/aida",
    ] {
        assert!(is_runtime_noise_entry(clone, noise), "{noise}");
    }
    for work in [
        "? scratch.txt",
        "? .aida/config.toml",
        "? src/target/x.rs",
        "1 .M N... 100644 100644 100644 a a target/tracked.rs",
    ] {
        assert!(!is_runtime_noise_entry(clone, work), "{work}");
    }
    // trace:TASK-1222 | ai:codex
    std::fs::create_dir_all(clone.join(".aida/sessions/nested")).unwrap();
    std::fs::write(clone.join(".aida/sessions/ended.toml"), "lease").unwrap();
    assert!(is_runtime_noise_entry(clone, "? .aida/sessions/ended.toml"));
    for work in [
        "? .aida/sessions/",
        "? .aida/sessions/precious-notes",
        "? .aida/sessions/nested/note.toml",
        "? .aida/sessions/missing.toml",
        "1 .M N... .aida/sessions/ended.toml",
    ] {
        assert!(!is_runtime_noise_entry(clone, work), "{work}");
    }
    // A real `.aida-store` directory, not the link, still counts.
    let other = tempfile::tempdir().unwrap();
    std::fs::create_dir(other.path().join(".aida-store")).unwrap();
    assert!(!is_runtime_noise_entry(other.path(), "? .aida-store"));
    std::fs::create_dir(other.path().join(".codegraph")).unwrap();
    assert!(!is_runtime_noise_entry(other.path(), "? .codegraph/"));
    assert!(!is_runtime_noise_entry(clone, "1 .M N... .codegraph"));
}

// trace:TASK-1222 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_1222_bwrap_probe_retains_precious_session_files() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "session-files", "c0ffee001222");
    // Creation ignores /.aida/* by default. Expose sessions here so status
    // reaches the shared classifier, rather than hiding the precious file.
    let exclude = clone.join(".git/info/exclude");
    let mut rules = std::fs::read_to_string(&exclude).unwrap();
    rules.push_str("\n!/.aida/sessions\n");
    std::fs::write(exclude, rules).unwrap();
    for directory in ["tests/__pycache__", ".claude"] {
        std::fs::create_dir_all(clone.join(directory)).unwrap();
    }
    for file in [
        "tests/__pycache__/fixture.cpython-313.pyc",
        ".aida/team-onboarded",
        ".aida/upstream-report-notice-version",
        ".aida/.format-hint-shown",
    ] {
        std::fs::write(clone.join(file), "runtime").unwrap();
    }
    for file in [".bashrc", ".gitconfig", ".gitmodules"] {
        std::fs::write(clone.join(file), "").unwrap();
    }
    std::os::unix::fs::symlink(fx.root.join("absent-skills"), clone.join(".claude/skills"))
        .unwrap();
    let sessions = clone.join(".aida/sessions");
    // Exercise both the normal runtime symlink and a real local directory.
    if std::fs::symlink_metadata(&sessions).is_ok() {
        std::fs::remove_file(&sessions).unwrap();
    }
    std::os::unix::fs::symlink(fx.root.join("absent-sessions"), &sessions).unwrap();
    assert!(known(probe(&fx.main, &clone)).dirty.is_empty());
    std::fs::remove_file(&sessions).unwrap();
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("ended.toml"), "runtime lease").unwrap();
    assert!(known(probe(&fx.main, &clone)).dirty.is_empty());
    std::fs::write(sessions.join("precious-notes"), "keep this work").unwrap();
    let facts = known(probe(&fx.main, &clone));
    assert!(
        facts
            .dirty
            .iter()
            .any(|entry| entry.contains("precious-notes")),
        "{facts:?}"
    );
    std::fs::remove_file(sessions.join("precious-notes")).unwrap();
    assert!(known(probe(&fx.main, &clone)).dirty.is_empty());
}

/// A seat clone (lease `id`) whose one commit on `feat` was pushed to origin
/// by URL, after which origin's `feat` gained a commit (an update-branch
/// merge). Neither the clone nor main tracks origin's `feat`, so the plain
/// probe counts the seat commit as one origin lacks.
fn ancestor_of_origin_seat(fx: &Fixture, name: &str, id: &str) -> PathBuf {
    let clone = seat(fx, name, id);
    seat_commit(&clone, "work.txt");
    let origin = fx.origin.to_str().unwrap();
    seat_git(&clone, &["push", "-q", origin, "feat:refs/heads/feat"]);
    let other = fx.root.join(format!("{name}-other"));
    seat_git(
        &fx.root,
        &["clone", "-q", "-b", "feat", origin, other.to_str().unwrap()],
    );
    seat_git(
        &other,
        &["commit", "-q", "--allow-empty", "-m", "merge main"],
    );
    seat_git(&other, &["push", "-q", "origin", "feat"]);
    // The precondition is that neither the clone nor main tracks origin's
    // branch: with a tracking ref at the seat's tip the probe would count
    // nothing whatever the ancestor rule did. Whether the push leaves one
    // depends on the git version (CI's did), so remove it rather than assume.
    for dir in [&clone, &fx.main] {
        if ref_exists(dir, "refs/remotes/origin/feat") {
            git_ok(dir, &["update-ref", "-d", "refs/remotes/origin/feat"]);
        }
        assert!(!ref_exists(dir, "refs/remotes/origin/feat"));
    }
    assert_eq!(known(probe(&fx.main, &clone)).unpushed, 1);
    clone
}

/// BUG-051: the lease classifier (reap, status and the dormant-lease checks
/// read clones the same way) applies session end's ancestor-of-origin rule:
/// the clone reads clean, while a seat commit origin lacks still counts.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.ac79099f | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_051_bwrap_lease_classifier_counts_an_ancestor_of_origin_as_pushed() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    aida_core::seat_clone_detect::note_host_main(&fx.main);
    // trace:TASK-2032 | ai:claude
    let _launcher = crate::seat_clone::LauncherMainPin::new(&fx.main);
    let id = "c0ffee000053";
    let clone = ancestor_of_origin_seat(&fx, "bug051c", id);
    let lease = crate::list_leases(&fx.main)
        .into_iter()
        .find(|lease| lease.id == id)
        .expect("clone lease");
    let entries = crate::leases::lease_tree_dirty_entries(&lease);
    assert!(entries.is_empty(), "{entries:?}");
    assert!(ref_exists(&fx.main, "refs/remotes/origin/feat"));

    seat_commit(&clone, "more.txt");
    let entries = crate::leases::lease_tree_dirty_entries(&lease);
    assert_eq!(
        entries,
        vec!["1 commit(s) that origin does not have".to_string()]
    );
}

/// BUG-051: the ref-tips probe output splits into ref tips and the candidate
/// commits origin lacks, so a seat commit on top of one main reaches leaves
/// that one excused; output without the separator is all ref tips.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[test]
fn bug_051_split_tips_separates_ref_tips_from_candidates() {
    let split = crate::seat_clone::split_tips;
    assert_eq!(split("a\nb\n--\nc\nd\n"), (vec!["a", "b"], vec!["c", "d"]));
    assert_eq!(split("a\n--\n"), (vec!["a"], vec![]));
    assert_eq!(split("a\nb\n"), (vec!["a", "b"], vec![]));
    assert_eq!(split(""), (vec![], vec![]));
}

/// BUG-051: the refresh fetch never runs without budget, or for a branch name
/// git would not accept.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.ac79099f | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[test]
fn bug_051_refresh_origin_branch_needs_budget_and_a_valid_branch() {
    let fx = fixture();
    let refresh = crate::seat_clone::refresh_origin_branch;
    let budget = std::time::Duration::from_secs(5);
    assert!(!refresh(&fx.main, "main", std::time::Duration::ZERO));
    assert!(!refresh(&fx.main, "", budget));
    assert!(!refresh(&fx.main, "-x", budget));
    assert!(!refresh(&fx.main, "a..b", budget));
    // origin's `main` is already tracked at the same commit: nothing moved.
    assert!(!refresh(&fx.main, "main", budget));
    git_ok(&fx.main, &["update-ref", "-d", "refs/remotes/origin/main"]);
    assert!(refresh(&fx.main, "main", budget));
    assert!(ref_exists(&fx.main, "refs/remotes/origin/main"));
}

/// BUG-051: a seat branch published by URL (no tracking ref in the clone or
/// main), whose origin copy then gained a commit (an update-branch merge), is
/// pushed: session end, without `--force`, removes the clone. The session's
/// runtime links and build output do not hold it either.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.ac79099f | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.Tests | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_051_bwrap_session_end_ends_a_clone_whose_branch_is_an_ancestor_of_origin() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    // Supply writer admission for the fixture mailbox independently of host processes.
    // trace:TASK-3133 | ai:codex
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee000051";
    let clone = ancestor_of_origin_seat(&fx, "bug051a", id);

    std::os::unix::fs::symlink(&fx.main, clone.join(".aida-store")).unwrap();
    std::fs::create_dir_all(clone.join(".aida/agents")).unwrap();
    std::fs::write(clone.join(".aida/agents/claude.json"), "{}").unwrap();
    std::fs::write(clone.join(".aida/cache.db"), "db").unwrap();
    std::fs::create_dir_all(clone.join("target/debug")).unwrap();
    std::fs::write(clone.join("target/debug/aida"), "bin").unwrap();

    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    end_session(id, false).unwrap();
    assert!(!clone.exists());
    assert!(!crate::lease_path(&fx.main, id).exists());
    assert!(!fx
        .main
        .join(".aida/salvage")
        .join(clone.file_name().unwrap())
        .exists());
}

/// BUG-2415: a seat that pushed with an explicit refspec under a name other
/// than its lease branch (`HEAD:refs/heads/<other>`) left no tracking ref in
/// the clone or main, so the refresh fetch of the lease branch finds nothing.
/// The probe now asks origin for its real branch tips: the pushed commit is on
/// origin and session end, without `--force`, removes the clone. A commit
/// origin lacks still counts.
// trace:BUG-2415 | ai:claude
// trace:BUG-2630 | ai:codex
// trace:BUG-2676 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2415_bwrap_session_end_ends_a_clone_pushed_by_explicit_refspec() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    // Keep unrelated host mail writers outside this clone-publication fixture.
    // trace:BUG-2630 | ai:codex
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    std::env::set_current_dir(&fx.main).unwrap();
    let id = "c0ffee002415";
    let clone = seat(&fx, "bug2415", id);
    let lease = crate::lease_path(&fx.main, id);
    let pin = pin_ref(&clone).unwrap();
    seat_commit(&clone, "work.txt");
    let origin = fx.origin.to_str().unwrap();
    seat_git(
        &clone,
        &["push", "-q", origin, "HEAD:refs/heads/published-elsewhere"],
    );
    for dir in [&clone, &fx.main] {
        for tracking in [
            "refs/remotes/origin/feat",
            "refs/remotes/origin/published-elsewhere",
        ] {
            if ref_exists(dir, tracking) {
                git_ok(dir, &["update-ref", "-d", tracking]);
            }
        }
    }
    assert_eq!(known(probe(&fx.main, &clone)).unpushed, 1);
    let counted = |clone: &Path| {
        known(crate::seat_clone::probe_counting_origin(
            &fx.main,
            clone,
            Some("feat"),
            &[],
            None,
        ))
        .unpushed
    };
    assert_eq!(counted(&clone), 0, "the pushed commit is on origin");

    seat_commit(&clone, "more.txt");
    assert_eq!(counted(&clone), 1, "a commit origin lacks still counts");

    // The local origin is the only publication evidence in this fixture.
    // Session end also probes merged PR heads via gh on PATH.
    let bin = fx.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    crate::test_exec::write_executable(&bin.join("gh"), "#!/bin/sh\nexit 1\n");
    let environment = aida_core::exec_context::Environment::capture();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(environment.get("PATH").unwrap())),
    )
    .unwrap();
    let mut ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    ambient.set_key("PATH", &path);
    let refusal = end_session(id, false).unwrap_err();
    assert!(
        format!("{refusal:#}")
            .contains("holds 1 commit(s) reachable from HEAD or local branches that no remote has"),
        "{refusal:#}"
    );
    assert!(clone.exists() && lease.exists() && ref_exists(&fx.main, &pin));

    seat_git(
        &clone,
        &["push", "-q", origin, "HEAD:refs/heads/published-elsewhere"],
    );

    end_session(id, false).unwrap();
    assert!(!clone.exists());
    assert!(!lease.exists());
    assert!(!ref_exists(&fx.main, &pin));
}

// trace:TASK-4193 | ai:codex
#[test]
fn task_4193_bwrap_oversized_origin_advertisement_retains_seat() {
    use crate::session_reap::{classify_clone_reap, ReapVerdict};
    use std::io::{BufWriter, Seek, Write};
    use std::process::Stdio;
    use std::time::Duration;

    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "oversized-advertisement", "c0ffee004193");
    seat_commit(&clone, "work.txt");
    let head = git_ok(&clone, &["rev-parse", "HEAD"]);
    seat_git(
        &clone,
        &[
            "push",
            "-q",
            fx.origin.to_str().unwrap(),
            "HEAD:refs/heads/000-published",
        ],
    );
    let published = "refs/heads/000-published";
    for dir in [&clone, &fx.main] {
        git_ok(
            dir,
            &["update-ref", "-d", "refs/remotes/origin/000-published"],
        );
    }
    let ordinary_count = || known(probe(&fx.main, &clone)).unpushed;
    let advertisement = || {
        let fixture_cap = 2 * ORIGIN_ADVERTISEMENT_CAP;
        let crate::BoundedCommandOutput::Completed(output) =
            crate::command_output_with_timeout_capped(
                origin_read_command(&fx.main, ORIGIN_HEADS_ARGS),
                Duration::from_secs(20),
                fixture_cap,
            )
        else {
            panic!("fixture ls-remote did not complete");
        };
        assert!(
            output.status.success(),
            "ls-remote failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = output.stdout.len() as u64;
        assert!(
            bytes <= fixture_cap,
            "fixture ls-remote stdout was truncated"
        );
        let advertised = std::str::from_utf8(&output.stdout).unwrap();
        let published_row = format!("{head}\t{published}");
        assert!(advertised.lines().any(|line| line == published_row));
        bytes
    };
    let classify = || {
        classify_clone_reap(
            || probe_observing_origin(&fx.main, &clone, &[]),
            "feat",
            true,
            true,
            || true,
        )
    };
    assert_eq!(ordinary_count(), 1);
    assert!(advertisement() <= ORIGIN_ADVERTISEMENT_CAP);
    let verdict = classify();
    assert!(matches!(verdict, ReapVerdict::Reap(_)), "{verdict:?}");

    // Long refs to the same tip cross the byte cap with only two distinct OIDs.
    let prefix = "x".repeat(240) + "/";
    let prefix = prefix.repeat(4);
    let mut refs = BufWriter::new(tempfile::tempfile().unwrap());
    for n in 0..9_000 {
        writeln!(refs, "create refs/heads/extra/{prefix}{n:05} {head}").unwrap();
    }
    let mut refs = refs.into_inner().unwrap();
    refs.rewind().unwrap();
    let output = crate::test_git::git_command()
        .arg("-C")
        .arg(&fx.origin)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::from(refs))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "update-ref failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Keep the live probe from opening thousands of loose refs on a busy runner.
    git_ok(&fx.origin, &["pack-refs", "--all", "--prune"]);
    let bytes = advertisement();
    assert!(bytes > ORIGIN_ADVERTISEMENT_CAP, "advertised {bytes} bytes");
    assert_eq!(ordinary_count(), 1);
    let verdict = classify();
    assert!(
        matches!(&verdict, ReapVerdict::Skip(reason) if reason.contains("holds 1 commit(s)")),
        "{verdict:?}"
    );
}

// trace:TASK-4193 | ai:codex
#[test]
fn task_4193_origin_capture_stops_at_cap_plus_one() {
    use std::process::Command;
    use std::time::Duration;

    let mut cmd = Command::new("head");
    cmd.args([
        "-c",
        &(2 * ORIGIN_ADVERTISEMENT_CAP).to_string(),
        "/dev/zero",
    ]);
    let crate::BoundedCommandOutput::Completed(output) =
        capture_origin_advertisement(cmd, Duration::from_secs(20))
    else {
        panic!("oversized origin capture did not complete");
    };
    assert_eq!(output.stdout.len() as u64, ORIGIN_ADVERTISEMENT_CAP + 1);
}

// trace:TASK-4193 | ai:codex
#[cfg(unix)]
#[test]
fn task_4193_successful_origin_output_rejects_overflow_on_either_stream() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    let limit = ORIGIN_ADVERTISEMENT_CAP as usize;
    let oid = "a".repeat(40);
    let mut output = Output {
        status: ExitStatus::from_raw(0),
        stdout: format!("{oid}\trefs/heads/main\n").into_bytes(),
        stderr: vec![b'x'; limit],
    };
    assert_eq!(parse_origin_oids(&output, ORIGIN_HEADS_CAP), [oid.clone()]);
    output.stderr.push(b'x');
    assert!(
        parse_origin_oids(&output, ORIGIN_HEADS_CAP).is_empty(),
        "successful ls-remote with valid stdout credited an OID despite oversized stderr"
    );

    output.stderr.clear();
    output.stdout.resize(limit, b'\n');
    assert_eq!(parse_origin_oids(&output, ORIGIN_HEADS_CAP), [oid]);
    output.stdout.push(b'\n');
    assert!(
        parse_origin_oids(&output, ORIGIN_HEADS_CAP).is_empty(),
        "successful ls-remote credited an OID despite oversized stdout"
    );
}

/// BUG-051: an untracked file refuses session end, and the refusal names it.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.ac225260 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051.Tests | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_051_bwrap_session_end_refusal_names_the_untracked_file() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee000052";
    let clone = seat(&fx, "bug051b", id);
    std::fs::write(clone.join("scratch-notes.txt"), "draft\n").unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let refused = format!("{:#}", end_session(id, false).unwrap_err());
    assert!(
        refused.contains("untracked: scratch-notes.txt"),
        "{refused}"
    );
    assert!(clone.exists());
    assert!(crate::lease_path(&fx.main, id).exists());
}

/// BUG-049 (ruling 3): the real seat-clone teardown removes the clone's
/// Claude Code trust entry when pre-trust is on, and (ruling 1) leaves
/// `~/.claude.json` byte-identical when it is off.
// trace:BUG-B6B1278890774EF993D2EBC327862470-049.ac15c23c | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_b6b_049_bwrap_destroy_drops_the_clone_trust_entry_only_when_on() {
    if !bwrap_live() {
        return;
    }
    use crate::claude_trust::{ensure_seat_trusted_in, TrustWrite, ENV_OVERRIDE};
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let home = crate::home_dir().expect("hermetic test home");
    let read_projects = || -> serde_json::Value {
        std::fs::read_to_string(home.join(".claude.json"))
            .ok()
            .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
            .map(|v| v["projects"].clone())
            .unwrap_or(serde_json::Value::Null)
    };

    // On: the entry written at launch goes with the clone.
    let on = seat(&fx, "trust-on", "c0ffee000491");
    let key = on.to_string_lossy().into_owned();
    {
        let _env = crate::test_env::EnvVarsGuard::apply(&[(ENV_OVERRIDE, Some("1"))]);
        assert!(matches!(
            ensure_seat_trusted_in(&home, &fx.main, &on).unwrap(),
            TrustWrite::Written(_) | TrustWrite::AlreadyTrusted(_)
        ));
        assert!(read_projects().get(&key).is_some());
        let removed = destroy(&fx.main, &on, DestroyMode::SalvageUnshipped, None).unwrap();
        assert!(matches!(removed, Destroyed::Removed { .. }), "{removed:?}");
    }
    assert!(!on.exists());
    assert!(
        read_projects().get(&key).is_none(),
        "entry outlived the clone"
    );

    // Off: teardown never touches the file, even for a seat with an entry.
    let off = seat(&fx, "trust-off", "c0ffee000492");
    let off_key = off.to_string_lossy().into_owned();
    {
        let _env = crate::test_env::EnvVarsGuard::apply(&[(ENV_OVERRIDE, Some("1"))]);
        ensure_seat_trusted_in(&home, &fx.main, &off).unwrap();
    }
    let before = std::fs::read(home.join(".claude.json")).unwrap();
    {
        let _env = crate::test_env::EnvVarsGuard::apply(&[(ENV_OVERRIDE, Some("0"))]);
        let removed = destroy(&fx.main, &off, DestroyMode::SalvageUnshipped, None).unwrap();
        assert!(matches!(removed, Destroyed::Removed { .. }), "{removed:?}");
        assert_eq!(std::fs::read(home.join(".claude.json")).unwrap(), before);
    }
    assert!(read_projects().get(&off_key).is_some());
}

// Exercise the actual sandbox script with real git, logging child invocations
// without mutating this test process's PATH. Includes missing objects and a blob
// so the batch must not turn either into evidence that work is already shipped.
// trace:BUG-2384 | ai:codex
#[cfg(unix)]
#[test]
fn bug_2384_large_shipped_set_uses_one_batch_per_clone() {
    let temp = tempfile::tempdir().unwrap();
    let seed = temp.path().join("seed");
    std::fs::create_dir(&seed).unwrap();
    seat_git(&seed, &["init", "-q", "-b", "main"]);
    seat_git(&seed, &["config", "user.name", "Test"]);
    seat_git(&seed, &["config", "user.email", "test@example.com"]);
    std::fs::write(seed.join("file"), "base\n").unwrap();
    seat_git(&seed, &["add", "."]);
    seat_git(&seed, &["commit", "-qm", "base"]);
    let base = seat_git(&seed, &["rev-parse", "HEAD"]);
    std::fs::write(seed.join("file"), "unshipped\n").unwrap();
    seat_git(&seed, &["commit", "-qam", "unshipped"]);
    let head = seat_git(&seed, &["rev-parse", "HEAD"]);
    let blob = seat_git(&seed, &["rev-parse", "HEAD:file"]);
    let bin = temp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let real_git = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(real_git.status.success());
    let wrapper = bin.join("git");
    crate::test_exec::write_executable(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_TEST_CALLS\"\nexec \"$GIT_TEST_REAL\" \"$@\"\n",
    );
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&inherited)))
        .unwrap();
    let calls = temp.path().join("calls");
    let mut shipped: Vec<String> = (1..=6400).map(|i| format!("{i:040x}")).collect();
    shipped.extend([base.trim().to_string(), blob.trim().to_string()]);
    for index in 0..25 {
        let clone = temp.path().join(format!("clone-{index}"));
        seat_git(
            temp.path(),
            &[
                "clone",
                "-q",
                seed.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        // Its origin has only the pinned base: the last commit must be kept.
        seat_git(
            &clone,
            &["update-ref", "refs/remotes/origin/main", base.trim()],
        );
        let run = |ids: &[String]| {
            let out = std::process::Command::new("sh")
                .current_dir(&clone)
                .args(["-c", UNPUSHED_COUNT_SCRIPT, "aida-seat-unpushed", ""])
                .args(ids)
                .env("PATH", &path)
                .env("GIT_TEST_CALLS", &calls)
                .env(
                    "GIT_TEST_REAL",
                    String::from_utf8_lossy(&real_git.stdout).trim(),
                )
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_unpushed_count(&String::from_utf8(out.stdout).unwrap()).unwrap()
        };
        let (count, refs) = run(&shipped);
        assert_eq!(count, 1);
        assert!(refs.iter().any(|r| r.contains("refs/heads/main")));
        // A real shipped commit excuses its ancestors, without losing the
        // diagnostic on a later genuinely unshipped commit above it.
        let mut all_shipped = shipped.clone();
        all_shipped.push(head.trim().to_string());
        assert_eq!(run(&all_shipped), (0, vec![]));
    }
    let calls = std::fs::read_to_string(calls).unwrap();
    assert_eq!(
        calls.lines().filter(|l| l.starts_with("cat-file ")).count(),
        50
    );
    assert!(calls.lines().all(|l| !l.starts_with("cat-file -e")));
    assert!(
        calls.lines().count() < 25 * 20,
        "git invocation count must scale with refs, not shipped SHAs"
    );
}

// An elapsed budget is unknown evidence, never an empty/zero commit result.
// This exercises refusal before bwrap needs to be available on the host.
// trace:BUG-2384 | ai:codex
#[test]
fn bug_2384_expired_clone_scan_keeps_unknown_diagnostic() {
    let fx = fixture();
    let clone = seat(&fx, "expired-budget", "01bug2384expired");
    match probe_until(&fx.main, &clone, &[], Some(std::time::Instant::now())) {
        Probe::Unknown(why) => assert!(why.contains("deadline elapsed"), "{why}"),
        other => panic!("an elapsed budget must retain the clone: {other:?}"),
    }
}

// Outside ship cleanup (no worker scope, no env handoff) a probe keeps the
// caller's deadline, including "no deadline": doctor, seat destroy/list and
// salvage are not capped by the ship cleanup budget.
// trace:BUG-2384 | ai:claude
#[test]
fn bug_2384_probe_cap_is_scoped_to_ship_cleanup() {
    if std::env::var_os(SHIP_CLEANUP_PROBE_ENV).is_some() {
        return; // an outer ship cleanup scope; nothing to assert here
    }
    assert_eq!(ship_cleanup_cap(None), None);
    let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    assert_eq!(ship_cleanup_cap(Some(later)), Some(later));
}

// trace:BUG-2450 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bug_2966_remote_coverage_protects_host_only_side_branches() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "remote-coverage", "b2450c0ffee1");
    assert_eq!(
        remote_missing_commits(&fx.main, &clone, true, "").unwrap(),
        0
    );
    git_ok(&clone, &["checkout", "-q", "-b", "only-local"]);
    seat_commit(&clone, "precious.txt");
    git_ok(&clone, &["checkout", "-q", "feat"]);
    assert_eq!(
        remote_missing_commits(&fx.main, &clone, true, "").unwrap(),
        1
    );
    // Copy it to a host-local ref. Salvage accounting excuses this, but
    // teardown still needs a remote copy, independent of upstream config.
    git_ok(
        &fx.main,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "fetch",
            "-q",
            clone.to_str().unwrap(),
            "only-local:host-copy",
        ],
    );
    assert_eq!(
        remote_missing_commits(&fx.main, &clone, true, "").unwrap(),
        1
    );
    let oid = git_ok(&clone, &["rev-parse", "only-local"]);
    let lease = crate::list_leases(&fx.main).pop().unwrap();
    let guard = || crate::session_end::guard_remote_commits(&fx.main, &lease, false);
    let error = guard().unwrap_err().to_string();
    assert!(error.contains(oid.trim()), "missing commit ID: {error}");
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
            "host-copy:published-copy",
        ],
    );
    assert_eq!(
        remote_missing_commits(&fx.main, &clone, true, "").unwrap(),
        0
    );
    for n in 0..11 {
        seat_commit(&clone, &format!("local-{n}"));
    }
    let error = guard().unwrap_err().to_string();
    assert!(error.contains("holds 11 commit(s)"), "{error}");
    let end = error.find(" (only the first ten are listed)").unwrap();
    assert_eq!(error[..end].matches(", ").count(), 9, "{error}");
    // trace:BUG-2966 | ai:codex
    let sample = git_ok(&clone, &["rev-list", "--max-count=10", "HEAD"]);
    let sample = sample.lines().collect::<Vec<_>>().join(", ");
    for action in ["exit 1", "printf '0\\n'; exit 0"] {
        let path = bwrap_shim_path(&fx, &format!("*aida-remote-missing*--count*) {action};;"));
        let vars = [("PATH", Some(path.as_str()))];
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &vars);
        let error = guard().expect_err("an inconclusive recount must preserve the refusal");
        let error = error.to_string();
        assert!(error.contains("holds at least 10 commit(s)"), "{error}");
        assert!(
            error.contains(&format!(": {sample} (only the first ten are listed)")),
            "{error}"
        );
    }
    let path = failing_bwrap_shim_path(&fx, "aida-remote-missing");
    let vars = [("PATH", Some(path.as_str()))];
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &vars);
    let error = guard().expect_err("the failed coverage walk must refuse");
    assert!(error
        .to_string()
        .contains("cannot establish remote commit coverage"));
}

// trace:BUG-2966 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bug_2966_session_end_refuses_bad_coverage_ids() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    for boundary in ["initial", "refreshed"] {
        let fx = fixture();
        let id = "b2966c0ffee1";
        let clone = seat(&fx, "bad-coverage-ids", id);
        seat_commit(&clone, "unpublished");
        let head = git_ok(&clone, &["rev-parse", "HEAD"]);
        let marker = fx.root.join("sampled");
        let marker = marker.display();
        let action = if boundary == "initial" {
            // A successful empty refresh must never erase a malformed first sample.
            format!("[ -f '{marker}' ] && exit 0; touch '{marker}'; printf '1234\\n'; exit 0")
        } else {
            // The refreshed walk returns a full ID with the record terminator cut off.
            format!("if [ -f '{marker}' ]; then printf '%s' '{head}'; exit 0; fi; touch '{marker}'")
        };
        let path = bwrap_shim_path(
            &fx,
            &format!("*aida-remote-missing*--max-count=10*) {action};;"),
        );
        let vars = [("PATH", Some(path.as_str()))];
        let _ambient = crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &vars);
        let lease = crate::lease_path(&fx.main, id);
        let before = std::fs::read(&lease).unwrap();
        let error = end_session(id, false).unwrap_err().to_string();
        assert!(
            error.contains("cannot establish remote commit coverage"),
            "{boundary}: {error}"
        );
        assert!(
            error.contains("invalid remote-missing commit identities"),
            "{boundary}: {error}"
        );
        assert_eq!(std::fs::read(lease).unwrap(), before);
        assert_eq!(git_ok(&clone, &["rev-parse", "HEAD"]), head);
    }
}

// A hung sandbox cannot wedge explicit lease release. Preserve all seat data,
// and never run host git or repeat the failed sandbox during the cleanup tail.
// trace:BUG-2454 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug2454_hanging_sandbox_allows_explicit_lease_release() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let id = "b2454c0ffee1";
    let clone = seat(&fx, "hung-probe", id);
    let target = target_dir(&fx, &clone);
    std::fs::create_dir_all(&target).unwrap();
    let pin = pin_ref(&clone).unwrap();
    seat_commit(&clone, "precious.txt");
    let canary = fx.root.join("host-fsmonitor-ran");
    git_ok(
        &clone,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}; false", canary.display()),
        ],
    );
    let shim = fx.root.join("hung-bwrap");
    std::fs::create_dir_all(&shim).unwrap();
    let calls = fx.root.join("bwrap-calls");
    crate::test_exec::write_executable(
        &shim.join("bwrap"),
        format!(
            "#!/bin/sh\necho called >> '{}'\nexec sleep 30\n",
            calls.display()
        ),
    );
    let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap());
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        &fx.main,
        None,
        &[("PATH", Some(&path)), (SHIP_CLEANUP_PROBE_ENV, Some("1"))],
    );
    let end = |force, discard| {
        crate::session_end::session_end_with_discard_unpushed(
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
            false,
            false,
            discard,
        )
    };
    for (force, discard) in [(false, false), (true, false), (false, true)] {
        let err = format!("{:#}", end(force, discard).unwrap_err());
        assert!(
            err.contains("submodule evidence") && err.contains("did not finish"),
            "{err}"
        );
        assert!(err.contains("--force --discard-unpushed"), "{err}");
        assert!(clone.exists() && target.exists() && ref_exists(&fx.main, &pin));
        assert!(crate::lease_path(&fx.main, id).exists());
    }
    end(true, true).unwrap();
    assert!(!crate::lease_path(&fx.main, id).exists());
    assert!(clone.join("precious.txt").exists());
    assert!(target.exists() && ref_exists(&fx.main, &pin));
    assert!(
        !canary.exists(),
        "host git must never inspect the unreadable clone"
    );
    assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 4);
}

fn fixture_pr_history(fx: &Fixture) -> crate::test_env::AmbientGuard {
    std::fs::write(fx.main.join(".aida/test-pr-history"), "[]").unwrap();
    let shims = fx.root.join("shims");
    std::fs::create_dir_all(&shims).unwrap();
    crate::test_exec::write_executable(
        &shims.join("gh"),
        r#"#!/bin/sh
[ "$1" = --version ] && exit 0
case " $* " in *' --head feat '*) ;; *) exit 1;; esac
case "$*" in
  *'--state all'*) cat .aida/test-pr-history ;;
  *headRefOid*) exit 0 ;;
  *'--state merged'*) printf '2473\tFinished work\thttps://github.com/test/repo/pull/2473\tfeat\n' ;;
  *) exit 1 ;;
esac
"#,
    );
    let environment = aida_core::exec_context::Environment::capture();
    let path = format!("{}:{}", shims.display(), environment.var("PATH").unwrap());
    crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))])
}

/// A legacy MCP claim must inspect the physical clone through the sandbox,
/// even when it omitted the branch and tree_kind. A clean published clone is
/// not salvageable; the existing completion/merge gates still decide reap.
// trace:BUG-2473 | ai:codex
#[test]
fn bug_2473_bwrap_clean_pushed_clone_is_not_salvageable_and_passes_reap_gates() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "hygiene", "c0ffee002473");
    seat_commit(&clone, "published.txt");
    // Both commit activity and dirty-file activity must be old: a fresh
    // commit intentionally suppresses salvage even for a dead process.
    // trace:BUG-2627 | ai:codex
    git_ok(
        &clone,
        &[
            "-c",
            "user.email=seat@example.com",
            "-c",
            "user.name=Seat",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "--amend",
            "--no-edit",
            "--date=2000-01-01T00:00:00Z",
        ],
    );
    seat_git(&clone, &["push", "-q", "origin", "feat"]);
    // Include another local branch to exercise all-branch remote coverage.
    git_ok(&clone, &["branch", "also-published"]);
    seat_git(&clone, &["push", "-q", "origin", "also-published"]);
    let mut lease = crate::list_leases(&fx.main).remove(0);
    lease.tree_kind = TreeKind::Worktree;
    lease.branch.clear();
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    lease.active_pid = Some(999_999_999);
    std::fs::write(clone.join(".gitmodules"), "").unwrap();
    std::fs::create_dir_all(clone.join("target")).unwrap();
    std::fs::write(clone.join("target/output"), "cache").unwrap();
    // Shared store edits are not this seat's work. trace:BUG-2627 | ai:codex
    let shared = fx.root.join("shared-store");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("pending.yaml"), "pending host write").unwrap();
    std::os::unix::fs::symlink(&shared, clone.join(".aida-store")).unwrap();
    let inspect = || crate::dispatch_health_ps::probe_worktree_from(&fx.main, &clone);
    let snapshot = inspect();
    assert!(snapshot.error.is_none(), "{snapshot:?}");
    assert!(!snapshot.dirty, "{snapshot:?}");
    assert_eq!(snapshot.branch.as_deref(), Some("feat"));
    assert_eq!(snapshot.last_commit_subject.as_deref(), Some("seat work"));
    assert!(snapshot.head_commit_age_secs.unwrap() >= 24 * 3600);
    crate::session_end::guard_remote_commits(&fx.main, &lease, false).unwrap();
    let rows = crate::ps_integrate::build_running_work(
        &[],
        &[lease.clone()],
        &[],
        chrono::Utc::now(),
        |_| inspect(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| crate::ps_integrate::MailIdentityStatus::Unknown,
        |_, _| crate::ps_integrate::SeatActivity::Unknown,
    )
    .0;
    let dispatch = rows[0].dispatch.as_ref().unwrap();
    assert_ne!(
        dispatch.state,
        crate::dispatch_health_ps::DispatchState::Salvageable
    );
    let hint = dispatch.hint.as_deref().unwrap_or_default();
    assert!(!hint.contains("branch ,"), "{hint}");
    assert!(!hint.contains("(no commits yet)"), "{hint}");
    // Exercise the exact scan hygiene calls, with the legacy lease persisted.
    // A finished spec and merged PR are real fixture inputs, not classifier flags.
    use aida_core::DatabaseBackend;
    let store = fx.main.join(".aida-store");
    std::fs::create_dir_all(&store).unwrap();
    aida_core::git_ops::init(&store).unwrap();
    aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
    let backend = crate::test_env::home_fixture_backend(&store).unwrap();
    let mut req = aida_core::Requirement::new("Finished work".into(), "body".into());
    req.spec_id = Some(lease.scope.clone());
    req.status = aida_core::RequirementStatus::Completed;
    backend.add_requirement(req).unwrap();
    std::fs::write(
        fx.main.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    let legacy = toml::to_string_pretty(&lease)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("tree_kind ="))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(crate::lease_path(&fx.main, &lease.id), legacy).unwrap();
    let persisted = crate::list_leases(&fx.main).remove(0);
    assert_eq!(persisted.tree_kind, TreeKind::Worktree);
    assert!(persisted.branch.is_empty());
    let _ambient = fixture_pr_history(&fx);
    let history = fx.main.join(".aida/test-pr-history");
    let head = git_ok(&clone, &["rev-parse", "HEAD"]);
    let pr = |state, sha: &str, fork| {
        serde_json::json!([{
            "state": state, "headRefName": "feat", "headRefOid": sha, "isCrossRepository": fork
        }])
        .to_string()
    };
    std::fs::write(&history, pr("OPEN", &head, false)).unwrap();
    // Simulate host-mediated publication without seat tracking refs.
    // trace:TASK-3902 | ai:codex
    let tracking = "refs/remotes/origin/feat";
    for reference in [tracking, "refs/remotes/origin/also-published"] {
        git_ok(&clone, &["update-ref", "-d", reference]);
    }
    assert_eq!(known(probe(&fx.main, &clone)).unpushed, 1);
    let refs = || git_ok(&fx.main, &["for-each-ref", "refs/remotes/origin/"]);
    let before_scan = refs();
    let report = crate::session_reap::scan_reapable(&fx.main);
    assert_eq!(refs(), before_scan, "reap scan updated host tracking refs");
    git_ok(&clone, &["update-ref", tracking, &head]);
    let row = report
        .reapable
        .iter()
        .find(|row| row.session == lease.id)
        .unwrap_or_else(|| panic!("legacy clone must be reapable: {report:?}"));
    assert_eq!(row.branch, "feat");
    assert!(row.branch_tip.is_some());

    // Exercise the production collector, not a manually assembled outcome.
    // The clean, published dead lease remains reapable and needs no salvage.
    // trace:BUG-2627 | ai:codex
    let mut outcome = crate::session_hygiene::HygieneOutcome::default();
    outcome.salvageable =
        crate::session_hygiene::salvage_candidates(&fx.main, &mut outcome.unknown);
    assert!(outcome.salvageable.is_empty(), "{outcome:?}");
    assert!(outcome.unknown.is_empty(), "{outcome:?}");
    assert!(crate::session_hygiene::keep_items(&outcome, 24).is_empty());

    // trace:STORY-3059 | ai:codex
    // Missing exact-tip history cannot authorize reap through the historical merge.
    std::fs::write(&history, "invalid").unwrap();
    let unknown = crate::session_reap::scan_reapable(&fx.main);
    assert!(unknown.reapable.is_empty());
    assert!(unknown
        .skipped
        .iter()
        .any(|r| r.session == lease.id && r.reason.contains("could not verify PR history")));
    let reap_saved =
        || crate::session_reap::reap_one(&fx.main, &persisted, row.branch_tip.as_deref());
    assert!(reap_saved().contains("could not verify PR history"));
    std::fs::write(&history, pr("CLOSED", "", false)).unwrap();
    assert!(reap_saved().contains("could not verify PR history"));
    // The forge row's number is carried into the recovery hint.
    // trace:STORY-3059 | ai:claude
    let mut closed: serde_json::Value = serde_json::from_str(&pr("CLOSED", &head, false)).unwrap();
    closed[0]["number"] = 4570.into();
    std::fs::write(&history, closed.to_string()).unwrap();
    let snapshot = || {
        // Archive the entire fixture including loose/packed refs, index, files and alternate.
        assert!(clone.join(".git/objects/info/alternates").is_file());
        let archive = std::process::Command::new("tar")
            .current_dir(&clone)
            .args(["--sort=name", "--format=gnu", "-cf", "-", "."])
            .output()
            .unwrap();
        assert!(archive.status.success());
        archive.stdout
    };
    let before = snapshot();
    assert!(reap_saved().contains("recoverable"));
    let dry = crate::session_reap::scan_reapable(&fx.main);
    assert!(dry.reapable.is_empty());
    assert!(snapshot() == before, "hygiene changed the seat clone");
    let (real, scan) = crate::session_reap::reap_quiet_with_report(&fx.main);
    assert!(scan.clone_cache_names.contains(clone.file_name().unwrap()));
    assert!(real.leases.is_empty());
    let report_line = |rows, dry_run| {
        let outcome = crate::session_hygiene::HygieneOutcome {
            scan_skipped: rows,
            ..Default::default()
        };
        crate::session_hygiene::render_summary(&outcome, dry_run)
            .lines()
            .find(|line| line.contains(&lease.id) && line.contains("recoverable"))
            .expect("missing recovery hint")
            .to_owned()
    };
    let hint = report_line(dry.skipped, true);
    assert!(hint.contains("(published)"));
    assert!(
        hint.contains("PR #4570 closed unmerged on branch `feat`"),
        "{hint}"
    );
    assert!(hint.contains(&format!("BUG-2755 / `aida session show {}`", lease.id)));
    crate::session_misc::session_show(Some(&lease.id), false).unwrap();
    let caches = fx.main.join("target/worktrees");
    let retained = caches.join(clone.file_name().unwrap());
    let orphan = caches.join("unrelated-orphan");
    std::fs::create_dir_all(&retained).unwrap();
    std::fs::create_dir_all(&orphan).unwrap();
    crate::session_hygiene::run(&crate::session_hygiene::HygieneOptions {
        dry_run: false,
        idle_hours: 0,
    })
    .unwrap();
    assert!(retained.is_dir() && !orphan.exists());
    for args in [
        vec!["update-ref", "refs/heads/feat", "main"],
        vec!["update-ref", "-d", "refs/heads/feat"],
    ] {
        git_ok(&fx.origin, &args);
        assert_eq!(git_ok(&clone, &["rev-parse", "origin/feat"]), head);
        let scan = crate::session_reap::scan_reapable(&fx.main);
        assert!(report_line(scan.skipped, true).contains("publication unverified"));
    }
    git_ok(&fx.origin, &["update-ref", "refs/heads/feat", &head]);
    assert_eq!(report_line(scan.skipped, false), hint);
    assert!(snapshot() == before, "hygiene changed the seat clone");
    assert!(crate::lease_path(&fx.main, &lease.id).is_file());

    // Leave real dirt in place while collection gathers and re-probes the
    // persisted dead lease. Age the file so the normal 24h route is exercised.
    let unfinished = clone.join("unfinished.txt");
    std::fs::write(&unfinished, "seat work").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 3600);
    std::fs::File::open(&unfinished)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let mut outcome = crate::session_hygiene::HygieneOutcome::default();
    outcome.salvageable =
        crate::session_hygiene::salvage_candidates(&fx.main, &mut outcome.unknown);
    assert!(outcome.unknown.is_empty(), "{outcome:?}");
    assert_eq!(outcome.salvageable.len(), 1, "{outcome:?}");
    assert_eq!(outcome.salvageable[0].worktree, clone);
    assert_eq!(outcome.salvageable[0].session, "c0ffee00");
    assert!(outcome.salvageable[0].idle_secs.unwrap() >= 24 * 3600);
    let items = crate::session_hygiene::keep_items(&outcome, 24);
    assert_eq!(items.len(), 1, "{items:?}");
    let line = crate::session_hygiene::route_line(&items);
    assert!(line.contains("salvageable work"), "{line}");
    assert!(!line.contains("dirty state unknown"), "{line}");
    assert!(line.contains("salvage-commit"), "{line}");
    assert!(
        unfinished.exists(),
        "collection must preserve uncommitted work"
    );
    std::fs::remove_file(unfinished).unwrap();

    // An extra unpublished branch must still stop the session-end guard.
    git_ok(&clone, &["checkout", "-q", "-b", "unpublished"]);
    seat_commit(&clone, "local.txt");
    git_ok(&clone, &["checkout", "-q", "feat"]);
    let lease = crate::list_leases(&fx.main).remove(0);
    assert!(crate::session_end::guard_remote_commits(&fx.main, &lease, false).is_err());
    let report = crate::session_reap::scan_reapable(&fx.main);
    assert!(
        report.reapable.is_empty(),
        "unpublished work must stay: {report:?}"
    );
    std::fs::write(clone.join("published.txt"), "unsaved change\n").unwrap();
    let dirty = inspect();
    assert!(dirty.error.is_none(), "{dirty:?}");
    assert!(dirty.dirty, "{dirty:?}");
    let hint = crate::dispatch_health_ps::next_command_hint_with_untracked(
        crate::dispatch_health_ps::DispatchState::Salvageable,
        &clone,
        dirty.branch.as_deref().unwrap(),
        dirty.last_commit_subject.as_deref(),
        "lease-id",
        None,
        false,
        false,
    )
    .unwrap();
    assert!(hint.contains("branch feat"), "{hint}");
    assert!(hint.contains("seat work"), "{hint}");
    // The execution entry point must select the clone path too. Without a
    // pinned scan HEAD it refuses before mail retention or any removal.
    let outcome = crate::session_reap::reap_one(&fx.main, &lease, None);
    assert!(
        outcome.contains("scan recorded no HEAD for the seat clone"),
        "{outcome}"
    );
    assert!(clone.exists());
    assert!(!crate::list_leases(&fx.main).is_empty());
    git_ok(&clone, &["restore", "published.txt"]);
    git_ok(&clone, &["branch", "-D", "unpublished"]);
    let parent = git_ok(&clone, &["rev-parse", "HEAD^"]);
    for evidence in [
        pr("CLOSED", &parent, false),
        pr("CLOSED", &head, true),
        pr("MERGED", &head, false),
    ] {
        std::fs::write(&history, evidence).unwrap();
        assert_eq!(
            crate::session_reap::scan_reapable(&fx.main).reapable.len(),
            1
        );
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    // Actual teardown also needs the independently verified host/mail binding.
    write_clone_lease(&fx.main, &clone, &lease.id);
    let verified = crate::list_leases(&fx.main).remove(0);
    let removed = crate::session_reap::reap_one(&fx.main, &verified, Some(&head));
    assert!(removed.starts_with("reaped"), "{removed}");
    assert!(!clone.exists());
}

/// A broken clone is unknown, and the guard's ordinary Display carries the
/// underlying error rather than hiding it behind an anyhow context boundary.
// trace:BUG-2473 | ai:codex
#[test]
fn bug_2473_unreadable_clone_keeps_diagnostic_and_never_claims_dirt() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "hygiene-broken", "c0ffee002474");
    std::fs::rename(clone.join(".git"), clone.join("saved-git")).unwrap();
    let inspect = crate::dispatch_health_ps::probe_worktree_from(&fx.main, &clone);
    assert!(inspect
        .error
        .as_deref()
        .unwrap()
        .contains("not a real directory"));
    assert!(!inspect.dirty);
    // Persist dead-process evidence, then use exactly the collector hygiene
    // invokes so dropping unknown rows cannot leave this regression green.
    // trace:BUG-2627 | ai:codex
    let mut lease = crate::list_leases(&fx.main).remove(0);
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    lease.active_pid = Some(999_999_999);
    std::fs::write(
        crate::lease_path(&fx.main, &lease.id),
        toml::to_string_pretty(&lease).unwrap(),
    )
    .unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let mut outcome = crate::session_hygiene::HygieneOutcome::default();
    outcome.salvageable =
        crate::session_hygiene::salvage_candidates(&fx.main, &mut outcome.unknown);
    assert!(outcome.salvageable.is_empty(), "{outcome:?}");
    assert_eq!(outcome.unknown.len(), 1, "{outcome:?}");
    let items = crate::session_hygiene::keep_items(&outcome, 24);
    assert_eq!(items.len(), 1, "{items:?}");
    let line = crate::session_hygiene::route_line(&items);
    assert!(line.contains("dirty state unknown:"), "{line}");
    assert!(line.contains("not a real directory"), "{line}");
    assert!(line.contains("c0ffee00"), "{line}");
    assert!(line.contains(&clone.display().to_string()), "{line}");
    assert!(!line.contains("salvage"), "{line}");
    assert!(!line.contains("commit"), "{line}");

    let rows = crate::ps_integrate::build_running_work(
        &[],
        &[lease.clone()],
        &[],
        chrono::Utc::now(),
        |_| inspect.clone(),
        |_| None,
        |_| None,
        |_| None,
        |_| None,
        |_| crate::ps_integrate::MailIdentityStatus::Unknown,
        |_, _| crate::ps_integrate::SeatActivity::Unknown,
    )
    .0;
    let dispatch = rows[0].dispatch.as_ref().unwrap();
    assert_eq!(
        dispatch.state,
        crate::dispatch_health_ps::DispatchState::Unknown
    );
    let hint = dispatch.hint.as_deref().unwrap();
    assert!(hint.contains("not a real directory"), "{hint}");
    assert!(!hint.contains("salvage-commit"), "{hint}");
    let error = crate::session_end::guard_remote_commits(&fx.main, &lease, false).unwrap_err();
    assert_eq!(error.chain().count(), 1, "{error:?}");
    let debug = format!("{error:?}");
    assert!(!debug.contains("Caused by:"), "{debug}");
    let error = error.to_string();
    assert!(error.contains("session was NOT ended:"), "{error}");
    assert!(error.contains("sandboxed"), "{error}");
    assert!(clone.exists());
    assert!(!crate::list_leases(&fx.main).is_empty());
}

// trace:BUG-2491 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2491_pushed_slice_tags_are_not_unpushed_work() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(bwrap_live(), "requires live sandbox coverage");
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "slice-tags", "b2491c0ffee1");
    seat_commit(&clone, "published.txt");
    git_ok(&clone, &["tag", "slice-00-r1"]);
    git_ok(
        &clone,
        &[
            "-c",
            "user.name=Seat",
            "-c",
            "user.email=seat@example.com",
            "tag",
            "-a",
            "slice-01-r1",
            "-m",
            "checkpoint",
        ],
    );
    let checkpoint = git_ok(&clone, &["rev-parse", "HEAD"]);
    seat_commit(&clone, "later-published.txt");
    seat_git(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feat"]);
    // The finished lane can remain behind the published branch head.
    git_ok(&clone, &["reset", "--hard", &checkpoint]);
    // Model a finished lane with stale tracking refs; only the host can refresh.
    git_ok(&clone, &["update-ref", "-d", "refs/remotes/origin/feat"]);
    let facts = known(probe_counting_origin(
        &fx.main,
        &clone,
        Some("feat"),
        &[],
        None,
    ));
    assert_eq!(facts.unpushed, 0, "{facts:?}");
    // Pre-squash checkpoint history is exempt on a clean, pushed head.
    git_ok(&clone, &["checkout", "-q", "-b", "side"]);
    seat_commit(&clone, "private.txt");
    git_ok(&clone, &["tag", "slice-02-r1"]);
    let unpublished = known(probe_counting_origin(
        &fx.main,
        &clone,
        Some("feat"),
        &[],
        None,
    ));
    assert_eq!(unpublished.unpushed, 1, "{unpublished:?}");

    git_ok(&clone, &["checkout", "-q", "feat"]);
    git_ok(&clone, &["branch", "-D", "side"]);
    let facts = known(probe_counting_origin(
        &fx.main,
        &clone,
        Some("feat"),
        &[],
        None,
    ));
    assert_eq!(facts.unpushed, 0, "{facts:?}");
    std::fs::write(clone.join("pending.txt"), "pending").unwrap();
    let dirty = known(probe_counting_origin(
        &fx.main,
        &clone,
        Some("feat"),
        &[],
        None,
    ));
    assert_eq!(dirty.unpushed, 1, "{dirty:?}");
    assert!(dirty.unshipped());
    std::fs::remove_file(clone.join("pending.txt")).unwrap();
    // An ordinary tag on that same private history must still protect it.
    git_ok(&clone, &["tag", "private-work", "slice-02-r1"]);
    let facts = known(probe_counting_origin(
        &fx.main,
        &clone,
        Some("feat"),
        &[],
        None,
    ));
    assert_eq!(facts.unpushed, 1, "{facts:?}");
    assert!(
        facts
            .unpushed_refs
            .iter()
            .any(|r| r.contains("refs/tags/private-work")),
        "{facts:?}"
    );
    assert!(matches!(
        destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap(),
        Destroyed::Kept { .. }
    ));
    assert!(clone.exists());
    git_ok(&clone, &["tag", "-d", "private-work"]);
    assert!(matches!(
        destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap(),
        Destroyed::Removed { .. }
    ));
    assert!(!clone.exists());
}

// trace:BUG-2491 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2491_unborn_head_keeps_private_branch_work() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(bwrap_live(), "requires live sandbox coverage");
    let fx = fixture();
    let clone = seat(&fx, "unborn-head", "b2491c0ffee2");
    seat_commit(&clone, "private.txt");
    seat_git(&clone, &["checkout", "--orphan", "unborn"]);
    seat_git(&clone, &["rm", "-rf", "."]);
    let facts = known(probe(&fx.main, &clone));
    assert!(facts.dirty.is_empty(), "{facts:?}");
    assert_eq!(facts.head, None, "{facts:?}");
    assert_eq!(facts.unpushed, 1, "{facts:?}");
    assert!(
        facts
            .unpushed_refs
            .iter()
            .any(|r| r.contains("refs/heads/feat")),
        "{facts:?}"
    );
    assert!(matches!(
        destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap(),
        Destroyed::Kept { .. }
    ));
    assert!(clone.exists());
}

// trace:BUG-2491 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2491_published_checkpoints_need_no_salvage() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert!(bwrap_live(), "requires live sandbox coverage");
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "published-checkpoints", "b2491c0ffee3");
    seat_commit(&clone, "published.txt");
    seat_git(&clone, &["tag", "slice-00-r1"]);
    seat_git(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feat"]);
    assert!(matches!(
        destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap(),
        Destroyed::Removed { .. }
    ));
    assert!(!fx
        .main
        .join(".aida/salvage")
        .join(clone.file_name().unwrap())
        .exists());
}

// A host ending a punted lane with --force must retain its working copy.
// trace:BUG-2606 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2606_bwrap_punted_dirty_lane_session_end_retains_work() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee002606";
    let clone = seat(&fx, "punted-dirty", id);
    // Publishing every commit by an explicit refspec must not excuse dirty files.
    // trace:BUG-2630 | ai:codex
    seat_commit(&clone, "published.txt");
    seat_git(
        &clone,
        &[
            "push",
            "-q",
            fx.origin.to_str().unwrap(),
            "HEAD:refs/heads/punted-published-elsewhere",
        ],
    );
    let target = target_dir(&fx, &clone);
    std::fs::create_dir_all(&target).unwrap();
    let pin = pin_ref(&clone).unwrap();
    std::fs::write(clone.join("draft.rs"), "recoverable draft\n").unwrap();
    let signal = crate::punt::signal_path(&fx.main, "TASK-2053");
    std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
    std::fs::write(
        &signal,
        r#"{"spec":"TASK-2053","category":"design-fork","detail":"keep draft"}"#,
    )
    .unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    end_session(id, true).unwrap();
    assert_eq!(
        std::fs::read_to_string(clone.join("draft.rs")).unwrap(),
        "recoverable draft\n"
    );
    assert!(target.exists() && ref_exists(&fx.main, &pin));
    assert!(
        signal.exists(),
        "cleanup must not consume the publication veto"
    );
}

// Triage out of NeedsAttention invokes automatic escalated-lease cleanup,
// which must not treat the triage decision as permission to discard work.
// trace:BUG-2606 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn bug_2606_bwrap_escalated_dirty_lane_triage_cleanup_retains_work() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee002607";
    let clone = seat(&fx, "escalated-dirty", id);
    let target = target_dir(&fx, &clone);
    std::fs::create_dir_all(&target).unwrap();
    let pin = pin_ref(&clone).unwrap();
    std::fs::write(clone.join("draft.rs"), "escalated draft\n").unwrap();
    let path = crate::lease_path(&fx.main, id);
    let mut lease = std::fs::read_to_string(&path).unwrap();
    lease.push_str("escalated_to_human = \"2026-11-15T00:00:00Z\"\n");
    std::fs::write(&path, lease).unwrap();
    assert!(crate::list_leases(&fx.main)
        .iter()
        .any(|lease| lease.id == id && lease.escalated_to_human.is_some()));

    // Exercise the hook called when triage moves this spec out of NeedsAttention.
    crate::leases::cleanup_escalated_leases_for_spec(&fx.main, "TASK-2053");

    assert_eq!(
        std::fs::read_to_string(clone.join("draft.rs")).unwrap(),
        "escalated draft\n"
    );
    assert!(target.exists() && ref_exists(&fx.main, &pin));
    assert!(path.exists(), "retained work must keep its recovery lease");
    assert!(
        fx.main.join(".aida/salvage").exists(),
        "cleanup reached salvage"
    );
}

// trace:BUG-2742 | ai:codex
#[test]
fn task_2053_bwrap_bug_2742_ignored_state_and_tracked_edits() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "ignored-state", "c0ffee002742");
    let state = ".aida/hygiene-state.json";
    std::fs::write(clone.join(state), "{}").unwrap();
    assert_eq!(git_ok(&clone, &["check-ignore", state]), state);
    let inspect = || crate::dispatch_health_ps::probe_worktree_from(&fx.main, &clone);
    let clean = inspect();
    assert!(clean.error.is_none() && !clean.dirty, "{clean:?}");
    assert!(!known(probe(&fx.main, &clone)).unshipped());

    std::fs::write(clone.join("README.md"), "pending edit").unwrap();
    let dirty = inspect();
    assert!(dirty.error.is_none() && dirty.dirty, "{dirty:?}");
    assert!(known(probe(&fx.main, &clone)).unshipped());
}

// trace:BUG-2742 | ai:codex
#[test]
fn task_2053_bwrap_bug_2742_untracked_file_blocks_reap() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "untracked", "c0ffee002742");
    std::fs::write(clone.join("notes.txt"), "unfinished").unwrap();
    let report = crate::dispatch_health_ps::probe_worktree_from(&fx.main, &clone);
    assert!(report.error.is_none() && report.dirty, "{report:?}");
    assert!(known(probe(&fx.main, &clone))
        .dirty
        .contains(&"? notes.txt".to_owned()));
    let kept = destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap();
    assert!(matches!(kept, Destroyed::Kept { .. }), "{kept:?}");
    assert_eq!(
        std::fs::read(clone.join("notes.txt")).unwrap(),
        b"unfinished"
    );
}

// trace:TASK-3858 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_task_3858_stash_only_clone_hygiene_summary() {
    if !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "stash-only", "c0ffee003858");
    std::fs::write(clone.join("README.md"), "pending work\n").unwrap();
    git_ok(
        &clone,
        &[
            "-c",
            "user.name=Seat",
            "-c",
            "user.email=seat@example.com",
            "stash",
        ],
    );
    let mut lease = crate::list_leases(&fx.main).remove(0);
    lease.pid_namespace = crate::agent_registry::current_pid_namespace();
    let row = crate::session_reap::scan_clone_lease(
        &fx.main,
        &lease,
        true,
        &[],
        &Default::default(),
        lease.started_at,
    );
    assert_eq!(row.verdict, "skip");
    let outcome = crate::session_hygiene::HygieneOutcome {
        scan_skipped: vec![row],
        ..Default::default()
    };
    for dry_run in [false, true] {
        let summary = crate::session_hygiene::render_summary(&outcome, dry_run);
        assert!(summary.contains("origin does not have"), "{summary}");
        assert!(summary.contains("commit(s) on refs/stash"), "{summary}");
        assert!(!summary.contains("git "), "{summary}");
    }
}

fn dismiss_batch_worktrees(fx: &Fixture) -> [PathBuf; 3] {
    // TASK-1534 fixture pattern: a batched landing with an unshipped follow-up.
    let trees = ["a", "b", "c"].map(|name| format!("worktree-agent-{name}-9002"));
    let [first, ..] = &trees;
    let base = &fx.main;
    git_ok(base, &["worktree", "add", "-q", &format!("../{first}")]);
    let branch = fx.root.join(first);
    for (tree, subject) in [(&branch, "Initial change"), (base, "Batch integration")] {
        std::fs::write(tree.join("shipped"), "landed\n").unwrap();
        git_ok(tree, &["add", "shipped"]);
        seat_git(tree, &["commit", "-qm", &format!("{subject} (TASK-9002)")]);
    }
    seat_commit(&branch, "unshipped");
    for name in &trees[1..] {
        git_ok(
            base,
            &["worktree", "add", "-qb", name, &format!("../{name}"), first],
        );
    }
    git_ok(base, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(
        base.join(".git/info/exclude"),
        ".aida\n.aida-store/\nignored\n",
    )
    .unwrap();
    trees.map(|name| fx.root.join(name))
}

// trace:TASK-4348 | ai:codex
#[test]
fn task_4348_dismiss_failed_archive_keeps_worktree_and_tip() {
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    git_ok(&fx.main, &["worktree", "add", "-b", "topic/one", "../wt"]);
    git_ok(&fx.main, &["update-ref", "refs/archive/topic", "HEAD"]);
    let linked = fx.root.join("wt");
    let branch = "refs/heads/topic/one";
    let tip = git_ok(&fx.main, &["rev-parse", branch]);
    let error = dismiss(linked.to_str(), None).unwrap_err().to_string();
    assert!(error.contains("refs/archive/topic/one"), "{error}");
    assert!(linked.is_dir());
    assert_eq!(git_ok(&fx.main, &["rev-parse", branch]), tip);
}

// trace:TASK-4348 | ai:codex
#[test]
fn task_4348_dismiss_category_skips_failed_archive() {
    let fx = fixture();
    let [first, _, last] = dismiss_batch_worktrees(&fx);
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let conflict = "refs/archive/worktree-agent-a-9002/x";
    git_ok(&fx.main, &["update-ref", conflict, "HEAD"]);
    dismiss(None, Some("batched-undecidable")).unwrap();
    assert!(first.is_dir() && ref_exists(&fx.main, "refs/heads/worktree-agent-a-9002"));
    assert!(!last.exists() && !ref_exists(&fx.main, "refs/heads/worktree-agent-c-9002"));
}

// trace:TASK-4348 | ai:codex
#[test]
fn task_4348_dismiss_refuses_detached_and_missing_paths() {
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    git_ok(&fx.main, &["worktree", "add", "--detach", "../det"]);
    for (name, reason) in [("det", "local branch"), ("aida-seat-x", "does not exist")] {
        let target = fx.root.join(name);
        let path = target.to_str().unwrap();
        let error = dismiss(Some(path), None).unwrap_err().to_string();
        assert!(error.contains(path) && error.contains(reason), "{error}");
    }
    assert!(fx.root.join("det").is_dir());
}

// trace:TASK-4348 | ai:codex
#[test]
fn task_4348_dismiss_kept_clone_preserves_lease() {
    let (fx, id) = (fixture(), "c0ffee004348");
    let clone = seat(&fx, "dismiss-kept", id);
    let lease = crate::lease_path(&fx.main, id);
    let bytes = std::fs::read(&lease).unwrap();
    std::fs::rename(clone.join(".git"), clone.join("saved-git")).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let error = dismiss(clone.to_str(), None).unwrap_err().to_string();
    assert!(error.contains("its state could not be read"), "{error}");
    assert!(clone.is_dir());
    assert_eq!(std::fs::read(lease).unwrap(), bytes);
}

// trace:TASK-4348 | ai:codex
fn assert_refusal(result: anyhow::Result<()>, path: &Path, reason: &str) {
    let error = result.unwrap_err().to_string();
    assert!(error.contains(path.to_str().unwrap()), "{error}");
    assert!(error.contains(reason), "{error}");
}

#[test]
fn task_4348_round1_unborn_head_preserves_the_folder_and_archive() {
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let linked = fx.root.join("wt");
    git_ok(&fx.main, &["worktree", "add", "--detach", "../wt"]);
    git_ok(&linked, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    let file = linked.join("uncommitted");
    std::fs::write(&file, "keep me").unwrap();
    let archive = "refs/archive/unborn";
    git_ok(&fx.main, &["update-ref", archive, "HEAD"]);
    let tip = git_ok(&fx.main, &["rev-parse", archive]);

    let result = dismiss(linked.to_str(), None);
    assert_eq!(
        std::fs::read_to_string(file).as_deref().ok(),
        Some("keep me"),
        "{result:?}"
    );
    assert_eq!(git_ok(&fx.main, &["rev-parse", archive]), tip);
    assert!(result.unwrap_err().to_string().contains("no HEAD"));
}

#[test]
fn task_4348_round1_missing_clone_requires_an_exact_lease_without_a_pin() {
    let (fx, id) = (fixture(), "c0ffee004351");
    let clone = seat(&fx, "dismiss-lease-only", id);
    std::fs::remove_dir_all(&clone).unwrap();
    release_pin(&fx.main, &pin_ref(&clone).unwrap()).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);

    let other = fx.root.join("elsewhere").join(clone.file_name().unwrap());
    write_clone_lease(&fx.main, &other, id);
    assert_refusal(dismiss(clone.to_str(), None), &clone, "does not exist");
    write_clone_lease(&fx.main, &clone, "c0ffee004352");
    let malformed = crate::lease_path(&fx.main, "c0ffee004356");
    std::fs::write(&malformed, b"broken = [").unwrap();
    let relative = Path::new("..").join(clone.file_name().unwrap());
    dismiss(relative.to_str(), None).unwrap();
    assert!(!crate::lease_path(&fx.main, "c0ffee004352").exists());
    assert!(crate::lease_path(&fx.main, id).is_file());
    assert_eq!(std::fs::read(malformed).unwrap(), b"broken = [");
}

#[test]
fn task_4348_round1_live_holders_refuse_both_routes_and_category_continues() {
    use aida_core::worktree_holders::TRUST_PID_NAMESPACE_ENV;

    let fx = fixture();
    let [linked, _, last] = dismiss_batch_worktrees(&fx);
    let id = "c0ffee004353";
    let clone = seat(&fx, "dismiss-holder", id);
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        &fx.main,
        None,
        &[(TRUST_PID_NAMESPACE_ENV, Some("1"))],
    );

    for tree in [&linked, &clone] {
        // The piped stdin keeps cat alive and closes even if an assertion fails.
        let mut child = std::process::Command::new("cat")
            .current_dir(tree)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let result = dismiss(tree.to_str(), None);
        if tree == &linked {
            dismiss(None, Some("batched-undecidable")).unwrap();
        }
        drop(child.stdin.take());
        child.wait().unwrap();
        let reason = format!("in use by live process(es): pid {}", child.id());
        assert_refusal(result, tree, &reason);
        assert!(tree.is_dir());
    }
    assert!(!last.exists() && !ref_exists(&fx.main, "refs/heads/worktree-agent-c-9002"));
    assert!(ref_exists(&fx.main, "refs/heads/worktree-agent-a-9002"));
    assert!(!ref_exists(&fx.main, "refs/archive/worktree-agent-a-9002"));
    assert!(crate::lease_path(&fx.main, id).is_file());
    assert!(!fx.main.join(".aida/salvage").exists());
}

#[test]
fn task_4348_round1_mail_refusal_preserves_worktree_and_branch() {
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    git_ok(&fx.main, &["worktree", "add", "-qb", "mail", "../wt"]);
    let linked = fx.root.join("wt");
    let message = linked.join(".aida/mailbox/message.json");
    std::fs::create_dir_all(message.parent().unwrap()).unwrap();
    std::fs::write(&message, r#"{"id":"message","thread_id":"message","from":"alice","to":{"kind":"agent","agent":"bob"},"timestamp":1,"body":"mail"}"#).unwrap();
    assert_refusal(
        dismiss(linked.to_str(), None),
        &linked,
        "canonical preservation",
    );
    assert!(linked.is_dir() && message.is_file());
    assert!(ref_exists(&fx.main, "refs/heads/mail"));
}

// trace:TASK-4348 | ai:codex
#[test]
fn task_4348_round2_preserves_mail_written_during_archive() {
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    git_ok(&fx.main, &["worktree", "add", "-qb", "mail", "../wt"]);
    let linked = fx.root.join("wt");
    let message = linked.join(".aida/mailbox/late.json");
    std::fs::create_dir_all(message.parent().unwrap()).unwrap();
    crate::test_exec::write_executable(
        &fx.main.join(".git/hooks/reference-transaction"),
        r#"#!/bin/sh
if [ "$1" = committed ] && grep -q ' refs/archive/mail$'; then
    cat > ../wt/.aida/mailbox/late.json <<'EOF'
{"id":"late","thread_id":"late","from":"alice","to":{"kind":"agent","agent":"bob"},"timestamp":1,"body":"late mail"}
EOF
fi
"#,
    );
    let result = dismiss(linked.to_str(), None);
    assert!(
        message.is_file(),
        "dismiss lost mail written during archive: {result:?}"
    );
}

#[test]
fn task_4348_round1_destroy_rejects_a_relocated_clone() {
    let (fx, id) = (fixture(), "c0ffee004354");
    let clone = seat(&fx, "dismiss-relocated", id);
    let parent = fx.root.join("elsewhere");
    std::fs::create_dir(&parent).unwrap();
    let moved = parent.join(clone.file_name().unwrap());
    std::fs::rename(&clone, &moved).unwrap();
    write_clone_lease(&fx.main, &moved, id);
    let lease = crate::lease_path(&fx.main, id);
    let refs = git_ok(&fx.main, &["show-ref"]);
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    assert_refusal(dismiss(moved.to_str(), None), &moved, "not a seat clone of");
    assert!(moved.is_dir() && lease.is_file());
    assert_eq!(git_ok(&fx.main, &["show-ref"]), refs);
    assert!(!fx.main.join(".aida/salvage").exists());
}

#[test]
fn task_4348_round1_missing_registered_worktree_is_archived_and_removed() {
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    git_ok(&fx.main, &["worktree", "add", "-qb", "gone", "../gone"]);
    git_ok(&fx.main, &["worktree", "add", "-qb", "other", "../other"]);
    let gone = fx.root.join("gone");
    let tip = git_ok(&fx.main, &["rev-parse", "refs/heads/gone"]);
    std::fs::remove_dir_all(&gone).unwrap();
    let listing = || git_ok(&fx.main, &["worktree", "list", "--porcelain"]);
    assert!(listing().contains("branch refs/heads/gone"));

    dismiss(gone.to_str(), None).unwrap();
    assert!(!listing().contains("branch refs/heads/gone"));
    assert!(!ref_exists(&fx.main, "refs/heads/gone"));
    assert_eq!(git_ok(&fx.main, &["rev-parse", "refs/archive/gone"]), tip);
    assert!(listing().contains("branch refs/heads/other") && fx.root.join("other").is_dir());
    assert!(ref_exists(&fx.main, "refs/heads/other"));
}

#[test]
fn task_2145_dismiss_category_started_in_a_clone_keeps_main_worktrees() {
    let fx = fixture();
    let [_, _, ordinary] = dismiss_batch_worktrees(&fx);
    let clone = seat(&fx, "dismiss-category", "c0ffee002145");
    let ignored = ordinary.join("ignored");
    std::fs::write(&ignored, "local work").unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&clone, None);
    assert_eq!(main_for(&clone), MainFor::Verified(fx.main.clone()));
    crate::worktree_dismiss::handle_dismiss(None, Some("batched-undecidable")).unwrap();
    assert_eq!(std::fs::read_to_string(&ignored).unwrap(), "local work");
}

#[test]
fn task_2145_dismiss_category_preserves_the_scan_targets() {
    let fx = fixture();
    let [protected, stale, ordinary] = dismiss_batch_worktrees(&fx);
    let other = fx.root.join("other");
    git_ok(&fx.main, &["worktree", "add", "-q", "../other"]);
    let mail = fx.root.join("mail");
    std::fs::create_dir_all(mail.join("mailbox")).unwrap();
    std::fs::write(mail.join("mailbox/message"), "keep me").unwrap();
    std::os::unix::fs::symlink(&mail, other.join(".aida")).unwrap();
    let id = "c0ffee002148";
    write_clone_lease(&fx.main, &other, id);
    let lease = crate::lease_path(&fx.main, id);
    let linked_lease = std::fs::read_to_string(&lease)
        .unwrap()
        .replace("tree_kind = \"clone\"", "tree_kind = \"worktree\"");
    std::fs::write(&lease, &linked_lease).unwrap();
    std::fs::remove_dir_all(&stale).unwrap();
    std::os::unix::fs::symlink(&other, &stale).unwrap();
    std::fs::create_dir(protected.join(".aida-store")).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let chosen = crate::worktree_gc::scan_merged_agent_worktrees(&fx.main);
    let paths: Vec<_> = chosen
        .iter()
        .filter(|item| item.action.contains("batched content is undecidable"))
        .map(|item| Path::new(&item.id))
        .collect();
    assert_eq!(paths, [&protected, &stale, &ordinary]);
    crate::worktree_dismiss::handle_dismiss(None, Some("batched-undecidable")).unwrap();
    assert!(protected.join(".aida-store").is_dir());
    assert!(!ref_exists(&fx.main, "refs/archive/worktree-agent-a-9002"));
    assert!(other.is_dir(), "dismiss removed the unselected worktree");
    assert!(ref_exists(&fx.main, "refs/heads/other"));
    assert_eq!(
        std::fs::read_to_string(other.join(".aida/mailbox/message")).unwrap(),
        "keep me"
    );
    assert_eq!(std::fs::read_to_string(lease).unwrap(), linked_lease);
    assert!(!ordinary.exists());
    assert!(!ref_exists(&fx.main, "refs/heads/worktree-agent-c-9002"));
}

fn before_dismiss_recheck(run: impl FnOnce() + 'static) {
    crate::worktree_dismiss::BEFORE_RECHECK.with(|hook| *hook.borrow_mut() = Some(Box::new(run)));
}

#[test]
fn task_4348_dismiss_from_store_refuses_home_without_installing_hooks() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use std::collections::BTreeSet;
    use std::fs;

    fn git_entries(dir: &Path) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                paths.extend(git_entries(&entry.path()));
            }
            paths.insert(entry.path());
        }
        paths
    }

    let fx = fixture();
    git_ok(
        &fx.main,
        &["worktree", "add", "-qb", "store", ".aida-store"],
    );
    let store = fx.main.join(".aida-store");
    let home = fx.root.join("home");
    fs::create_dir(&home).unwrap();
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_and(&store, None, &[("HOME", home.to_str())]);
    let git_dir = fx.main.join(".git");
    let before = git_entries(&git_dir);
    let error = crate::worktree_dismiss::handle_dismiss(home.to_str(), None).unwrap_err();
    assert!(
        error.to_string().contains("protected home folder"),
        "{error:#}"
    );
    assert!(home.is_dir());
    let after = git_entries(&git_dir);
    let changes: Vec<_> = before.symmetric_difference(&after).collect();
    assert!(
        changes.is_empty(),
        "dismiss changed .git entries: {changes:?}"
    );
    assert!(!after.iter().any(|path| path
        .file_name()
        .unwrap()
        .as_encoded_bytes()
        .starts_with(b"aida-store-hooks-")));
}

#[test]
fn task_4348_dismiss_rechecks_store_protection_for_linked_and_clone_targets() {
    use std::fs;

    let fx = fixture();
    let linked = fx.root.join("linked");
    git_ok(
        &fx.main,
        &["worktree", "add", "-qb", "linked", linked.to_str().unwrap()],
    );
    let id = "c0ffee004350";
    let clone = seat(&fx, "dismiss-recheck-store", id);
    let pin = pin_ref(&clone).unwrap();
    let pin_before = git_ok(&fx.main, &["rev-parse", "--verify", &pin]);
    let lease = crate::lease_path(&fx.main, id);
    let lease_before = fs::read(&lease).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let results = [&linked, &clone].map(|tree| {
        let store = tree.join(".aida-store");
        before_dismiss_recheck(move || {
            fs::create_dir(&store).unwrap();
            fs::write(store.join("marker"), "keep me").unwrap();
        });
        let result = crate::worktree_dismiss::handle_dismiss(tree.to_str(), None);
        assert!(crate::worktree_dismiss::BEFORE_RECHECK.with(|hook| hook.borrow().is_none()));
        (tree, result)
    });
    for (tree, result) in results {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("real .aida-store"), "{error}");
        assert!(!error.contains("directory changed"), "{error}");
        assert!(tree.is_dir());
        assert_eq!(
            fs::read(tree.join(".aida-store/marker")).unwrap(),
            b"keep me"
        );
    }
    assert!(ref_exists(&fx.main, "refs/heads/linked"));
    assert_eq!(
        git_ok(&fx.main, &["rev-parse", "--verify", &pin]),
        pin_before
    );
    assert_eq!(fs::read(&lease).unwrap(), lease_before);
}

#[test]
fn task_2145_dismiss_refuses_linked_and_clone_replacements() {
    let fx = fixture();
    let linked = fx.root.join("linked");
    git_ok(
        &fx.main,
        &["worktree", "add", "-qb", "linked", linked.to_str().unwrap()],
    );
    let id = "c0ffee002146";
    let clone = seat(&fx, "dismiss-replaced", id);
    let pin = pin_ref(&clone).unwrap();
    let lease = crate::lease_path(&fx.main, id);
    let lease_before = std::fs::read(&lease).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    for tree in [&linked, &clone] {
        let replacement = tree.clone();
        before_dismiss_recheck(move || {
            std::fs::rename(&replacement, replacement.with_extension("old")).unwrap();
            let mail = replacement.join(".aida/mailbox");
            std::fs::create_dir_all(&mail).unwrap();
            std::fs::write(mail.join("message"), "replacement mail").unwrap();
        });
        let error = crate::worktree_dismiss::handle_dismiss(tree.to_str(), None).unwrap_err();
        assert!(error.to_string().contains("directory changed"));
        assert_eq!(
            std::fs::read_to_string(tree.join(".aida/mailbox/message")).unwrap(),
            "replacement mail"
        );
    }
    assert!(ref_exists(&fx.main, "refs/heads/linked"));
    assert!(ref_exists(&fx.main, &pin));
    assert_eq!(std::fs::read(&lease).unwrap(), lease_before);
}

#[test]
fn task_2145_dismiss_refuses_a_seat_that_appears_after_the_first_check() {
    let fx = fixture();
    let id = "c0ffee002147";
    let clone = seat(&fx, "dismiss-appears", id);
    let moved = clone.with_extension("old");
    std::fs::rename(&clone, &moved).unwrap();
    let replacement = clone.clone();
    before_dismiss_recheck(move || std::fs::rename(moved, replacement).unwrap());
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let error = crate::worktree_dismiss::handle_dismiss(clone.to_str(), None).unwrap_err();
    assert!(error.to_string().contains("directory changed"));
    assert!(clone.is_dir());
    assert!(crate::lease_path(&fx.main, id).is_file());
}

// trace:TASK-4348 | ai:claude
#[test]
fn task_4348_dismiss_refuses_an_unreadable_seat_clone() {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture();
    let id = "c0ffee004348";
    let clone = seat(&fx, "dismiss-unreadable", id);
    let pin = pin_ref(&clone).unwrap();
    let lease = crate::lease_path(&fx.main, id);
    let lease_before = std::fs::read(&lease).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    // Take away only the read permission of the folder; it can still be searched.
    let readable = std::fs::metadata(&clone).unwrap().permissions();
    let mut unreadable = readable.clone();
    unreadable.set_mode(readable.mode() & !0o444);
    std::fs::set_permissions(&clone, unreadable).unwrap();
    crate::worktree_dismiss::DENY_READ.set(std::fs::read_dir(&clone).is_ok());
    let result = crate::worktree_dismiss::handle_dismiss(clone.to_str(), None);
    crate::worktree_dismiss::DENY_READ.set(false);
    // Readable again, so that the fixture can be removed.
    if clone.is_dir() {
        std::fs::set_permissions(&clone, readable).unwrap();
    }
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("Could not read the dismissal directory"),
        "{error}"
    );
    assert!(clone.join("README.md").is_file() && clone.join(".git").is_dir());
    assert_eq!(std::fs::read(&lease).unwrap(), lease_before);
    assert!(ref_exists(&fx.main, &pin));
}

// trace:TASK-4348 | ai:claude
#[test]
fn task_4348_dismiss_started_in_an_unverified_clone_selects_nothing() {
    for link in ["missing marker", "wrong alternates"] {
        let fx = fixture();
        let [_, _, ordinary] = dismiss_batch_worktrees(&fx);
        let id = "c0ffee004349";
        let clone = seat(&fx, "dismiss-unverified", id);
        let pin = pin_ref(&clone).unwrap();
        if link == "missing marker" {
            std::fs::remove_file(clone.join(MARKER_RELATIVE)).unwrap();
        } else {
            let objects = fx.origin.join("objects").display().to_string();
            std::fs::write(clone.join(".git/objects/info/alternates"), objects).unwrap();
        }
        assert_eq!(main_for(&clone), MainFor::Unverified(clone.clone()));
        let refs = git_ok(&fx.main, &["show-ref"]);
        let _ambient = crate::test_env::AmbientGuard::hermetic(&clone, None);
        // Without the refusal the category finds no target here and succeeds.
        for (path, category) in [
            (None, Some("batched-undecidable")),
            (ordinary.to_str(), None),
            (clone.to_str(), None),
        ] {
            let error = crate::worktree_dismiss::handle_dismiss(path, category).unwrap_err();
            assert_eq!(
                error.to_string(),
                unverified_refusal(&clone).to_string(),
                "{link}: {path:?}"
            );
        }
        assert!(ordinary.join("shipped").is_file() && clone.join("README.md").is_file());
        assert!(crate::lease_path(&fx.main, id).is_file());
        assert!(ref_exists(&fx.main, &pin));
        assert_eq!(git_ok(&fx.main, &["show-ref"]), refs);
    }
}

// trace:BUG-2844 | ai:codex
#[test]
fn bug_2844_cleanup_failed_clone_keeps_primary_and_pin() {
    let fx = fixture();
    let made = cleanup_checkout(&fx, fx.root.join("aida-seat-failed"), true);
    let failure = anyhow::anyhow!("setup failed");
    let err = cleanup_failed_clone(&fx.main, &made.path, &made.pin, failure);
    assert!(err.to_string().contains("is the primary checkout"));
    assert_primary_survives(&made.path);
    assert!(ref_exists(&fx.main, &made.pin));
}

// trace:BUG-2844 | ai:codex
#[test]
fn bug_2844_drop_keeps_primary_and_pin() {
    let fx = fixture();
    let made = cleanup_checkout(&fx, fx.root.join("aida-seat-unfinished"), true);
    drop(CloneCleanupGuard::new(&fx.main, &made));
    assert_primary_survives(&made.path);
    assert!(ref_exists(&fx.main, &made.pin));

    let normal = cleanup_checkout(&fx, fx.root.join("aida-seat-ordinary"), false);
    drop(CloneCleanupGuard::new(&fx.main, &normal));
    assert!(!normal.path.exists());
    assert!(!ref_exists(&fx.main, &normal.pin));

    let absent = cleanup_checkout(&fx, fx.root.join("aida-seat-already-removed"), false);
    let guard = CloneCleanupGuard::new(&fx.main, &absent);
    std::fs::remove_dir_all(&absent.path).unwrap();
    assert!(ref_exists(&fx.main, &absent.pin));
    drop(guard);
    assert!(!ref_exists(&fx.main, &absent.pin));
}

// trace:BUG-2844 | ai:codex
#[test]
fn bug_2844_destroy_refuses_primary_before_probing() {
    let fx = fixture();
    let absent = fx.root.join("aida-seat-absent");
    let target = target_dir(&fx, &absent);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let made = cleanup_checkout(&fx, target, true);
    let mode = DestroyMode::SalvageUnshipped;
    let err = destroy(&fx.main, &made.path, mode, None).unwrap_err();
    assert!(err.is::<aida_core::primary_checkout::PrimaryCheckoutRefusal>());
    destroy(&fx.main, &absent, mode, None).unwrap();
    assert_primary_survives(&made.path);
}

/// An ended lane's clean, published clone with an empty `.git/worktrees` goes.
// trace:BUG-2844 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2844_bwrap_destroy_removes_clone_with_empty_worktrees() {
    if !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let clone = seat(&fx, "empty-worktrees", "c0ffee002844");
    seat_commit(&clone, "published.txt");
    seat_git(&clone, &["push", "-q", "origin", "feat"]);
    std::fs::create_dir(clone.join(".git/worktrees")).unwrap();
    let removed = destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap();
    assert!(
        matches!(removed, Destroyed::Removed { salvage: None }),
        "{removed:?}"
    );
    assert!(!clone.exists());
}

/// A lane's build folder with one file in it.
// trace:BUG-2828 | ai:claude
fn overlay(fx: &Fixture, id: &str) -> PathBuf {
    let dir = crate::seat_target_overlay::lane_overlay_dir(&fx.main.join("target"), id);
    std::fs::create_dir_all(dir.join("upper")).unwrap();
    std::fs::write(dir.join("upper/out"), "build output").unwrap();
    dir
}

// trace:BUG-2828 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2828_each_lease_removal_frees_its_own_overlay_beside_an_unleased_clone() {
    use crate::leases::{force_cleanup_lease, remove_session_lease_record_only as record_only};
    use crate::worktree_lifecycle_gc::{overlays_retained_for_salvage, test_proc};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    std::fs::create_dir(fx.root.join(format!("{CLONE_DIR_PREFIX}aida-left"))).unwrap();
    let lane = |id: &str| {
        let tree = fx.root.join(format!("tree-{id}"));
        git_ok(
            &fx.main,
            &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
        );
        write_clone_lease(&fx.main, &tree, id);
        let path = crate::lease_path(&fx.main, id);
        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, body.replace("\"clone\"", "\"worktree\"")).unwrap();
        overlay(&fx, id)
    };
    let live = lane("c0ffee282800");
    assert!(overlays_retained_for_salvage(&fx.main).unwrap());
    let callers: [(&str, &dyn Fn(&str)); 4] = [
        ("c0ffee282801", &|id| end_session(id, true).unwrap()),
        ("c0ffee282802", &|id| {
            let leases = crate::list_leases(&fx.main);
            let lease = leases.iter().find(|l| l.id == id).unwrap();
            assert!(force_cleanup_lease(&fx.main, lease));
        }),
        ("c0ffee282803", &|id| {
            assert!(record_only(&fx.main, id, false))
        }),
        ("c0ffee282804", &|id| {
            crate::session_reap::release_lease_files(&fx.main, id)
        }),
    ];
    for (id, end) in callers {
        let ended = lane(id);
        end(id);
        assert!(!crate::lease_path(&fx.main, id).exists(), "{id}");
        assert!(!ended.exists(), "{id}: its overlay stayed");
        assert!(
            live.join("upper/out").exists(),
            "{id}: a live lane's overlay"
        );
    }
    // The lease was already gone: this call did not end it.
    let orphan = overlay(&fx, "c0ffee282805");
    assert!(record_only(&fx.main, "c0ffee282805", false));
    assert!(orphan.exists(), "kept on NotFound");
    // Unreadable mounts keep the folder and never fail the end.
    let kept = lane("c0ffee282806");
    let _view = test_proc::mountinfo("");
    end_session("c0ffee282806", true).unwrap();
    assert!(!crate::lease_path(&fx.main, "c0ffee282806").exists());
    assert!(kept.exists(), "kept on unreadable mounts");
}

// trace:BUG-2828 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_bug_2828_a_clone_left_in_place_loses_only_its_overlay() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let id = "c0ffee282807";
    let clone = seat(&fx, "left", id);
    std::fs::write(clone.join("draft.rs"), "draft\n").unwrap();
    let ended = overlay(&fx, id);
    let _ambient = crate::test_env::AmbientGuard::hermetic(&fx.main, None);
    let bytes = || {
        let (mut files, mut dirs) = (std::collections::BTreeMap::new(), vec![clone.clone()]);
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.symlink_metadata().unwrap().is_dir() {
                    dirs.push(path);
                } else {
                    files.insert(path.clone(), std::fs::read(path).ok());
                }
            }
        }
        files
    };
    let before = bytes();
    end_session(id, true).unwrap();
    assert!(!crate::lease_path(&fx.main, id).exists());
    let mut after = bytes();
    // The mail step of every session end writes its source ID; nothing else.
    after.remove(&clone.join(".aida/mailbox/.source-id"));
    assert!(after == before, "the clone changed");
    assert!(!ended.exists());
}

// trace:BUG-2828 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bug_2828_an_unreadable_clone_keeps_its_overlay() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let fx = fixture();
    let path = failing_bwrap_shim_path(&fx, "");
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    let id = "c0ffee282808";
    let clone = seat(&fx, "unread", id);
    let kept = overlay(&fx, id);
    crate::session_end::session_end_with_discard_unpushed(
        Some(id),
        None,
        None,
        true,
        true,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        true,
    )
    .unwrap();
    assert!(!crate::lease_path(&fx.main, id).exists());
    assert!(clone.exists() && kept.exists());
    // The implementer retry keeps the clone and knows that it was unreadable.
    write_clone_lease(&fx.main, &clone, id);
    let dead = |lease: &SessionLease| {
        let mut report = crate::leases::stale_lease_recovery_for_lease(lease);
        let dirty_entries = report.dirty.len();
        assert_eq!(dirty_entries, 1, "{:?}", report.dirty);
        report.base_verdict = crate::StaleLeaseRecovery::StaleDirty { dirty_entries };
        report
    };
    let retried = crate::leases::reclaim_implementer_retry_predecessor_with(
        &fx.main,
        "TASK-2053",
        0,
        std::time::Duration::ZERO,
        dead,
        |_| {},
    );
    assert!(retried.is_ok_and(|lease| lease.is_some()));
    assert!(!crate::lease_path(&fx.main, id).exists());
    assert!(kept.exists(), "the retry read the clone as unreadable");
}

/// TASK-4023: a real `bwrap` behind a shim first on PATH. Each unpushed-count
/// launch is logged and sleeps 30 s (killed with its process group on timeout)
/// on the first launch, or on every launch when `always`. The per-try limit is
/// injected as 2 s; the probe's own timeout path does the rest.
// trace:TASK-4023 | ai:claude
fn slow_count_env(fx: &Fixture, always: bool) -> (crate::test_env::AmbientGuard, PathBuf) {
    // The pass-through shim (a filter that never matches) runs the real bwrap.
    let path = failing_bwrap_shim_path(fx, "aida-task-4023-never-matches");
    let real = fx.root.join("bwrap-shim/bwrap");
    let dir = fx.root.join("slow-bwrap");
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("launches");
    let slow = if always {
        "true"
    } else {
        r#"[ "$(wc -l < "$log")" -eq 1 ]"#
    };
    crate::test_exec::write_executable(
        &dir.join("bwrap"),
        format!(
            "#!/bin/sh\nlog='{}'\ncase \"$*\" in *aida-seat-unpushed*)\n  echo x >> \"$log\"\n  \
             if {slow}; then sleep 30; fi;;\nesac\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
    );
    let path = format!("{}:{path}", dir.display());
    let guard =
        crate::test_env::AmbientGuard::hermetic_and(&fx.main, None, &[("PATH", Some(&path))]);
    PROBE_TRY_LIMIT.set(Some(std::time::Duration::from_secs(2)));
    (guard, log)
}

fn launches(log: &Path) -> usize {
    std::fs::read_to_string(log).map_or(0, |log| log.lines().count())
}

/// T1: a count slower than one try once, then fast, is answered by the retry.
// trace:TASK-4023 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_task_4023_a_slow_first_probe_succeeds_on_its_retry() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "slow-once", "c0ffee402301");
    let (_env, log) = slow_count_env(&fx, false);
    assert_eq!(known(probe(&fx.main, &clone)).unpushed, 0);
    assert_eq!(launches(&log), 2);
}

/// T2: a count slower than every try answers unknown, naming probe and seat.
// trace:TASK-4023 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_task_4023_a_probe_slow_on_every_try_answers_unknown() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "slow-always", "c0ffee402302");
    let (_env, log) = slow_count_env(&fx, true);
    let Probe::Unknown(why) = probe(&fx.main, &clone) else {
        panic!("a timed-out count must not read as known");
    };
    assert!(why.starts_with("unpushed commit count:"), "{why}");
    assert!(why.contains(&clone.display().to_string()), "{why}");
    assert_eq!(launches(&log), 2);
}

/// T3: on unknown, GC keeps the folder and its pin, and session end keeps the lease.
// trace:TASK-4023 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_task_4023_unknown_keeps_the_folder_and_the_lease() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    let fx = fixture();
    let id = "c0ffee402303";
    let clone = seat(&fx, "slow-keep", id);
    let pin = pin_ref(&clone).unwrap();
    let (_env, _log) = slow_count_env(&fx, true);
    let kept = destroy(&fx.main, &clone, DestroyMode::KeepUnshipped, None).unwrap();
    let Destroyed::Kept { reason, .. } = kept else {
        panic!("GC removed a seat whose probe timed out");
    };
    // BUG-2957: the injected 2 s per-try limit binds every probe step, so under
    // load an earlier step (the submodule scan) can time out before the slow
    // count. Any timed-out read is the unknown verdict under test.
    // trace:BUG-2957 | ai:claude
    let unknown = |text: &str| {
        text.contains("could not be read")
            && [
                "unpushed commit count",
                "deadline elapsed",
                "did not finish within",
            ]
            .iter()
            .any(|why| text.contains(why))
    };
    assert!(unknown(&reason), "{reason}");
    assert!(clone.is_dir() && ref_exists(&fx.main, &pin));
    let error = end_session(id, false).unwrap_err().to_string();
    assert!(unknown(&error), "{error}");
    assert!(error.contains(&clone.display().to_string()), "{error}");
    assert!(crate::lease_path(&fx.main, id).exists());
    assert!(clone.is_dir() && ref_exists(&fx.main, &pin));
}

/// T4: the extra try never runs past the caller's deadline.
// trace:TASK-4023 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn task_2053_bwrap_task_4023_the_retry_stays_inside_the_callers_deadline() {
    if crate::test_env::run_path_isolated_test() || !bwrap_live() {
        return;
    }
    let fx = fixture();
    let clone = seat(&fx, "slow-deadline", "c0ffee402304");
    let (_env, log) = slow_count_env(&fx, false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let probe = probe_until(&fx.main, &clone, &[], Some(deadline));
    assert!(matches!(probe, Probe::Unknown(_)), "{probe:?}");
    assert!(std::time::Instant::now() < deadline + std::time::Duration::from_secs(1));
    assert_eq!(
        launches(&log),
        1,
        "the extra try did not fit and must be skipped"
    );
}
