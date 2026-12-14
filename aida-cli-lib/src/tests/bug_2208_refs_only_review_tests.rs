//! BUG-2208: a Refs-only slice PR of a multi-PR spec (commit subjects end in
//! `(Refs SPEC-ID)`, never `(SPEC-ID)`) must still get a reviewer: the
//! auto-queue files a review story that covers the spec without completing
//! it, `queue work PR-N --role reviewer` resolves the spec ahead of a stray
//! headline mention or a superseded member, and a fallback that still cannot
//! resolve says why.
// trace:TASK-1955 | ai:claude (BUG-2208)

// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::*;
use aida_core::{Relationship, RelationshipType, Requirement, RequirementsStore};

fn spec(id: &str) -> Requirement {
    let mut req = Requirement::new(format!("{id} title"), String::new());
    req.spec_id = Some(id.to_string());
    req
}

fn rel(rel_type: RelationshipType, target: &Requirement) -> Relationship {
    Relationship {
        rel_type,
        target_id: target.id,
        created_at: None,
        created_by: None,
    }
}

/// The PR-2826 shape: every subject is `(Refs TASK-1955)` and one headline
/// mentions BUG-2130 in prose.
fn slice_messages() -> Vec<String> {
    vec![
        "[AI:claude] fix(review): slice 7 sweep items, part 1 (Refs TASK-1955)\n\nbody".into(),
        "[AI:claude] style(test): rustfmt the BUG-2130 identity tests (Refs TASK-1955)".into(),
        "[AI:claude] fix(test): ratchet (Refs TASK-1955)\n\n* trace line (TASK-2017)".into(),
    ]
}

#[test]
fn refs_only_commits_are_a_slice_of_their_spec_not_zero_coverage() {
    let cov = review_coverage_from_commits(&slice_messages());
    assert!(cov.delivered.is_empty(), "{cov:?}");
    assert_eq!(cov.slice_refs, vec!["TASK-1955".to_string()]);
    // The body trailer stays informational; the prose mention is not a spec.
    assert_eq!(cov.referenced, vec!["TASK-2017".to_string()]);
    // The BUG-776 gate counts the slice, so the story is filed.
    assert_eq!(
        auto_queue_skip_reason(
            true,
            Some(2826),
            Some(cov.delivered.len() + cov.slice_refs.len())
        ),
        None
    );
}

#[test]
fn a_delivered_trailer_wins_over_a_refs_trailer_for_the_same_spec() {
    let msgs = vec![
        "[AI:claude] fix: part 1 (Refs TASK-7)".to_string(),
        "[AI:claude] fix: last part (TASK-7)".to_string(),
        "[AI:claude] fix: side work (Refs TASK-8)".to_string(),
    ];
    let cov = review_coverage_from_commits(&msgs);
    assert_eq!(cov.delivered, vec!["TASK-7".to_string()]);
    assert_eq!(cov.slice_refs, vec!["TASK-8".to_string()]);
    assert!(cov.referenced.is_empty());
}

#[test]
fn a_spec_superseded_into_another_candidate_is_dropped() {
    let mut store = RequirementsStore::new();
    let mut sweep = spec("TASK-1955");
    let mut folded = spec("BUG-2130");
    let unrelated = spec("BUG-9");
    sweep
        .relationships
        .push(rel(RelationshipType::Supersedes, &folded));
    store.requirements.push(sweep.clone());
    store.requirements.push(folded.clone());
    store.requirements.push(unrelated);
    assert_eq!(
        crate::pr_lookup::reduce_to_most_specific_specs(
            &store,
            &["BUG-2130".into(), "TASK-1955".into()]
        ),
        vec!["TASK-1955".to_string()]
    );
    // The reciprocal edge alone is enough too.
    sweep.relationships.clear();
    folded
        .relationships
        .push(rel(RelationshipType::SupersededBy, &sweep));
    store.requirements[0] = sweep;
    store.requirements[1] = folded;
    assert_eq!(
        crate::pr_lookup::reduce_to_most_specific_specs(
            &store,
            &["TASK-1955".into(), "BUG-2130".into()]
        ),
        vec!["TASK-1955".to_string()]
    );
    // Unrelated specs are still both kept (real ambiguity).
    assert_eq!(
        crate::pr_lookup::reduce_to_most_specific_specs(
            &store,
            &["TASK-1955".into(), "BUG-9".into()]
        )
        .len(),
        2
    );
}

/// A fake `gh` whose `pr view --json title,commits` answer is `tsv`.
fn fake_gh(dir: &std::path::Path, tsv: &str) -> std::path::PathBuf {
    let path = dir.join("gh");
    crate::test_exec::write_executable(&path, format!("#!/bin/sh\nprintf '%s\\n' '{tsv}'\n"));
    path
}

#[test]
fn a_refs_only_pr_resolves_to_its_spec_over_a_headline_mention() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(
        dir.path(),
        "[AI:claude] fix(review): slice 7 (Refs TASK-1955)\t\
         [AI:claude] style(test): rustfmt the BUG-2130 identity tests (Refs TASK-1955)",
    );
    let _gh = crate::test_env::EnvVarGuard::set("AIDA_TEST_GH_BINARY", &gh);
    let store = RequirementsStore::new();
    assert_eq!(
        crate::pr_lookup::resolve_pr_to_spec(dir.path(), 2826, &store).unwrap(),
        "TASK-1955"
    );
}

#[test]
fn reviewer_fallback_that_cannot_resolve_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(
        dir.path(),
        "[AI:claude] fix: two things\t[AI:claude] fix: a (TASK-1)\t[AI:claude] fix: b (TASK-2)",
    );
    let root = dir.path().join("aida-store");
    let storage = Storage::new(&root);
    crate::test_env::home_fixture_backend(&root)
        .unwrap()
        .save(&RequirementsStore::default())
        .unwrap();
    let _gh = crate::test_env::EnvVarGuard::set("AIDA_TEST_GH_BINARY", &gh);
    let err = crate::queue_cmd::resolve_queue_work_plan(
        &storage,
        "u",
        Some("PR-77"),
        None,
        false,
        true,
        false,
        Some("reviewer"),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("no queued review story for PR-77"), "{err}");
    assert!(
        err.contains("reviewing without a story failed too")
            && err.contains("multiple backing specs: TASK-1, TASK-2"),
        "{err}"
    );
    // BUG-2217: the refusal names the fix.
    assert!(err.contains("aida pr auto-queue-review"), "{err}");
}

/// TASK-2255: the whole auto-queue path on a Refs-only range files a review
/// story linked to the spec with `covers` and never with `implements`, so
/// merging the slice cannot complete the spec. `gh` and `aida` are recording
/// fakes; the commit range is a real repository's `main..feat`.
// trace:TASK-1955 | ai:claude (TASK-2255)
#[test]
fn bug_2885_refs_only_range_respects_session_end_publications() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&["checkout", "-q", "-b", "feat"]);
    git(&[
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "[AI:claude] fix(review): slice 1 (Refs TASK-77)",
    ]);
    git(&[
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "[AI:claude] test: slice 1 tests (Refs TASK-77)",
    ]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/acme/widget.git",
    ]);
    let mut specs = RequirementsStore::default();
    specs.requirements.push(spec("BUG-77"));
    specs.requirements[0].status = aida_core::RequirementStatus::Approved;
    let store = repo.join(".aida-store");
    git(&["init", "-q", "-b", "aida-store", ".aida-store"]);
    std::fs::create_dir_all(repo.join(".aida")).unwrap();
    std::fs::write(
        repo.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    crate::test_env::home_fixture_backend(&store)
        .unwrap()
        .save(&specs)
        .unwrap();

    let gh = dir.path().join("gh");
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\n\
         case \"$1 $2\" in\n\
         'pr list') printf '42\\tslice 1\\thttps://github.com/acme/widget/pull/42\\tfeat\\n' ;;\n\
         'pr view') printf '{\"state\":\"OPEN\",\"title\":\"slice 1\",\"baseRefName\":\"main\",\"headRefName\":\"feat\",\"headRefOid\":\"%s\"}\\n' \"$(cat live-head 2>/dev/null)\" ;;\n\
         *) exit 1 ;;\n\
         esac\n",
    );
    let log = dir.path().join("aida.log");
    let aida = dir.path().join("aida");
    crate::test_exec::write_executable(
        &aida,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
             if [ \"$1\" = add ]; then echo 'Added: STORY-900 - review'; fi\n",
            log.display()
        ),
    );
    let _gh = crate::test_env::EnvVarGuard::set("AIDA_TEST_GH_BINARY", &gh);
    let _aida = crate::kernel::test_aida_exe::set(aida);

    let outcome = try_auto_queue_pr_review_unbumped(
        &repo,
        "feat",
        "session-task-2255",
        AutoQueueOrigin::PrSkill,
    );
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        outcome.review_spec.as_deref(),
        Some("STORY-900"),
        "{}\n{calls}",
        outcome.summary
    );
    assert!(
        calls
            .lines()
            .any(|l| l.starts_with("add ") && l.contains("Review PR-42: slice 1")),
        "{calls}"
    );
    assert!(
        calls
            .lines()
            .any(|l| l == "rel add STORY-900 TASK-77 --type covers"),
        "{calls}"
    );
    assert!(
        !calls.contains("implements") && !calls.contains("implemented-by"),
        "a Refs-only slice must never implement its spec:\n{calls}"
    );
    assert!(
        calls
            .lines()
            .any(|l| l.starts_with("queue add STORY-900 --for reviewer")),
        "{calls}"
    );
    // Committed receipts from a separate node; this checkout has no local verdict.
    let mut fixture = include_str!("fixtures/bug_2885_publications.jsonl").lines();
    let receipt = store.join("reviews/v1/changes/PR-42/publications/legacy-node/00000000-0000-0000-0000-000000000001.json");
    std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
    std::fs::write(store.join("reviews/v1/nodes.json"), fixture.next().unwrap()).unwrap();
    let refusal = fixture.next().unwrap();
    let approval = fixture.next().unwrap();
    let fix = "CHANGES REQUESTED. Fix the review findings.";
    let proceed = "APPROVED. Continue to the merge checks.";
    let origin = AutoQueueOrigin::SessionEnd;
    for (published, head, expected) in [
        (Some(refusal), "1", Some(fix)),
        (Some(approval), "1", Some(proceed)),
        (Some(refusal), "2", None),
        (None, "1", None),
        (Some("{}"), "1", None),
    ] {
        match published {
            Some(body) => std::fs::write(&receipt, body).unwrap(),
            None => std::fs::remove_file(&receipt).unwrap(),
        }
        git(&["-C", ".aida-store", "add", "-A", "reviews"]);
        git(&["-C", ".aida-store", "commit", "-qm", "publish verdict"]);
        std::fs::write(repo.join("live-head"), head.repeat(40)).unwrap();
        std::fs::write(&log, "").unwrap();
        let outcome = try_auto_queue_pr_review_unbumped(&repo, "feat", "fixture", origin);
        let calls = std::fs::read_to_string(&log).unwrap();
        if let Some(expected) = expected {
            let summary = format!("PR-42 at 111111111111: {expected}");
            assert_eq!(outcome.summary, summary);
            assert!(matches!(outcome.status, AutoQueueStatus::AlreadyReviewed));
            assert!(outcome.review_spec.is_none() && calls.is_empty(), "{calls}");
        } else {
            assert!(calls.contains("queue add STORY-900"), "{calls}");
        }
    }
    // Exercise the SessionEnd handoff with evidence only in this node's ledger.
    // trace:BUG-2885 | ai:codex
    std::fs::remove_file(&receipt).unwrap();
    let commit_receipts = || {
        git(&["-C", ".aida-store", "add", "-A", "reviews"]);
        git(&["-C", ".aida-store", "commit", "-qm", "update publications"]);
    };
    commit_receipts();
    let verdicts = repo.join(".aida/review-verdicts");
    std::fs::create_dir_all(&verdicts).unwrap();
    let path = verdicts.join("PR-42.json");
    let local = serde_json::json!({"verdict": "approved", "reviewed_sha": "1".repeat(40)});
    crate::gate::ledger::record_verdict_at(&path, local.as_object().unwrap(), None).unwrap();
    let handoff = || {
        std::fs::write(&log, "").unwrap();
        let outcome = try_auto_queue_pr_review_unbumped(&repo, "feat", "fixture", origin);
        (outcome, std::fs::read_to_string(&log).unwrap())
    };
    let (outcome, calls) = handoff();
    assert!(calls.is_empty(), "ledger-only approval filed: {calls}");
    assert!(matches!(outcome.status, AutoQueueStatus::AlreadyReviewed));
    assert_eq!(outcome.summary, format!("PR-42 at 111111111111: {proceed}"));
    let files = |case: &str| {
        let (outcome, calls) = handoff();
        assert!(
            calls
                .lines()
                .any(|line| line.starts_with("queue add STORY-900 --for reviewer")),
            "{case}: {}\n{calls}",
            outcome.summary
        );
    };
    let ledger = repo.join(".aida/gate-ledger/PR-42.jsonl");
    let clean = std::fs::read_to_string(&ledger).unwrap();
    let mut next: serde_json::Value = serde_json::from_str(clean.lines().last().unwrap()).unwrap();
    next["seq"] = (next["seq"].as_u64().unwrap() + 1).into();
    let append = |event: &serde_json::Value, ending: &str| {
        std::fs::write(&ledger, format!("{clean}{event}{ending}")).unwrap();
    };
    let mut malformed = next.clone();
    malformed["record"]["sweep_pending"] = "false".into();
    append(&malformed, "\n");
    files("non-boolean delivery marker");
    malformed = next.clone();
    malformed["record"]["findings"] = "malformed".into();
    append(&malformed, "\n");
    files("malformed findings");
    append(&next, "");
    files("torn tail without a newline");
    std::fs::write(&ledger, format!("{clean}{{\"torn\n")).unwrap();
    files("malformed ledger line");
    std::fs::write(&ledger, &clean).unwrap();
    super::LOCAL_BUDGET.with(|budget| budget.set(Some((1, 1))));
    files("exhausted ledger budget");
    super::LOCAL_BUDGET.with(|budget| budget.set(None));
    std::fs::create_dir(&path).unwrap();
    files("legacy verdict path is a directory");
    std::fs::remove_dir(&path).unwrap();
    let real = repo.join("real-verdicts");
    std::fs::rename(&verdicts, &real).unwrap();
    std::os::unix::fs::symlink(&real, &verdicts).unwrap();
    files("symlinked verdict directory");
    std::fs::remove_file(&verdicts).unwrap();
    files("missing verdict directory");
    std::fs::rename(&real, &verdicts).unwrap();
    std::fs::write(repo.join("live-head"), "2".repeat(40)).unwrap();
    files("new head");
    std::fs::write(repo.join("live-head"), "1".repeat(40)).unwrap();
    std::fs::write(&receipt, "{}").unwrap();
    commit_receipts();
    files("unreadable shared publication");

    let mut refused = next;
    refused["record"]["verdict"] = "request-changes".into();
    refused["record"]["findings"] = serde_json::json!(["A blocking finding"]);
    append(&refused, "\n");
    std::fs::remove_file(&receipt).unwrap();
    commit_receipts();
    let (outcome, calls) = handoff();
    assert!(calls.is_empty(), "ledger-only refusal filed: {calls}");
    assert_eq!(outcome.summary, format!("PR-42 at 111111111111: {fix}"));
    refused["record"]["verdict"] = "rejected".into();
    refused["record"]["sweep_pending"] = false.into();
    append(&refused, "\n");
    let (outcome, calls) = handoff();
    assert!(calls.is_empty(), "ledger-only rejection filed: {calls}");
    assert_eq!(
        outcome.summary,
        "PR-42 at 111111111111: REJECTED. Do not merge."
    );

    // A verdict at the head: the drain still needs a real review request.
    std::fs::write(&receipt, refusal).unwrap();
    git(&["-C", ".aida-store", "add", "-A", "reviews"]);
    git(&["-C", ".aida-store", "commit", "-qm", "publish verdict"]);
    std::fs::write(&log, "").unwrap();
    let drain = AutoQueueOrigin::Drain;
    let outcome = try_auto_queue_pr_review_unbumped(&repo, "feat", "fixture", drain);
    assert_eq!(outcome.review_spec.as_deref(), Some("STORY-900"));
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("queue add STORY-900"), "{calls}");
    // Session end moves the branch's spec only if the PR covers a spec.
    git(&["branch", "bug-77-empty", "main"]);
    git(&["branch", "bug-77-slice", "feat"]);
    let script = std::fs::read_to_string(&gh).unwrap();
    for (branch, message, moved) in [
        ("bug-77-gone", "cannot read commits", false),
        ("bug-77-empty", "trailers", false),
        ("bug-77-slice", fix, true),
    ] {
        crate::test_exec::write_executable(&gh, script.replace("feat", branch));
        let outcome = crate::live_work::try_auto_queue_pr_review(&repo, branch, "fixture", origin);
        let specs = crate::test_env::home_fixture_storage(&store)
            .load()
            .unwrap();
        let status = &specs.get_requirement_by_spec_id("BUG-77").unwrap().status;
        let in_progress = *status == aida_core::RequirementStatus::InProgress;
        assert_eq!(in_progress, moved, "{branch}: {}", outcome.summary);
        assert!(outcome.summary.contains(message), "{}", outcome.summary);
    }
    let pending = r#"{"verdict":"approved","reviewed_sha":"1234","sweep_pending":true}"#;
    assert!(reviewed_head_summary("PR-42", "1234", pending).is_none());
    let rejected = r#"{"verdict":"rejected","reviewed_sha":"1234"}"#;
    let summary = reviewed_head_summary("PR-42", "1234", rejected).unwrap();
    assert!(summary.ends_with("REJECTED. Do not merge."), "{summary}");
}
