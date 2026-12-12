//! STORY-2862: `aida list --launch-ready` keeps the approved specs the launch
//! preflight lets a lane start, by calling the preflight's own predicate.
// trace:STORY-2862 | ai:claude

use super::*;
use aida_core::{CachedGitBackend, DatabaseBackend, ExecutionMode, Requirement};

fn spec(spec: &str, status: RequirementStatus, mode: ExecutionMode) -> Requirement {
    let mut req = Requirement::new(format!("{spec} fixture"), String::new());
    req.spec_id = Some(spec.to_string());
    req.status = status;
    req.execution_mode = Some(mode);
    req
}

fn launch_ready_ids(backend: &CachedGitBackend) -> Vec<String> {
    let filter = aida_core::ListFilter {
        status: Some("Approved,Draft".to_string()),
        ..Default::default()
    };
    let mut rows = backend.list_summaries(&filter).unwrap();
    retain_launch_ready(backend, &mut rows);
    let mut ids: Vec<String> = rows.into_iter().filter_map(|r| r.spec_id).collect();
    ids.sort();
    ids
}

#[test]
fn story_2862_launch_ready_lists_drain_and_drive_until_guided_turns_drive() {
    let dir = tempfile::tempdir().unwrap();
    let (root, cache) = (dir.path().join("store"), dir.path().join("cache.db"));
    let backend = crate::test_env::home_fixture_cached_backend(&root, &cache).unwrap();
    use ExecutionMode::{Drain, Drive, Guided};
    let mut store = aida_core::RequirementsStore::new();
    store.requirements = vec![
        spec("TASK-1", RequirementStatus::Approved, Drain),
        spec("TASK-2", RequirementStatus::Approved, Drive),
        spec("TASK-3", RequirementStatus::Approved, Guided),
        spec("TASK-4", RequirementStatus::Draft, Drain),
    ];
    backend.save(&store).unwrap();
    assert_eq!(launch_ready_ids(&backend), ["TASK-1", "TASK-2"]);

    store.requirements[2].execution_mode = Some(Drive);
    backend.save(&store).unwrap();
    assert_eq!(launch_ready_ids(&backend), ["TASK-1", "TASK-2", "TASK-3"]);
}

#[test]
fn story_2862_launch_ready_implies_approved_and_refuses_another_status() {
    assert_eq!(
        launch_ready_status(true, None).unwrap().as_deref(),
        Some("approved")
    );
    assert_eq!(
        launch_ready_status(true, Some("Approved".into()))
            .unwrap()
            .as_deref(),
        Some("approved")
    );
    let err = launch_ready_status(true, Some("draft".into()))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--launch-ready") && err.contains("--status draft"),
        "{err}"
    );
    assert_eq!(
        launch_ready_status(false, Some("draft".into()))
            .unwrap()
            .as_deref(),
        Some("draft")
    );
}

// The distributed pre-pass must hand --launch-ready on to the git-backend
// dispatcher; only the legacy store refuses it.
#[test]
fn story_2862_launch_ready_continues_past_the_distributed_pre_pass() {
    use crate::cmdkit::{DispatchCtx, Flow, StoreCtx};
    use clap::CommandFactory;
    let matches = ListArgs::command()
        .try_get_matches_from(["list", "--launch-ready"])
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = StoreCtx::Distributed {
        store_path: dir.path(),
        project_root_hint: None,
    };
    let ctx = DispatchCtx {
        globals: None,
        store: Some(store),
    };
    assert_eq!(run_list(&matches, &ctx).unwrap(), Flow::Continue);
    let path = dir.path().join("requirements.db");
    let storage = aida_core::Storage::new(&path);
    let store = StoreCtx::Legacy {
        storage: &storage,
        requirements_path: &path,
    };
    let ctx = DispatchCtx {
        globals: None,
        store: Some(store),
    };
    let err = run_list(&matches, &ctx).unwrap_err().to_string();
    assert!(err.contains("--launch-ready"), "{err}");
}
