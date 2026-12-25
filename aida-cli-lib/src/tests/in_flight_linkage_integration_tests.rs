use super::*;

fn git(repo: &std::path::Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git on PATH");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A fresh repo on `main` with one initial commit.
fn init_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    git(&root, &["init", "--initial-branch=main", "--quiet"]);
    git(&root, &["config", "user.email", "t@example.com"]);
    git(&root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("README.md"), "init\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "chore: init"]);
    (tmp, root)
}

fn commit(root: &std::path::Path, file: &str, body: &str, subject: &str) {
    std::fs::write(root.join(file), body).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", subject]);
}

fn req(spec_id: &str) -> aida_core::Requirement {
    let mut r = aida_core::Requirement::new(format!("test {spec_id}"), String::new());
    r.spec_id = Some(spec_id.to_string());
    r
}

/// TASK-234: a mixed-state queue — one spec merged to main, one on a
/// feature branch, one with no commit — buckets into stuck /
/// awaiting / no_commit. Pure git, no gh.
#[test]
fn classify_buckets_mixed_state_queue() {
    let (_tmp, root) = init_repo();
    // STUCK: a commit on main referencing the spec.
    commit(&root, "a.txt", "x", "feat: stuck work (TASK-801) (#7)");
    // AWAITING: a commit on a feature branch, not merged to main.
    git(&root, &["checkout", "-q", "-b", "feature/x"]);
    commit(&root, "b.txt", "y", "feat: in-flight work (TASK-802)");
    git(&root, &["checkout", "-q", "main"]);

    let specs = [req("TASK-801"), req("TASK-802"), req("TASK-803")];
    let refs: Vec<&aida_core::Requirement> = specs.iter().collect();
    let b = classify_in_flight_specs(&refs, &root);

    assert_eq!(b.stuck.len(), 1, "one stuck spec");
    assert_eq!(b.stuck[0].0, "TASK-801");
    assert_eq!(b.stuck[0].1, Some(7), "squash PR parsed for the stuck spec");

    assert_eq!(
        b.awaiting.get("feature/x").map(|v| v.as_slice()),
        Some(&["TASK-802".to_string()][..])
    );

    assert_eq!(b.no_commit, vec!["TASK-803".to_string()]);
}

/// BUG-229: a Done spec whose referencing commit lives on BOTH the
/// reviewer-worktree snapshot branch (`pr-71`, left by `git fetch
/// origin pull/71/head:pr-71`) and the real PR-source branch
/// (`task-282`). The classifier must bucket it under the real
/// branch — picking the `pr-N` snapshot is what mis-rendered the row
/// as "no PR opened yet" while the PR was under review.
// trace:BUG-229 | ai:claude
#[test]
fn classify_prefers_pr_source_branch_over_reviewer_snapshot() {
    let (_tmp, root) = init_repo();
    git(&root, &["checkout", "-q", "-b", "task-282"]);
    commit(&root, "feature.txt", "work", "feat: ship it (TASK-282)");
    // The reviewer snapshot branch points at the SAME commit.
    git(&root, &["branch", "pr-71"]);
    git(&root, &["checkout", "-q", "main"]);

    let specs = [req("TASK-282")];
    let refs: Vec<&aida_core::Requirement> = specs.iter().collect();
    let b = classify_in_flight_specs(&refs, &root);

    assert_eq!(
        b.awaiting.get("task-282").map(|v| v.as_slice()),
        Some(&["TASK-282".to_string()][..]),
        "bucketed under the real PR-source branch, not the pr-N snapshot"
    );
    assert!(
        !b.awaiting.contains_key("pr-71"),
        "the `pr-71` reviewer snapshot must not drive the bucket key"
    );
}

/// BUG-229: when the ONLY branch containing the commit is a `pr-N`
/// reviewer snapshot (the real PR-source branch was pruned), the
/// classifier falls back to it rather than losing the spec — a
/// degraded but honest key, better than `(branch unknown)`.
// trace:BUG-229 | ai:claude
#[test]
fn classify_falls_back_to_pr_n_when_it_is_the_only_branch() {
    let (_tmp, root) = init_repo();
    git(&root, &["checkout", "-q", "-b", "pr-71"]);
    commit(&root, "snap.txt", "work", "feat: snapshot (TASK-283)");
    git(&root, &["checkout", "-q", "main"]);

    let specs = [req("TASK-283")];
    let refs: Vec<&aida_core::Requirement> = specs.iter().collect();
    let b = classify_in_flight_specs(&refs, &root);

    assert_eq!(
        b.awaiting.get("pr-71").map(|v| v.as_slice()),
        Some(&["TASK-283".to_string()][..]),
        "falls back to the pr-N branch when no real branch contains the commit"
    );
}

/// TASK-234: an empty queue yields three empty buckets — the
/// no-Done-items path.
#[test]
fn classify_handles_no_done_items() {
    let (_tmp, root) = init_repo();
    let b = classify_in_flight_specs(&[], &root);
    assert!(b.stuck.is_empty() && b.awaiting.is_empty() && b.no_commit.is_empty());
}

// trace:BUG-3007 | ai:codex
fn bug_3007_history(root: &std::path::Path) {
    commit(root, "a", "1", "old (BUG-1) (#6)");
    commit(root, "a", "2", "merged (BUG-1) (#7)");
    git(root, &["checkout", "-qb", "feature"]);
    commit(
        root,
        "b",
        "1",
        "shared (BUG-12)\n\nBody\u{1f} (BUG-2) (bug-3)",
    );
    git(root, &["checkout", "-q", "main"]);
}

#[test]
fn bug_3007_first_literal_match() {
    let (_tmp, root) = init_repo();
    bug_3007_history(&root);
    let specs = [req("BUG-1"), req("BUG-12"), req("BUG-3"), req("BUG-2")];
    let b = classify_in_flight_specs(&specs.iter().collect::<Vec<_>>(), &root);
    assert_eq!(b.stuck.len(), 1);
    assert_eq!(b.stuck[0].0, "BUG-1");
    assert_eq!(b.stuck[0].1, Some(7));
    assert_eq!(b.awaiting.len(), 1);
    assert_eq!(b.awaiting["feature"], ["BUG-12", "BUG-2"]);
    assert_eq!(b.no_commit, ["BUG-3"]);
    assert!(b.reopened.is_empty());
}

#[test]
fn bug_3007_counts_git_calls() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root) = init_repo();
    bug_3007_history(&root);
    git(&root, &["checkout", "-qb", "other"]);
    commit(&root, "c", "1", "second (BUG-4)");
    git(&root, &["checkout", "-q", "main"]);
    let bin = tempfile::tempdir().unwrap();
    let calls = bin.path().join("calls");
    crate::test_exec::write_executable(
        &bin.path().join("git"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nPATH=${{PATH#*:}} exec git \"$@\"\n",
            calls.display()
        ),
    );
    let _path = crate::test_env::EnvVarGuard::prepend_path(bin.path());
    let specs = [
        req("BUG-1"),
        req("BUG-2"),
        req("BUG-4"),
        req("BUG-12"),
        req("BUG-3"),
    ];
    let buckets = classify_in_flight_specs(&specs.iter().collect::<Vec<_>>(), &root);
    assert_eq!(buckets.awaiting.len(), 2);
    assert_eq!(buckets.awaiting["feature"], ["BUG-2", "BUG-12"]);
    assert_eq!(buckets.awaiting["other"], ["BUG-4"]);
    let log = std::fs::read_to_string(calls).unwrap();
    assert_eq!(
        log.lines().filter(|line| line.contains(" --grep ")).count(),
        1
    );
    assert_eq!(log.matches(" branch --all --contains ").count(), 2);
}

#[test]
fn bug_3007_ordered_lookups() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Barrier;

    let active = AtomicUsize::new(0);
    let pair = Barrier::new(2);
    let items = [0, 1, 2, 3, 4, 5, 6, 7, 8];
    let results = ordered_lookups(&items, 4, |&i| {
        assert!(active.fetch_add(1, SeqCst) < 4);
        // A worker must finish an earlier item before it can take item 4.
        if i == 0 || i == 4 {
            pair.wait();
        }
        active.fetch_sub(1, SeqCst);
        i
    });
    assert_eq!(results, items);
    assert!(ordered_lookups::<usize, ()>(&[], 4, |_| unreachable!()).is_empty());
    let caller = std::thread::current().id();
    assert_eq!(
        ordered_lookups(&[0], 4, |_| std::thread::current().id()),
        [caller]
    );
    assert!(
        std::panic::catch_unwind(|| ordered_lookups(&[0, 1], 4, |&i| assert_eq!(i, 0))).is_err()
    );
}

#[test]
fn bug_3007_branch_pr_lookups() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_tmp, root) = init_repo();
    let origin = "https://github.com/test/repo.git";
    git(&root, &["remote", "add", "origin", origin]);
    let fake = root.join("gh");
    crate::test_exec::write_executable(
        &fake,
        r#"#!/bin/sh
case "$4:$6" in
  first:open) printf '11\tOpen\thttps://example.com/11\tfirst\tmain\n' ;;
  second:merged) echo '[{"number":22}]' ;;
  first:merged) echo unexpected > unexpected ;;
  *:merged) echo '[]' ;;
esac
"#,
    );
    let _env =
        crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", fake.to_str().unwrap())]);
    let answers = lookup_awaiting(&root, &["first", "second", "third"]);
    assert!(matches!(&answers[0], (forge::ChangeLookup::Found(pr), None) if pr.id == 11));
    let merged = (forge::ChangeLookup::NoChange, Some((22, None)));
    assert_eq!(answers[1], merged);
    assert_eq!(answers[2], (forge::ChangeLookup::NoChange, None));
    assert!(!root.join("unexpected").exists());
}

// STORY-553: `aida review <SPEC>` surface classification. Pure — drives
// off a constructed GitLinkage + ChangeLookup, no repo needed.
fn linkage(
    shipped: bool,
    shipped_pr: Option<u64>,
    branch: Option<&str>,
    commits: usize,
) -> GitLinkage {
    GitLinkage {
        commits: (0..commits)
            .map(|i| (format!("sha{i}"), format!("s{i}"), format!("subj {i}")))
            .collect(),
        files: Vec::new(),
        shipped,
        branch: branch.map(|b| b.to_string()),
        other_branches: Vec::new(),
        branch_scan_truncated: None,
        files_scan_incomplete: false,
        commits_scan_incomplete: false,
        shipped_unknown: false,
        worktree_scan_incomplete: false,
        worktree: None,
        shipped_pr,
        repo: None,
    }
}

#[test]
fn review_surface_open_change_only_on_found() {
    let l = linkage(false, None, Some("story-553"), 2);
    let found = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 42,
        url: "https://example/pr/42".to_string(),
        branch: "story-553".to_string(),
        base: "main".to_string(),
        title: None,
    });
    match classify_review_surface(&l, Some(found)) {
        ReviewSurface::OpenChange { number, .. } => assert_eq!(number, 42),
        other => panic!("expected OpenChange, got {other:?}"),
    }
}

#[test]
fn review_surface_closed_pr_is_not_asserted_open() {
    // BUG-493: a closed/absent PR must degrade to BranchNoChange, never
    // be reported as an open change.
    for lookup in [
        crate::forge::ChangeLookup::NoChange,
        crate::forge::ChangeLookup::CliMissing,
        crate::forge::ChangeLookup::CliFailed("boom".into()),
        crate::forge::ChangeLookup::Unreachable("offline".into()),
    ] {
        let l = linkage(false, None, Some("story-553"), 3);
        match classify_review_surface(&l, Some(lookup)) {
            ReviewSurface::BranchNoChange { branch, commits } => {
                assert_eq!(branch, "story-553");
                assert_eq!(commits, 3);
            }
            other => panic!("expected BranchNoChange, got {other:?}"),
        }
    }
}

#[test]
fn review_surface_shipped_wins_over_branch() {
    let l = linkage(true, Some(7), Some("story-553"), 1);
    match classify_review_surface(&l, None) {
        ReviewSurface::Shipped { number } => assert_eq!(number, Some(7)),
        other => panic!("expected Shipped, got {other:?}"),
    }
}

#[test]
fn review_surface_local_when_no_branch() {
    let l = linkage(false, None, None, 0);
    assert!(matches!(
        classify_review_surface(&l, None),
        ReviewSurface::Local
    ));
}

// BUG-876: a pushed branch with an open PR is still the review surface after
// the implementing lease/worktree is gone. The forge spec lookup carries the
// PR head branch, so missing local branch linkage must not degrade to Local.
#[test]
fn review_surface_open_pr_by_spec_beats_missing_local_linkage() {
    let l = linkage(false, None, None, 0);
    let found = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 1679,
        url: "https://example/pr/1679".to_string(),
        branch: "story-818".to_string(),
        base: "main".to_string(),
        title: Some("[AI:codex] feat: work (STORY-818)".to_string()),
    });

    match classify_review_surface_forge_first(&l, Some(found), None) {
        ReviewSurface::OpenChange { branch, number, .. } => {
            assert_eq!(branch, "story-818");
            assert_eq!(number, 1679);
        }
        other => panic!("expected OpenChange from forge spec lookup, got {other:?}"),
    }
}

// BUG-876: holding vs releasing the lease must produce the same open-PR
// surface when the PR references the spec.
#[test]
fn review_surface_lease_present_and_absent_both_resolve_open_pr() {
    let spec_found = || {
        crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 1679,
            url: "https://example/pr/1679".to_string(),
            branch: "story-818".to_string(),
            base: "main".to_string(),
            title: None,
        })
    };
    let branch_found = || {
        crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 1679,
            url: "https://example/pr/1679".to_string(),
            branch: "story-818".to_string(),
            base: "main".to_string(),
            title: None,
        })
    };

    let lease_present = classify_review_surface_forge_first(
        &linkage(false, None, Some("story-818"), 1),
        Some(spec_found()),
        Some(branch_found()),
    );
    let lease_absent = classify_review_surface_forge_first(
        &linkage(false, None, None, 0),
        Some(spec_found()),
        None,
    );

    let surface_key = |surface: ReviewSurface| match surface {
        ReviewSurface::OpenChange { branch, number, .. } => (branch, number),
        other => panic!("expected OpenChange, got {other:?}"),
    };
    assert_eq!(surface_key(lease_present), surface_key(lease_absent));
}

// BUG-582: a finished (`Completed`) spec is NEVER reviews-awaiting, even
// when a lingering local branch still classifies as an OPEN review surface
// (the stale-Agent-tool-worktree false positive that put already-merged
// BUG-581 / PR-1048 back on the operator's seat). Constructed off the same
// GitLinkage + ChangeLookup seam the surface tests use — no repo/forge.
// trace:BUG-582 | ai:claude
#[test]
fn completed_spec_with_open_surface_is_not_review_awaiting() {
    // A genuinely-open PR surface — the legitimate "needs review" shape...
    let l = linkage(false, None, Some("worktree-agent-abc"), 2);
    let found = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 1048,
        url: "https://example/pr/1048".to_string(),
        branch: "worktree-agent-abc".to_string(),
        base: "main".to_string(),
        title: None,
    });
    let surface = classify_review_surface(&l, Some(found));
    assert!(
        matches!(surface, ReviewSurface::OpenChange { .. }),
        "precondition: lingering branch classifies as an open surface"
    );
    // ...but a Completed spec must STILL be excluded — the invariant.
    assert!(
        !spec_eligible_for_review_awaiting(aida_core::RequirementStatus::Completed, &surface),
        "Completed spec must never be reviews-awaiting, even with an open surface"
    );
    // Rejected (abandoned) is likewise excluded.
    assert!(!spec_eligible_for_review_awaiting(
        aida_core::RequirementStatus::Rejected,
        &surface
    ));
}

// BUG-582: the LEGITIMATE case must still pass — a Done spec with an open
// PR not yet merged IS reviews-awaiting. trace:BUG-582 | ai:claude
#[test]
fn done_spec_with_open_pr_is_still_review_awaiting() {
    let l = linkage(false, None, Some("story-553"), 2);
    let found = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 42,
        url: "https://example/pr/42".to_string(),
        branch: "story-553".to_string(),
        base: "main".to_string(),
        title: None,
    });
    let surface = classify_review_surface(&l, Some(found));
    for status in [
        aida_core::RequirementStatus::Done,
        aida_core::RequirementStatus::InProgress,
        aida_core::RequirementStatus::Approved,
    ] {
        assert!(
            spec_eligible_for_review_awaiting(status, &surface),
            "an active spec with an OPEN PR must remain reviews-awaiting"
        );
    }
}

// BUG-582: a merged (`Shipped`) surface is not a review even for an active
// status — the merged-PR signal drops it. trace:BUG-582 | ai:claude
#[test]
fn merged_surface_is_not_review_awaiting() {
    let l = linkage(true, Some(7), Some("story-553"), 1);
    let surface = classify_review_surface(&l, None);
    assert!(matches!(surface, ReviewSurface::Shipped { .. }));
    assert!(!spec_eligible_for_review_awaiting(
        aida_core::RequirementStatus::Done,
        &surface
    ));
}

// BUG-722 class (a): a spec whose only branch is the `aida-store` orphan
// requirements-store branch is NEVER reviews-awaiting — that branch is not a
// code-review target (the STORY-760 false positive). Even Done, even with a
// pushed branch that classifies as an open review surface. Pure — same
// GitLinkage seam the surface tests use, no repo/forge. trace:BUG-722
#[test]
fn store_branch_spec_is_not_review_awaiting() {
    let l = linkage(false, None, Some("aida-store"), 2);
    let surface = classify_review_surface(&l, None);
    assert!(
        matches!(surface, ReviewSurface::BranchNoChange { .. }),
        "precondition: the store branch classifies as an open branch surface"
    );
    assert_eq!(
        classify_human_review_bucket(aida_core::RequirementStatus::Done, false, false, &surface,),
        HumanReviewBucket::Excluded,
        "the aida-store store branch must never be reviews-awaiting"
    );
}

// BUG-722 class (b): a deferred spec with a live branch is NOT reviews-
// awaiting — a deferred spec is hidden from the human's seat exactly as
// `aida list` hides it (the TASK-963 false positive). trace:BUG-722
#[test]
fn deferred_spec_with_branch_is_not_review_awaiting() {
    let l = linkage(false, None, Some("forge-slice2-change-metadata"), 2);
    let surface = classify_review_surface(&l, None);
    assert_eq!(
        classify_human_review_bucket(
            aida_core::RequirementStatus::Draft,
            false, // not archived
            true,  // deferred
            &surface,
        ),
        HumanReviewBucket::Excluded,
        "a deferred spec is not a review gate even with a live branch"
    );
}

// BUG-722 class (c): an archived spec with a live branch is NOT reviews-
// awaiting — same view-state hide as `aida list`. trace:BUG-722
#[test]
fn archived_spec_with_branch_is_not_review_awaiting() {
    let l = linkage(false, None, Some("story-archived"), 2);
    let surface = classify_review_surface(&l, None);
    assert_eq!(
        classify_human_review_bucket(
            aida_core::RequirementStatus::InProgress,
            true,  // archived
            false, // not deferred
            &surface,
        ),
        HumanReviewBucket::Excluded,
        "an archived spec is not a review gate even with a live branch"
    );
}

// BUG-722 class (d): a draft spec with only a pushed WIP branch and no PR
// lands under `wip-branches`, NOT `reviews-awaiting` (operator decision
// 2026-07-12: nothing awaits a human until there's a PR or a Done claim).
// The same draft WITH an open PR is still a genuine review. trace:BUG-722
#[test]
fn draft_wip_branch_no_pr_is_wip_not_review_awaiting() {
    let l = linkage(false, None, Some("wip-draft"), 3);
    let surface = classify_review_surface(&l, None);
    assert!(
        matches!(surface, ReviewSurface::BranchNoChange { .. }),
        "precondition: a pushed branch with no PR is BranchNoChange"
    );
    assert_eq!(
        classify_human_review_bucket(aida_core::RequirementStatus::Draft, false, false, &surface,),
        HumanReviewBucket::WipBranch,
        "a draft with only a WIP branch and no PR is loose WIP, not a review gate"
    );
    // ...but the same draft WITH an open PR is a genuine review.
    let found = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 55,
        url: "https://example/pr/55".to_string(),
        branch: "wip-draft".to_string(),
        base: "main".to_string(),
        title: None,
    });
    let l2 = linkage(false, None, Some("wip-draft"), 3);
    let pr_surface = classify_review_surface(&l2, Some(found));
    assert_eq!(
        classify_human_review_bucket(
            aida_core::RequirementStatus::Draft,
            false,
            false,
            &pr_surface,
        ),
        HumanReviewBucket::ReviewsAwaiting,
        "a draft with an OPEN PR is a genuine review, not loose WIP"
    );
}

// BUG-539: `aida review <SPEC>` must short-circuit on a terminal/merged
// spec rather than re-running a full review + Approve/Request-changes menu.
#[test]
fn review_terminal_noop_short_circuits_completed_and_rejected() {
    assert!(
        review_is_terminal_noop(&RequirementStatus::Completed),
        "Completed (merged) work has nothing to review"
    );
    assert!(
        review_is_terminal_noop(&RequirementStatus::Rejected),
        "Rejected work has nothing to review"
    );
}

#[test]
fn review_terminal_noop_leaves_pre_merge_states_reviewable() {
    // Done is the normal pre-review state — must NOT short-circuit.
    for s in [
        RequirementStatus::Draft,
        RequirementStatus::Approved,
        RequirementStatus::Planned,
        RequirementStatus::InProgress,
        RequirementStatus::Done,
    ] {
        assert!(
            !review_is_terminal_noop(&s),
            "{s:?} still has a live review surface"
        );
    }
}

/// TASK-241: a spec nothing references — no commits, no trace files.
#[test]
fn linkage_for_never_touched_spec_is_empty() {
    let (_tmp, root) = init_repo();
    let l = collect_git_linkage(&root, &["TASK-804".to_string()]);
    assert!(l.commits.is_empty(), "no commits reference the spec");
    assert!(l.files.is_empty(), "no trace files reference the spec");
    assert!(!l.shipped);
}

/// TASK-241: a shipped spec — commit on main + a squash `(#NN)`
/// subject + a trace comment in a source file.
#[test]
fn linkage_for_shipped_spec() {
    let (_tmp, root) = init_repo();
    std::fs::write(root.join("touched.rs"), "// trace:TASK-805\nfn ship() {}\n").unwrap();
    commit(
        &root,
        "touched.rs",
        "// trace:TASK-805\nfn ship() {}\n",
        "feat: ship it (TASK-805) (#42)",
    );

    let l = collect_git_linkage(&root, &["TASK-805".to_string()]);
    assert_eq!(l.commits.len(), 1, "one referencing commit");
    assert!(l.shipped, "commit is an ancestor of main");
    assert_eq!(
        l.shipped_pr,
        Some(42),
        "PR number parsed from squash subject"
    );
    assert_eq!(l.files.len(), 1, "the trace comment was found");
    assert_eq!(l.files[0].0, "touched.rs");
}

/// TASK-241: an in-flight spec — commit on a feature branch, not on
/// main; the feature branch is reported and `shipped` is false.
#[test]
fn linkage_for_in_flight_spec() {
    let (_tmp, root) = init_repo();
    git(&root, &["checkout", "-q", "-b", "feature/y"]);
    commit(&root, "c.txt", "z", "feat: flying (TASK-806)");
    git(&root, &["checkout", "-q", "main"]);

    let l = collect_git_linkage(&root, &["TASK-806".to_string()]);
    assert_eq!(l.commits.len(), 1);
    assert!(!l.shipped, "commit is not on main");
    assert_eq!(l.branch.as_deref(), Some("feature/y"));
}

/// BUG-1528 (AC1): a spec whose ONLY branch uses the drain's `<spec-id>-work`
/// naming convention — the shape the report suspected the resolver missed.
// trace:BUG-1528 | ai:claude
#[test]
fn linkage_resolves_spec_id_work_suffix_branch() {
    let (_tmp, root) = init_repo();
    git(&root, &["checkout", "-q", "-b", "bug-1420-work"]);
    commit(&root, "c.txt", "z", "fix: something (BUG-1420)");
    git(&root, &["checkout", "-q", "main"]);

    let l = collect_git_linkage(&root, &["BUG-1420".to_string()]);
    assert_eq!(l.commits.len(), 1);
    assert!(!l.shipped);
    assert_eq!(
        l.branch.as_deref(),
        Some("bug-1420-work"),
        "must resolve the local <spec-id>-work branch, not report it missing"
    );
    assert!(l.other_branches.is_empty());
}

/// BUG-1528 (AC1/AC3/AC4): the exact BUG-1420 shape from the report — a
/// branch present locally (`bug-1420-work`) plus a SECOND, newer branch
/// referencing the same spec that only exists as a remote-tracking ref
/// (`bug-1420-round2`, simulating a branch never checked out locally).
/// Anchoring resolution on only the single newest referencing commit made
/// the local branch unreachable via `--contains <newest sha>` and yielded
/// `branch: None` → "branch not found locally" even though `git branch
/// --list` plainly shows it. The fix must (a) still resolve a branch,
/// naming the spec's own local branch when one matches, and (b) surface
/// the second branch rather than dropping it silently.
// trace:BUG-1528 | ai:claude
#[test]
fn linkage_branch_crossing_surfaces_all_matching_branches() {
    let (_tmp, root) = init_repo();

    // Local branch, older commit.
    git(&root, &["checkout", "-q", "-b", "bug-1420-work"]);
    commit(&root, "a.txt", "1", "fix: first pass (BUG-1420)");
    git(&root, &["checkout", "-q", "main"]);

    // A second branch, NEWER commit, present only as a remote-tracking ref
    // (never checked out locally) — the shape `git ls-remote` would show
    // but a purely-local resolver keyed on the newest commit would anchor
    // on exclusively.
    git(&root, &["checkout", "-q", "-b", "bug-1420-round2"]);
    // BUG-1591: make round2 STRICTLY newer so recency ordering always ranks
    // it first — the assertion below then pins the local-branch preference
    // instead of passing only when both commits share a timestamp.
    // trace:BUG-1591 | ai:claude
    std::thread::sleep(std::time::Duration::from_millis(1100));
    commit(&root, "b.txt", "2", "fix: round 2 (BUG-1420)");
    let sha = git(&root, &["rev-parse", "bug-1420-round2"]);
    git(&root, &["checkout", "-q", "main"]);
    git(&root, &["branch", "-D", "bug-1420-round2"]);
    git(
        &root,
        &["update-ref", "refs/remotes/origin/bug-1420-round2", &sha],
    );

    let l = collect_git_linkage(&root, &["BUG-1420".to_string()]);
    assert_eq!(l.commits.len(), 2, "both commits reference the spec");
    assert!(!l.shipped);
    assert_eq!(
        l.branch.as_deref(),
        Some("bug-1420-work"),
        "the spec's own local branch must resolve, not report not-found"
    );
    assert_eq!(
        l.other_branches,
        vec!["bug-1420-round2".to_string()],
        "the second branch-crossing branch must be surfaced, not dropped"
    );
}

/// BUG-816: the human-review "open PR" hint must name the branch explicitly.
/// `gh pr create --fill` infers from the caller's current branch, which fails
/// when the operator runs `aida review` from main.
#[test]
fn human_review_open_change_hint_is_branch_explicit() {
    let hint = review_open_change_hint(crate::forge::ForgeKind::GitHub, "bug-816", "main");
    assert!(hint.contains("git push -u origin bug-816"), "{hint}");
    assert!(
        hint.contains("gh pr create --head bug-816 --base main"),
        "{hint}"
    );
    assert!(hint.contains("git log -1 --format=%s bug-816"), "{hint}");
    assert!(!hint.contains("--fill"), "{hint}");
}

/// BUG-720: a spec whose ONLY referencing commit lives on the orphan
/// `aida-store` requirements-store branch — a cross-node store-lineage
/// merge commit that names the spec in a trailing paren group, exactly
/// the shape `aida db sync` produces (`merge: reconcile gitlab store
/// lineage (node-6 spock registrations) into unified store (SPEC-ID)`)
/// — must resolve to NO review branch, and specifically never to
/// `aida-store` itself (bare or remote-qualified, e.g. `gitlab/aida-store`
/// on a multi-hub project like STORY-760). Falling back to it made `aida
/// review` / `aida human review` offer to open a PR from the
/// requirements store as if it were a code change.
#[test]
fn linkage_for_spec_referenced_only_by_orphan_store_branch_has_no_branch() {
    let (_tmp, root) = init_repo();
    git(&root, &["checkout", "-q", "--orphan", "aida-store"]);
    std::fs::write(root.join("objects.yaml"), "id: TASK-808\n").unwrap();
    git(&root, &["add", "."]);
    git(
        &root,
        &[
            "commit",
            "-q",
            "-m",
            "merge: reconcile gitlab store lineage (node-6 spock registrations) \
                 into unified store (TASK-808)",
        ],
    );
    // A multi-hub project mirrors the orphan branch under more than one
    // remote (STORY-760); a synthetic remote-tracking ref reproduces the
    // exact candidate `git branch --all --contains` reported in the
    // observed bug: `gitlab/aida-store`, not just the bare local name.
    let sha = git(&root, &["rev-parse", "aida-store"]);
    git(
        &root,
        &["update-ref", "refs/remotes/gitlab/aida-store", &sha],
    );
    git(&root, &["checkout", "-q", "main"]);

    let l = collect_git_linkage(&root, &["TASK-808".to_string()]);
    assert_eq!(l.commits.len(), 1, "the store-lineage commit is found");
    assert!(!l.shipped, "the orphan branch is not an ancestor of main");
    assert_eq!(
        l.branch, None,
        "must never resolve to the orphan aida-store branch (bare or remote-qualified)"
    );
}

/// BUG-720: the guard predicate itself, isolated from git — a bare
/// `aida-store` and every remote-qualified short ref for it must match;
/// a real code branch that merely contains the substring must not.
#[test]
fn is_orphan_store_branch_matches_bare_and_remote_qualified_refs() {
    assert!(is_orphan_store_branch("aida-store"));
    assert!(is_orphan_store_branch("origin/aida-store"));
    assert!(is_orphan_store_branch("gitlab/aida-store"));
    assert!(is_orphan_store_branch("AIDA-STORE"), "case-insensitive");
    assert!(!is_orphan_store_branch("aida-store-backup"));
    assert!(!is_orphan_store_branch("feature/aida-store-migration"));
    assert!(!is_orphan_store_branch("main"));
}

/// BUG-550: `collect_git_linkage_opts(.., false)` — the path the widened
/// `aida human` reviews bucket uses — must still resolve the commit/branch/
/// shipped state (the only fields the review-surface classifier reads) while
/// SKIPPING the source-tree walk that populates `files`. That skip is what
/// keeps the now-wider candidate set fast on this hot command.
#[test]
fn linkage_opts_no_scan_keeps_review_state_drops_files() {
    let (_tmp, root) = init_repo();
    std::fs::write(root.join("touched.rs"), "// trace:TASK-807\nfn ship() {}\n").unwrap();
    commit(
        &root,
        "touched.rs",
        "// trace:TASK-807\nfn ship() {}\n",
        "feat: ship it (TASK-807) (#43)",
    );

    // With the tree scan ON, the trace comment is found (control).
    let scanned = collect_git_linkage_opts(&root, &["TASK-807".to_string()], true);
    assert_eq!(scanned.files.len(), 1, "scan ON finds the trace comment");

    // With it OFF, commit/shipped state is identical but `files` is empty.
    let lean = collect_git_linkage_opts(&root, &["TASK-807".to_string()], false);
    assert_eq!(lean.commits.len(), 1, "commit still resolved without scan");
    assert!(lean.shipped, "shipped state still computed without scan");
    assert_eq!(lean.shipped_pr, Some(43), "PR number still parsed");
    assert!(
        lean.files.is_empty(),
        "scan OFF skips the source-tree walk, so files stays empty"
    );
}

/// A fresh repo with `--initial-branch=<name>` and one initial
/// commit — used for the BUG-380 master-default coverage.
fn init_repo_on(branch: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    git(
        &root,
        &["init", &format!("--initial-branch={}", branch), "--quiet"],
    );
    git(&root, &["config", "user.email", "t@example.com"]);
    git(&root, &["config", "user.name", "Test"]);
    std::fs::write(root.join("README.md"), "init\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "chore: init"]);
    (tmp, root)
}

/// BUG-380: a repo whose default branch is `master` (no `main`
/// exists). The ancestor check must use `master`, not splice
/// `fatal: Not a valid object name 'main'` to stderr — and the
/// shipped commit must still be detected.
#[test]
fn linkage_for_shipped_spec_on_master_default_repo() {
    let (_tmp, root) = init_repo_on("master");
    commit(
        &root,
        "touched.rs",
        "// trace:BUG-380\nfn ship() {}\n",
        "fix: master default branch (BUG-380) (#380)",
    );

    let l = collect_git_linkage(&root, &["BUG-380".to_string()]);
    assert_eq!(l.commits.len(), 1, "one referencing commit");
    assert!(
        l.shipped,
        "commit on master should be shipped when master is the default branch"
    );
    assert_eq!(l.shipped_pr, Some(380));
}

/// BUG-380: regression — a `main`-default repo must keep working
/// the way it did before the resolver landed.
#[test]
fn linkage_for_shipped_spec_on_main_default_repo_unchanged() {
    let (_tmp, root) = init_repo_on("main");
    commit(
        &root,
        "touched.rs",
        "// trace:BUG-380\nfn ship() {}\n",
        "fix: main default still works (BUG-380) (#381)",
    );

    let l = collect_git_linkage(&root, &["BUG-380".to_string()]);
    assert_eq!(l.commits.len(), 1);
    assert!(l.shipped);
    assert_eq!(l.shipped_pr, Some(381));
}

/// BUG-380: the resolver picks the master ref when only master
/// exists, so the caller never passes a literal `"main"` to
/// `git merge-base --is-ancestor`.
#[test]
fn resolve_default_branch_picks_master_when_main_absent() {
    let (_tmp, root) = init_repo_on("master");
    assert_eq!(resolve_default_branch_ref(&root).as_deref(), Some("master"));
}

/// BUG-380: the resolver picks `main` on a main-default repo.
#[test]
fn resolve_default_branch_picks_main_when_present() {
    let (_tmp, root) = init_repo_on("main");
    assert_eq!(resolve_default_branch_ref(&root).as_deref(), Some("main"));
}

// BUG-1594 (PRIN-5): a bounded forge lookup that hit its ceiling renders as
// "timed out … state unknown", and a lookup the shared budget skipped as
// "skipped … state unknown" — never as "no PR opened yet".
// trace:BUG-1594 | ai:claude
#[test]
fn bug_1594_timed_out_and_skipped_lookups_render_as_unknown_not_absent() {
    let (state, url) = change_linkage_state_for(crate::forge::ChangeLookup::Unreachable(
        FORGE_LOOKUP_TIMED_OUT.to_string(),
    ));
    assert_eq!(state, ChangeLinkageState::TimedOut);
    assert!(url.is_none());
    let (plain, _) = change_linkage_state_for(crate::forge::ChangeLookup::Unreachable(
        "dial tcp: i/o timeout".to_string(),
    ));
    assert_eq!(plain, ChangeLinkageState::Unreachable);

    for state in [
        ChangeLinkageState::TimedOut,
        ChangeLinkageState::LookupSkipped,
    ] {
        let lines = format_change_linkage(crate::forge::ForgeKind::GitHub, &state);
        let text: String = lines.iter().map(|(_, v)| v.as_str()).collect();
        assert!(text.contains("state unknown"), "{state:?}: {text}");
        assert!(!text.contains("no PR opened"), "{state:?}: {text}");
    }
    let timed = format_change_linkage(
        crate::forge::ForgeKind::GitHub,
        &ChangeLinkageState::TimedOut,
    );
    assert!(timed[0].1.contains("timed out"), "{timed:?}");
}

// BUG-1594: the branch search is capped; past the cap the linkage records
// how much it covered instead of presenting a partial search as complete.
// trace:BUG-1594 | ai:claude
#[test]
fn bug_1594_branch_scan_past_cap_is_flagged_truncated() {
    let (_tmp, root) = init_repo();
    git(&root, &["checkout", "-q", "-b", "task-1594"]);
    let total = LINKAGE_BRANCH_SCAN_MAX_COMMITS + 3;
    for i in 0..total {
        commit(
            &root,
            "work.txt",
            &format!("{i}\n"),
            &format!("feat: step {i} (TASK-1594)"),
        );
    }
    let l = collect_git_linkage(&root, &["TASK-1594".to_string()]);
    assert_eq!(l.commits.len(), total);
    assert!(!l.shipped);
    assert_eq!(l.branch.as_deref(), Some("task-1594"));
    assert_eq!(
        l.branch_scan_truncated,
        Some((LINKAGE_BRANCH_SCAN_MAX_COMMITS, total))
    );
    let note = format_branch_scan_truncated_note(LINKAGE_BRANCH_SCAN_MAX_COMMITS, total);
    assert!(note.contains("incomplete"), "{note}");

    // Under the cap, the search is complete and says nothing.
    let (_tmp2, root2) = init_repo();
    git(&root2, &["checkout", "-q", "-b", "task-1595"]);
    commit(&root2, "w.txt", "1\n", "feat: one (TASK-1595)");
    let l2 = collect_git_linkage(&root2, &["TASK-1595".to_string()]);
    assert_eq!(l2.branch_scan_truncated, None);
    assert!(!l2.files_scan_incomplete);
}

// BUG-1594: the trace walk reports `complete = false` when its budget is
// already spent, and still finds hits (via the prefilter) when unbounded.
// trace:BUG-1594 | ai:claude
#[test]
fn bug_1594_trace_scan_budget_reports_incomplete() {
    let (_tmp, root) = init_repo();
    std::fs::write(
        root.join("lib.rs"),
        "// trace:TASK-1596 | ai:claude\nfn traced() {}\n",
    )
    .unwrap();
    std::fs::write(root.join("other.rs"), "fn untraced() {}\n").unwrap();
    let wanted: HashSet<String> = ["TASK-1596".to_string()].into_iter().collect();
    let (hits, complete) = scan_trace_graph_bounded(&root, &wanted, None);
    assert!(complete);
    assert_eq!(hits["TASK-1596"].len(), 1);
    assert_eq!(hits["TASK-1596"][0].symbol.as_deref(), Some("traced"));
    let (_, complete) = scan_trace_graph_bounded(&root, &wanted, Some(std::time::Duration::ZERO));
    assert!(!complete);
}

// trace:TASK-1338 | ai:codex
#[test]
fn task_1338_reopened_merge_is_not_an_auto_bump_missed_hint() {
    let (_tmp, root) = init_repo();
    commit(
        &root,
        "work.txt",
        "old",
        "fix: previous work (TASK-1338) (#7)",
    );
    let mut r = req("TASK-1338");
    r.set_status_from_str("Approved");
    aida_core::conflict::record_status_transition(&mut r, "joe", &RequirementStatus::Done);
    // Even an erroneous automatic Done rewrite cannot recommend replay.
    r.set_status_from_str("Done");
    aida_core::conflict::record_status_transition(
        &mut r,
        aida_core::conflict::AUTO_BUMP_AUTHOR,
        &RequirementStatus::Approved,
    );
    let buckets = classify_in_flight_specs(&[&r], &root);
    assert!(buckets.stuck.is_empty());
    assert_eq!(buckets.reopened, ["TASK-1338"]);
}
