// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::*;

fn git(root: &std::path::Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

// trace:TASK-3885 | ai:codex
#[test]
fn task_3885_conventional_ship_rechecks_slices_for_gated_squash_head() {
    use aida_core::RequirementStatus::{Approved, Completed};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "bug-1"]);
    git(root, &["config", "user.email", "t@t.t"]);
    git(root, &["config", "user.name", "t"]);
    let tip_subject = "fix: pushed work (BUG-1)";
    git(root, &["commit", "-q", "--allow-empty", "-m", tip_subject]);
    let head = aida_core::git_ops::head_sha(root).unwrap();
    // The local ref can move without changing the gated forge head.
    git(
        root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "unrelated move (Refs BUG-1)",
        ],
    );

    let store_path = root.join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&store_path).unwrap();
    let mut parent = aida_core::Requirement::new("Parent".into(), String::new());
    parent.spec_id = Some("BUG-1".into());
    parent.status = Approved;
    let mut child = aida_core::Requirement::new("Slice".into(), String::new());
    child.spec_id = Some("TASK-2".into());
    child.status = Completed;
    parent.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::Parent,
        target_id: child.id,
        created_at: None,
        created_by: None,
    });
    let store = aida_core::RequirementsStore {
        requirements: vec![parent, child],
        ..Default::default()
    };
    aida_core::DatabaseBackend::save(&backend, &store).unwrap();

    let publication = finish::FinishPublication::for_pushed_subject("BUG-1", true, tip_subject);
    let derive = || {
        publication
            .squash_subject(
                root,
                &PrShipMetadata {
                    title: "fix: PR title (BUG-1)".into(),
                    body: String::new(),
                    number: None,
                },
                "bug-1",
                &head,
                false,
            )
            .unwrap()
    };

    let (subject, trailer) = derive();
    assert_eq!(subject.as_deref(), Some("fix: PR title (BUG-1)"));
    assert_eq!(trailer.ids, ["BUG-1"]);

    Storage::new(store_path)
        .update_atomically(|store| {
            store
                .get_requirement_by_spec_id_mut("TASK-2")
                .unwrap()
                .status = Approved;
        })
        .unwrap();
    let (subject, trailer) = derive();
    assert_eq!(subject.as_deref(), Some("fix: PR title (Refs BUG-1)"));
    assert!(trailer.ids.is_empty(), "{trailer:?}");
}

/// TASK-140: the squash subject must come from the PR BRANCH's head, not the
/// local cwd HEAD. Here cwd HEAD is `main` (an unrelated subject) while the
/// PR branch carries the real one — the function must return the branch's.
#[test]
fn branch_head_commit_message_reads_branch_not_cwd_head() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@t.t"]);
    git(root, &["config", "user.name", "t"]);
    std::fs::write(root.join("a"), "1").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "unrelated main-tip subject"]);
    // Feature branch with the REAL subject.
    git(root, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(root.join("b"), "2").unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &["commit", "-q", "-m", "the real PR subject (TASK-575)"],
    );
    // Back on main: cwd HEAD is now the unrelated tip — the bug condition.
    git(root, &["checkout", "-q", "main"]);

    let msg = branch_head_commit_message(root, "feature").expect("branch head readable");
    assert!(
        msg.contains("the real PR subject"),
        "must read the branch's commit, got: {msg}"
    );
    assert!(
        !msg.contains("unrelated main-tip"),
        "must NOT read cwd HEAD (main), got: {msg}"
    );
    // Unknown branch (no local, no origin) → None.
    assert!(branch_head_commit_message(root, "no-such-branch").is_none());
}

/// BUG-1957: `derive_pr_ship_squash_subject` returns the completion trailer
/// it derived (ids + provenance), store-qualified: a branch-name id completes
/// a plain spec, and is withheld (with a note) when the spec is closure-held.
// trace:BUG-1957 | ai:claude
#[test]
fn bug_1957_pr_ship_squash_subject_returns_completion_trailer() {
    // trace:BUG-1994 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@t.t"]);
    git(root, &["config", "user.name", "t"]);
    std::fs::write(root.join("a"), "1").unwrap();
    git(root, &["add", "a"]);
    git(root, &["commit", "-q", "-m", "wip"]);
    git(root, &["checkout", "-q", "-b", "task-1538-x"]);

    // trace:BUG-2515 | ai:codex — this fixture supplies GitHub metadata via gh.
    std::fs::create_dir(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();

    let bin = tempfile::tempdir().unwrap();
    crate::test_exec::write_executable(
        &bin.path().join("gh"),
        "#!/bin/sh\necho '{\"title\":\"fix: prose\",\"body\":\"\"}'\n",
    );
    let _path = crate::test_env::EnvVarGuard::prepend_path(bin.path());

    let save = |tags: &[&str]| {
        let mut req = aida_core::Requirement::new("t".to_string(), String::new());
        req.spec_id = Some("TASK-1538".to_string());
        req.req_type = aida_core::RequirementType::Task;
        req.status = aida_core::RequirementStatus::InProgress;
        for tag in tags {
            req.tags.insert(tag.to_string());
        }
        let store = aida_core::RequirementsStore {
            requirements: vec![req],
            ..Default::default()
        };
        let backend = crate::test_env::home_fixture_backend(&root.join(".aida-store")).unwrap();
        aida_core::DatabaseBackend::save(&backend, &store).unwrap();
    };

    save(&[]);
    let (subject, trailer) =
        derive_pr_ship_squash_subject(root, 1957, "task-1538-x", false).unwrap();
    assert_eq!(trailer.ids, vec!["TASK-1538".to_string()]);
    assert_eq!(trailer.source, pr_ship::TrailerSource::Branch);
    assert_eq!(subject.as_deref(), Some("fix: prose (TASK-1538)"));

    save(&[aida_core::pickability::CLOSURE_PENDING_TAG]);
    let (subject, trailer) =
        derive_pr_ship_squash_subject(root, 1957, "task-1538-x", false).unwrap();
    assert!(trailer.ids.is_empty(), "{trailer:?}");
    assert_eq!(trailer.source, pr_ship::TrailerSource::None);
    assert!(trailer.notes[0].contains("TASK-1538"), "{trailer:?}");
    // The PR title differs from the head commit subject, so a subject is
    // always produced here; the withheld id must not reach it.
    assert_eq!(subject.as_deref(), Some("fix: prose"));

    let (_, trailer) = derive_pr_ship_squash_subject(root, 1957, "task-1538-x", true).unwrap();
    assert!(trailer.ids.is_empty(), "{trailer:?}");

    // The dry-run output carries the provenance line after the plan.
    save(&[]);
    let out = pr_ship_dry_run_output("PLAN\n".to_string(), root, 1957, "task-1538-x", false);
    assert_eq!(
        out,
        "PLAN\n  · completion trailer (TASK-1538) — from the branch name; \
         this merge will complete TASK-1538\n"
    );
    let out = pr_ship_dry_run_output("PLAN\n".to_string(), root, 0, "task-1538-x", false);
    assert!(
        out.starts_with("PLAN\n  · completion trailer: not resolved — "),
        "{out}"
    );
    assert!(
        out.contains("PR title or branch name at merge time"),
        "{out}"
    );
}

/// BUG-1997: `derive_pr_ship_squash_subject` never returns None when spec IDs
/// are withheld, even when the normalized subject equals the branch-head commit
/// subject. If it returned None, `gh pr merge --squash` would fall back to its
/// default (the PR title on multi-commit PRs), resurrecting the withheld ID.
/// The PR metadata is passed in directly (no fake `gh` on the shared PATH).
// trace:BUG-1997 | ai:antigravity
// trace:BUG-1997 | ai:claude
#[test]
fn bug_1997_pr_ship_squash_subject_never_none_when_ids_withheld() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@t.t"]);
    git(root, &["config", "user.name", "t"]);
    std::fs::write(root.join("a"), "1").unwrap();
    git(root, &["add", "a"]);
    git(root, &["commit", "-q", "-m", "init"]);
    git(root, &["checkout", "-q", "-b", "fix-branch"]);

    let mut req = aida_core::Requirement::new("t".to_string(), String::new());
    req.spec_id = Some("TASK-1538".to_string());
    req.req_type = aida_core::RequirementType::Task;
    req.status = aida_core::RequirementStatus::InProgress;
    let store = aida_core::RequirementsStore {
        requirements: vec![req],
        ..Default::default()
    };
    let backend = crate::test_env::home_fixture_backend(&root.join(".aida-store")).unwrap();
    aida_core::DatabaseBackend::save(&backend, &store).unwrap();
    // The store save commits too, so the subject-matching head commit
    // ("fix: prose", the normalized clean title) comes after it.
    std::fs::write(root.join("a"), "2").unwrap();
    git(root, &["commit", "-q", "-am", "fix: prose"]);
    assert_eq!(
        branch_head_commit_message(root, "fix-branch").as_deref(),
        Some("fix: prose\n\n")
    );

    let pr = |title: &str, body: &str| PrShipMetadata {
        title: title.to_string(),
        body: body.to_string(),
        number: None,
    };

    // --no-complete: normalized is "fix: prose", equal to the head commit
    // subject. It must return Some("fix: prose"), NOT None.
    let (subject, trailer) = derive_pr_ship_squash_subject_from(
        root,
        &pr("fix: prose (TASK-1538)", ""),
        "fix-branch",
        true,
    )
    .unwrap();
    assert!(trailer.ids.is_empty(), "{trailer:?}");
    assert_eq!(
        subject.as_deref(),
        Some("fix: prose"),
        "must pass explicit subject when ids are withheld to prevent gh PR-title fallback"
    );

    // PR-body non-completing marker, no_complete = false.
    let (subject, trailer) = derive_pr_ship_squash_subject_from(
        root,
        &pr("fix: prose (TASK-1538)", "aida: no-complete"),
        "fix-branch",
        false,
    )
    .unwrap();
    assert!(trailer.ids.is_empty(), "{trailer:?}");
    assert_eq!(
        subject.as_deref(),
        Some("fix: prose"),
        "must pass explicit subject when body withholds completion"
    );

    // The title's ID does not resolve in the store, so it is stripped with
    // no note; the stripped ID still forces an explicit subject.
    let (subject, trailer) = derive_pr_ship_squash_subject_from(
        root,
        &pr("fix: prose (TASK-9999)", ""),
        "fix-branch",
        false,
    )
    .unwrap();
    assert!(
        trailer.ids.is_empty() && trailer.notes.is_empty(),
        "{trailer:?}"
    );
    assert_eq!(
        subject.as_deref(),
        Some("fix: prose"),
        "a stripped title ID must not reach main via gh's PR-title default"
    );

    // Negative: nothing withheld and the title equals the head subject, so
    // GitHub's default is already right and no explicit subject is needed.
    let (subject, trailer) =
        derive_pr_ship_squash_subject_from(root, &pr("fix: prose", ""), "fix-branch", false)
            .unwrap();
    assert!(trailer.ids.is_empty(), "{trailer:?}");
    assert_eq!(subject, None);
}

/// BUG-2163: the merge-time completion scan reads a squash subject's spec ids
/// from every trailing parenthesized group, skipping a final `(#N)` PR group.
/// These are the exact subjects of the merges whose specs were closed by hand
/// on 2026-10-15. The parser was not at fault (the BUG-1454 open-PR guard was),
/// so these lock the parser half of the contract in place.
// trace:BUG-2163 | ai:claude
#[test]
fn bug_2163_squash_subject_trailers_survive_a_pr_number_suffix() {
    use crate::pr_lookup::extract_pr_number_from_commit_subject;
    use crate::zen_drive_root::extract_spec_ids_from_commit;
    let ids = |s: &str| extract_spec_ids_from_commit(s);
    // `(SPEC) (#N)`
    let s = "[AI:codex] feat(regen): score environment seam adapters (TASK-1732) (#2666)";
    assert_eq!(ids(s), vec!["TASK-1732"]);
    assert_eq!(extract_pr_number_from_commit_subject(s), Some(2666));
    assert_eq!(
        ids("[AI:codex] feat(regen): report diagnostic gap trends (TASK-1733) (#2667)"),
        vec!["TASK-1733"]
    );
    assert_eq!(
        ids(
            "[AI:antigravity] fix(liveness): check start-time identity before killing \
             processes on agent stop and session end (BUG-2148) (#2676)"
        ),
        vec!["BUG-2148"]
    );
    // `(A B) (#N)`, and the comma-separated form.
    assert_eq!(
        ids("[AI:claude] fix(ship): x (TASK-1730 TASK-1731) (#2700)"),
        vec!["TASK-1730", "TASK-1731"]
    );
    assert_eq!(
        ids("[AI:claude] fix(ship): x (TASK-1730, TASK-1731) (#2700)"),
        vec!["TASK-1730", "TASK-1731"]
    );
    // One group per spec, then `(#N)`.
    assert_eq!(
        ids("fix: x (BUG-503) (BUG-504) (#794)"),
        vec!["BUG-503", "BUG-504"]
    );
    // `(SPEC)` with no PR suffix (a direct push / pr ship's own subject).
    let s = "[AI:codex] feat(regen): control batches and fresh scoring roots (TASK-1731)";
    assert_eq!(ids(s), vec!["TASK-1731"]);
    assert_eq!(extract_pr_number_from_commit_subject(s), None);
    // A bare `(#N)` credits nothing.
    assert!(ids("chore: bump deps (#2701)").is_empty());
}
