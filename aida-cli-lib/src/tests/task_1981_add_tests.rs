//! Agreed-ID add versus sync lock ordering. trace:TASK-1981 | ai:codex
use super::*;
use aida_core::{
    git_ops, id_identity::IdKey, object_store, BlockRegistry, DatabaseBackend, GitBackend,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn fixture(project: &Path, bound: bool, end: u32) -> (PathBuf, GitBackend, BlockRegistry) {
    let store = project.join(".aida-store");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "[id_format]\npolicy = \"blocks-only\"\n[block_allocation]\nauto_claim = false\n",
    )
    .unwrap();
    aida_core::git_ops::init(&store).unwrap();
    aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
    for (key, value) in [
        ("maintenance.auto", "false"),
        ("gc.auto", "0"),
        ("commit.gpgSign", "false"),
    ] {
        assert!(aida_core::git_ops::host_git_command(&store)
            .args(["config", key, value])
            .status()
            .unwrap()
            .success());
    }
    if bound {
        aida_core::work_binding::bootstrap(&store).unwrap();
    }
    crate::test_env::enroll_synthetic_home(&store).unwrap();
    let backend = aida_core::GitBackend::new(&store).unwrap();
    backend.save(&aida_core::RequirementsStore::new()).unwrap();
    let blocks_path = store.join("registry/blocks.yaml");
    let mut registry = aida_core::BlockRegistry::default();
    registry.blocks.push(aida_core::AgreedIdBlock {
        node_id: load_node_id(&store),
        owner: "test".into(),
        hostname: "host".into(),
        type_prefix: "TASK".into(),
        range_start: 100,
        range_end: end,
        next: 100,
        allocated_at: chrono::Utc::now(),
        pool_id: None,
    });
    registry.save(&blocks_path).unwrap();
    crate::doctor_cmd::ensure_store_tracked_runtime_gitignore(&store).unwrap();
    git_ops::add(&store, &["registry/blocks.yaml", ".gitignore"]).unwrap();
    aida_core::git_ops::commit(&store, "seed agreed-id block").unwrap();
    (store, backend, registry)
}

#[test]
fn task_1981_run_add_waits_for_sync_before_taking_blocks_lock_and_reloads_pointer() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    std::env::set_current_dir(project).unwrap();
    let (store, backend, mut registry) = fixture(project, false, 199);
    let blocks_path = store.join("registry/blocks.yaml");
    let cache = project.join("cache.db");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let contender = store.clone();
    let child = std::thread::spawn(move || {
        let cached = aida_core::CachedGitBackend::open(&contender, &cache).unwrap();
        let matches = (ADD.command)()
            .try_get_matches_from(["add", "--title", "barrier add", "--type", "task"])
            .unwrap();
        let ctx = crate::cmdkit::DispatchCtx {
            globals: None,
            store: Some(crate::cmdkit::StoreCtx::Git {
                store_path: &contender,
                backend: &cached,
            }),
        };
        ready_tx.send(()).unwrap();
        go_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        done_tx.send(run_add(&matches, &ctx).map(|_| ())).unwrap();
    });
    ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let before = aida_core::db::store_write_lock_contended_for(&store);
    aida_core::db::with_store_write_lock(&store, || {
        aida_core::BlockRegistry::with_dispense_lock(&blocks_path, || {
            let head = aida_core::git_ops::head_sha(&store)?;
            go_tx.send(()).unwrap();
            let started = Instant::now();
            while aida_core::db::store_write_lock_contended_for(&store) == before {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "add did not reach the outer store lock while sync held blocks.lock"
                );
                assert!(
                    done_rx.try_recv().is_err(),
                    "add escaped the sync transaction"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(aida_core::git_ops::head_sha(&store)?, head);
            assert_eq!(
                aida_core::BlockRegistry::load(&blocks_path)?.blocks[0].next,
                100
            );
            assert!(backend.load()?.requirements.is_empty());
            // A sync consumes one ID while add waits; add must see the new pointer.
            assert_eq!(registry.dispense("1", "TASK").unwrap().0, "TASK-100");
            registry.save(&blocks_path)?;
            aida_core::git_ops::add(&store, &["registry/blocks.yaml"])?;
            aida_core::git_ops::commit(&store, "sync advances allocation")?;
            Ok(())
        })
    })
    .unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(20))
        .unwrap()
        .unwrap();
    child.join().unwrap();
    assert_eq!(
        aida_core::BlockRegistry::load(&blocks_path).unwrap().blocks[0].next,
        102
    );
    let saved = backend.load().unwrap();
    assert_eq!(saved.requirements.len(), 1);
    assert_eq!(saved.requirements[0].spec_id.as_deref(), Some("TASK-101"));
    assert_eq!(saved.requirements[0].agreed_id.as_deref(), Some("TASK-101"));
}

// trace:BUG-3068 | ai:codex
#[test]
fn bug_3068_add_child() {
    if !std::env::args().any(|arg| arg == "add-task") {
        return;
    }
    let store = std::env::current_dir().unwrap().join(".aida-store");
    let inner = GitBackend::new(&store)
        .unwrap()
        .with_dispenser(crate::load_dispenser(&store).unwrap());
    let backend =
        aida_core::CachedGitBackend::with_inner(inner, &store.with_extension("db")).unwrap();
    let matches = (ADD.command)()
        .try_get_matches_from(["add", "--title", "new task", "--type", "task"])
        .unwrap();
    let ctx = crate::cmdkit::DispatchCtx {
        globals: None,
        store: Some(crate::cmdkit::StoreCtx::Git {
            store_path: &store,
            backend: &backend,
        }),
    };
    run_add(&matches, &ctx).unwrap_or_else(|e| panic!("{e:#}"));
}

fn add_task(project: &Path, success: bool) -> String {
    let output = std::process::Command::new(crate::test_exec::current_test_runner())
        .current_dir(project)
        .env("NO_COLOR", "1")
        .args([
            "--exact",
            "requirements_cli::task_1981_add_tests::bug_3068_add_child",
            "--nocapture",
            "add-task",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.success(), success, "{stderr}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
    stderr
}

fn committed_pointer(store: &Path, next: u32) -> Vec<u8> {
    let out = git_ops::host_git_command(store)
        .args(["show", "HEAD:registry/blocks.yaml"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let blocks: BlockRegistry = serde_yaml::from_slice(&out.stdout).unwrap();
    assert_eq!(blocks.blocks[0].next, next);
    assert_eq!(
        out.stdout,
        std::fs::read(store.join("registry/blocks.yaml")).unwrap()
    );
    assert!(git_ops::worktree_status_porcelain(store)
        .unwrap()
        .is_empty());
    out.stdout
}

#[test]
fn bug_3068_exhausted_block_commits_once() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let (store, backend, _) = fixture(project, true, 1099);
    let config = project.join(".aida/config.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        original.replace("blocks-only", "blocks-then-fallback"),
    )
    .unwrap();
    let mut rows = aida_core::RequirementsStore::new();
    for n in 100..1100 {
        let mut req = aida_core::Requirement::new("old".into(), String::new());
        let id = format!("TASK-{n}");
        if n % 2 == 0 {
            req.spec_id = Some(id);
        } else {
            req.spec_id = Some(format!("TASK-b6b1278890774ef993d2ebc327862470-{n}"));
            req.agreed_id = Some(id);
        }
        rows.requirements.push(req);
    }
    backend.save(&rows).unwrap();
    assert!(add_task(project, true).contains("skipped 1000 already-taken id(s)"));
    let saved = committed_pointer(&store, 1100);
    let second = add_task(project, true);
    assert!(!second.contains("already-taken"));
    assert!(second.contains("agreed-id block exhausted"));
    assert!(second.contains("aida db block claim --type TASK --size 100"));
    assert_eq!(committed_pointer(&store, 1100), saved);
    let filed = backend.load().unwrap();
    let new = filed.requirements.iter().filter(|r| r.title == "new task");
    assert_eq!(new.clone().count(), 2);
    for req in new {
        assert!(req.agreed_id.is_none());
        assert!(IdKey::parse(req.spec_id.as_deref().unwrap())
            .unwrap()
            .is_node_local());
    }
    std::fs::write(config, original).unwrap();
    assert!(add_task(project, false).contains("blocks-only"));
    assert_eq!(committed_pointer(&store, 1100), saved);
}

#[test]
fn bug_3068_padded_and_unreadable_then_free() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _, _) = fixture(dir.path(), false, 103);
    let mut req = aida_core::Requirement::new("old".into(), String::new());
    req.spec_id = Some("TASK-0100".into());
    let root = store.join("objects");
    let path = object_store::write_object(&root, &req).unwrap();
    let broken = path.with_file_name("TASK-101.yaml");
    git_ops::add(&store, &["objects"]).unwrap();
    git_ops::commit(&store, "seed objects").unwrap();
    std::fs::write(&broken, b"[").unwrap();
    let output = add_task(dir.path(), true);
    assert!(output.contains("skipped 2 already-taken id(s)"));
    assert!(output.contains("block running low"));
    assert_eq!(std::fs::read(&broken).unwrap(), b"[");
    std::fs::remove_file(broken).unwrap();
    committed_pointer(&store, 103);
    let added = object_store::read_object(&root, "TASK-102").unwrap();
    assert_eq!(added.agreed_id.as_deref(), Some("TASK-102"));
}

#[cfg(unix)]
#[test]
fn bug_3068_directory_error_spends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _, _) = fixture(dir.path(), false, 199);
    let before = committed_pointer(&store, 100);
    let blocked = store.join("objects/BUG");
    std::os::unix::fs::symlink(dir.path().join(".aida"), &blocked).unwrap();
    assert!(add_task(dir.path(), false).contains("Cannot enumerate"));
    std::fs::remove_file(blocked).unwrap();
    assert!(object_store::list_objects(&store.join("objects"))
        .unwrap()
        .is_empty());
    assert_eq!(committed_pointer(&store, 100), before);
}

#[test]
fn bug_3068_empty_store_takes_one() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _, _) = fixture(dir.path(), false, 199);
    assert!(!add_task(dir.path(), true).contains("already-taken"));
    committed_pointer(&store, 101);
    object_store::read_object(&store.join("objects"), "TASK-100").unwrap();
    assert_eq!(crate::shell_quote("release(v2)"), "'release(v2)'");
    assert_eq!(crate::shell_quote("TASK"), "TASK");
}
