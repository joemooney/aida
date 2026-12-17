use super::{merge, Caller::*, Entry, MergeError, ShipRefusal};
use crate::forge::{fake::RecordingForge, CheckOutcome::*, *};
use crate::test_git::submodule::{commit, git, repo};
use crate::{full_tier::FULL_MARKER, gate::test_support::AmbientGuard};
use std::sync::{Arc, Mutex};

#[test]
fn story_2914_full_tier_at_merge() {
    const GATE: &str = ".aida/config.toml";
    const ADD: &str = "add the `ci:full` label to run it, then try again";
    const MISSING: &str = "no full-tier CI run exists";
    const CUSTOM: &str = "custom.txt";
    #[rustfmt::skip]
    let scenarios = [
        (Drain, "", "empty", None, Some((MISSING, ADD))), (Drain, "", "other", Some(Passed), Some((MISSING, ADD))),
        (Drain, "", "pending", Some(Pending), Some(("has not finished", "try again when it has finished"))),
        (Drain, "", "failed", Some(Failed), Some(("is red", ADD))),
        (Drain, "", "offline", None, Some(("could not be read (offline)", "try again"))),
        (Drain, "", "unpinned", None, Some(("its head is not pinned, so its CI cannot be judged", "retry with a pinned head"))),
        (Drain, GATE, "fast", Some(Passed), Some((GATE, ADD))), (Drain, GATE, "full", Some(Passed), None),
        (Drain, "notes.txt", "fast", Some(Passed), None), (Drain, "notes.txt", "unreadable", None, Some(("paths could not be read", ADD))),
        (Drain, CUSTOM, "gate-added", Some(Passed), Some((CUSTOM, ADD))),
        (Drain, CUSTOM, "gate-removed", Some(Passed), None),
        (Drain, CUSTOM, "gate-repaired", Some(Passed), None),
        (Drain, "", "unreadable-tiers", None, Some(("cannot read CI tiers", "try again"))),
        (Train, "", "fast", Some(Passed), None), (Drain, "", "untiered", None, None), (Drain, "", "gitlab", None, None),
        (Ship, "", "fast", Some(Passed), Some((MISSING, ADD))), (Ship, "", "full", Some(Passed), None),
        (Drain, "", "fast", Some(Passed), Some((MISSING, ADD))), (Drain, "", "full", Some(Passed), None),
        (Burndown, "", "fast", Some(Passed), Some((MISSING, ADD))), (Burndown, "", "full", Some(Passed), None),
        (Release, "", "fast", Some(Passed), Some((MISSING, ADD))), (Release, "", "full", Some(Passed), None),
    ];
    let change = ChangeRef {
        id: 7,
        branch: "feat".into(),
        base: "main".into(),
        url: "".into(),
        title: None,
    };
    let mut failures = Vec::new();
    for (caller, path, scenario, outcome, refusal) in scenarios {
        let mut change = change.clone();
        let repo = repo();
        let root = repo.path();
        let mut operator = AmbientGuard::hermetic(root, None);
        operator.set_terminal(true);
        let write = |path, contents: &[u8]| {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents).unwrap();
            git(root, &["add", path]);
        };
        let mode = if path.is_empty() { "ci" } else { "review" };
        let config = format!("[landing]\nmode = '{mode}-gated'");
        let protected = format!("{config}\n[mandate.human_gates]\nprotected_paths = ['{CUSTOM}']");
        let with_gate = |enabled| if enabled { &protected } else { &config };
        write(GATE, with_gate(scenario == "gate-removed").as_bytes());
        let workflow = (scenario != "untiered")
            .then_some(FULL_MARKER)
            .unwrap_or("CI");
        let workflow = format!("name: '{workflow}'");
        let workflow = if scenario == "unreadable-tiers" {
            b"\xff"
        } else {
            workflow.as_bytes()
        };
        write(".github/workflows/ci.yml", workflow);
        let base = commit(root, "base");
        let cross_base = matches!(scenario, "gate-added" | "gate-removed" | "gate-repaired");
        if cross_base {
            change.base = "maint".into();
            git(root, &["branch", "maint", &base]);
            let cached = if scenario == "gate-repaired" {
                let invalid = format!("{config}\n[mandate.human_gates]\nprotected_paths = false");
                write(GATE, invalid.as_bytes());
                commit(root, "invalid cached gate on main")
            } else {
                base.clone()
            };
            git(root, &["update-ref", "refs/remotes/origin/main", &cached]);
            write(GATE, with_gate(scenario == "gate-added").as_bytes());
            commit(root, "update gate on main");
            git(root, &["switch", "maint"]);
        }
        git(root, &["switch", "-qc", "feat"]);
        let changed = (!path.is_empty()).then_some(path).unwrap_or("notes.txt");
        write(changed, b"# change");
        let head = commit(root, "head");
        let pinned = match scenario {
            "unreadable" => "0".repeat(40),
            "other" => base,
            _ => head.clone(),
        };
        git(root, &["remote", "add", "origin", "."]);
        let reads = Arc::<Mutex<Vec<String>>>::default();
        let log = Arc::clone(&reads);
        let ci_head = if scenario == "other" { &head } else { &pinned }.clone();
        let read = Arc::new(move |sha: &str| {
            log.lock().unwrap().push(sha.to_owned());
            anyhow::ensure!(scenario != "offline", "offline");
            let marker = if scenario == "fast" || cross_base {
                "ci-tier: fast"
            } else {
                FULL_MARKER
            };
            let checks = outcome
                .filter(|_| sha == ci_head)
                .into_iter()
                .flat_map(|status| [(marker, Passed), ("Build (ubuntu-latest)", status)])
                .map(|(name, outcome)| CommitCheck {
                    name: name.into(),
                    outcome,
                    run_id: Some("1".into()),
                    workflow_id: None,
                    cancelled: false,
                    job_id: None,
                    run_attempt: None,
                    run_in_progress: false,
                })
                .collect();
            Ok(CommitChecks {
                sha: sha.into(),
                checks,
            })
        });
        let mut forge = RecordingForge::new();
        let kind = if scenario == "gitlab" {
            ForgeKind::GitLab
        } else {
            ForgeKind::GitHub
        };
        forge.merges = Some(Arc::default());
        forge.checks = Some((kind, read));
        forge.metadata_base.clone_from(&change.base);
        forge.metadata_head = head;
        let opts = MergeOptions {
            match_head: (scenario != "unpinned").then(|| pinned.clone()),
            ..MergeOptions::squash()
        };
        let result = merge(
            &forge,
            root,
            caller,
            &Entry::capture(root),
            &change,
            &[],
            &opts,
            &mut crate::network_retry::NoopSink,
            &|_: &std::path::Path, _| Ok(Vec::new()),
        );
        let merged_ids = forge.merges.unwrap().lock().unwrap().clone();
        let ordinary = path == "notes.txt" && scenario == "fast";
        let skip = caller == Train
            || ordinary
            || (cross_base && scenario != "gate-added")
            || matches!(
                scenario,
                "untiered" | "gitlab" | "unpinned" | "unreadable-tiers"
            );
        let correct = match (refusal, &result) {
            (None, Ok(result)) => result.merged && merged_ids == [7],
            (Some((why, next)), Err(MergeError::Refused(ShipRefusal::CiRed, text))) => {
                merged_ids.is_empty()
                    && text.starts_with("PR-7 is not merged: ")
                    && text.contains(why)
                    && text.ends_with(next)
            }
            _ => false,
        };
        let reads = reads.lock().unwrap();
        if !correct || *reads != if skip { vec![] } else { vec![pinned] } {
            failures.push(format!("{caller:?} {path:?} {scenario}: {result:?}, reads {reads:?}, merges {merged_ids:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
