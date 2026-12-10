//! BUG-053: `aida add` in a contained session.
//!
//! A contained session can write the store worktree but not the main
//! checkout's `.git`, which holds the clone's node-local ID counter. The add
//! mints the final ID under the store write lock and leaves the new object for
//! the host to commit; `aida doctor` reports one still waiting after
//! [`crate::doctor_root::QUEUED_SPEC_MAX_AGE_MINUTES`]; the host sweep
//! commits it under the same ID.
//!
//! trace:BUG-B6B1278890774EF993D2EBC327862470-053 | ai:claude

use crate::doc_cmd::bug_2910_doc_add_tests::{added_id, run, stdout};
use aida_core::{db::DatabaseBackend, git_ops, object_store, work_binding};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The sandbox's `denyWrite` on `<main>/.git`, applied to every directory a
/// store write or commit would create files in; restored on drop.
struct DeniedGit(Vec<(PathBuf, std::fs::Permissions)>);

impl DeniedGit {
    fn new(main: &Path) -> Self {
        let git = main.join(".git");
        Self::deny([
            git.clone(),
            git.join("objects"),
            git.join("refs"),
            git.join("worktrees/-aida-store"),
        ])
    }

    fn deny(dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        DeniedGit(
            dirs.into_iter()
                .map(|d| {
                    let original = std::fs::metadata(&d).unwrap().permissions();
                    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
                    (d, original)
                })
                .collect(),
        )
    }
}

impl Drop for DeniedGit {
    fn drop(&mut self) {
        for (d, original) in &self.0 {
            let _ = std::fs::set_permissions(d, original.clone());
        }
    }
}

fn add_bug(store: &Path, title: &str) -> String {
    let backend = aida_core::GitBackend::new(store).unwrap();
    let mut req = aida_core::models::Requirement::new(title.into(), "fixture".into());
    req.req_type = aida_core::models::RequirementType::Bug;
    backend.add_requirement(req).unwrap().spec_id.unwrap()
}

fn linked_store_fixture(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf, String) {
    let (main, store) = linked_store(tmp);
    let node = work_binding::bootstrap(&store).unwrap().unwrap().node_id;
    (main, store, node)
}

fn linked_store(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let main = std::fs::canonicalize(tmp.path()).unwrap().join("main");
    std::fs::create_dir_all(main.join(".aida")).unwrap();
    std::fs::write(
        main.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(
        &main,
        &["worktree", "add", "-q", "-b", "aida-store", ".aida-store"],
    );
    let store = main.join(".aida-store");
    std::fs::create_dir_all(store.join("objects")).unwrap();
    std::fs::write(store.join("metadata.yaml"), "name: test\n").unwrap();
    git(&store, &["add", "."]);
    git(&store, &["commit", "-q", "-m", "seed store"]);
    // The host installs the store hooks once; a contained session only
    // verifies them.
    git_ops::resolve_store_hooks_dir(&store).unwrap();
    (main, store)
}

#[test]
fn contained_add_queues_a_final_id_that_doctor_reports_and_the_host_commits() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores directory write bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (main, store, node) = linked_store_fixture(&tmp);
    let host_first = add_bug(&store, "filed on the host");
    assert_eq!(host_first, format!("BUG-{node}-001"));
    let head_before = git(&store, &["rev-parse", "HEAD"]);

    let (queued_id, queued, findings) = {
        let _denied = DeniedGit::new(&main);
        assert!(aida_core::git_ops::store_commit_deferred_to_host(&store));
        let id = add_bug(&store, "filed in a contained session");
        // Readable in the same session, before any host commit.
        let loaded = aida_core::GitBackend::new(&store).unwrap().load().unwrap();
        assert!(loaded
            .requirements
            .iter()
            .any(|r| r.spec_id.as_deref() == Some(id.as_str())));
        let queued =
            crate::child_store_commit::queued_spec_objects(&store, std::time::Duration::ZERO);
        // Age the object past the doctor threshold.
        let rel = aida_core::object_store::relative_object_path(&id).unwrap();
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_secs(
                (crate::doctor_root::QUEUED_SPEC_MAX_AGE_MINUTES + 1) * 60,
            );
        std::fs::File::options()
            .write(true)
            .open(store.join(&rel))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let findings =
            crate::doctor_root::collect_doctor_findings(&main, &loaded, Some("store-worktree"))
                .unwrap();
        (id, queued, findings)
    };

    assert_eq!(queued_id, format!("BUG-{node}-002"));
    assert_eq!(
        git(&store, &["rev-parse", "HEAD"]),
        head_before,
        "a contained add must not commit"
    );
    let rel = aida_core::object_store::relative_object_path(&queued_id).unwrap();
    let stem = Path::new(&rel).file_stem().unwrap().to_str().unwrap();
    assert_eq!(
        queued.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        vec![stem]
    );
    assert!(
        findings
            .iter()
            .any(|f| f.id == "store-queued-specs" && f.summary.contains(stem)),
        "expected a store-queued-specs finding naming {stem}: {findings:?}"
    );

    // The host sweep commits it under the same ID.
    assert!(aida_core::git_ops::commit_pending_store_changes_on_host(&store).unwrap());
    let committed = git(&store, &["show", "--name-only", "--format=", "HEAD"]);
    assert!(
        committed.lines().any(|l| l == rel),
        "host commit must include {rel}: {committed}"
    );
    assert!(
        crate::child_store_commit::queued_spec_objects(&store, std::time::Duration::ZERO)
            .is_empty()
    );
    let loaded = aida_core::GitBackend::new(&store).unwrap().load().unwrap();
    assert!(loaded
        .requirements
        .iter()
        .any(|r| r.spec_id.as_deref() == Some(queued_id.as_str())));
    // The host's counter (still at 1) jumps past the contained mint.
    assert_eq!(add_bug(&store, "host again"), format!("BUG-{node}-003"));
}

#[test]
fn bug_2910_linked_doc_add_is_visible_before_and_after_host_sweep() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores directory write bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (main, store, _) = linked_store_fixture(&tmp);
    let spec = add_bug(&store, "Reference target");
    let head = git(&store, &["rev-parse", "HEAD"]);
    let counter = work_binding::counter_path(&store).unwrap();
    let before = std::fs::read(&counter).unwrap();
    let id = {
        let _denied = DeniedGit::new(&main);
        let added = stdout(run(
            &store,
            &["doc", "add", "--title", "Linked note", "--about", &spec],
        ));
        assert!(added.contains("Queued for the host to commit"), "{added}");
        let id = added_id(&added);
        let shown = stdout(run(&store, &["doc", "show", id]));
        assert!(
            shown.contains("Linked note") && shown.contains(&spec),
            "{shown}"
        );
        assert_eq!(git(&store, &["rev-parse", "HEAD"]), head);
        assert_eq!(std::fs::read(counter).unwrap(), before);
        id.to_owned()
    };
    assert!(git_ops::commit_pending_store_changes_on_host(&store).unwrap());
    let path = object_store::relative_object_path(&id).unwrap();
    let committed = git(&store, &["show", &format!("HEAD:{path}")]);
    let doc: aida_core::Requirement = serde_yaml::from_str(&committed).unwrap();
    let target = aida_core::GitBackend::new(&store)
        .unwrap()
        .get_requirement_by_spec_id(&spec)
        .unwrap()
        .unwrap();
    assert_eq!(doc.friendly_id(), id);
    assert_eq!(doc.relationships.len(), 1);
    assert_eq!(
        doc.relationships[0].rel_type,
        aida_core::RelationshipType::References
    );
    assert_eq!(doc.relationships[0].target_id, target.id);
}

// trace:BUG-2910 | ai:claude — acceptance 2, 3 and 4 on the linked layout:
// concurrent adds, a rolled-back write and an edit of a free-standing note,
// all under the contained `.git` denial, then the host sweep.
fn concurrent_doc_adds(store: &Path, spec: &str) -> [String; 2] {
    let (linked, free) = std::thread::scope(|scope| {
        let linked = scope.spawn(|| {
            run(
                store,
                &["doc", "add", "--title", "Linked note", "--about", spec],
            )
        });
        let free = run(store, &["doc", "add", "--title", "Free note"]);
        (linked.join().unwrap(), free)
    });
    [stdout(linked), stdout(free)]
}

fn doc_objects(store: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![store.join("objects/DOC")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

fn read_only_shard(store: &Path) -> DeniedGit {
    let shard = store.join("objects/DOC/000");
    std::fs::create_dir_all(&shard).unwrap();
    DeniedGit::deny([shard])
}

#[test]
fn bug_2910_linked_doc_adds_are_distinct_roll_back_and_edit_at_once() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores directory write bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (main, store, _) = linked_store_fixture(&tmp);
    let spec = add_bug(&store, "Reference target");
    let head = git(&store, &["rev-parse", "HEAD"]);
    let counter = work_binding::counter_path(&store).unwrap();
    let counter_before = std::fs::read(&counter).unwrap();
    let oplog = store.join("oplog.yaml");
    let ids = {
        let _denied = DeniedGit::new(&main);
        assert!(git_ops::store_commit_deferred_to_host(&store));
        // 1. Two concurrent adds get distinct IDs.
        let added = concurrent_doc_adds(&store, &spec);
        let ids = added.each_ref().map(|out| added_id(out).to_owned());
        assert_ne!(ids[0], ids[1], "{added:?}");
        for out in &added {
            assert!(out.contains("Queued for the host to commit"), "{out}");
        }
        // 2. A failed object write leaves no object and no oplog entry.
        let objects = doc_objects(&store);
        let oplog_before = std::fs::read(&oplog).ok();
        let out = {
            let _shard = read_only_shard(&store);
            run(
                &store,
                &["doc", "add", "--title", "Unwritable", "--about", &spec],
            )
        };
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("Failed to write"),
            "{out:?}"
        );
        assert_eq!(doc_objects(&store), objects);
        assert_eq!(std::fs::read(&oplog).ok(), oplog_before);
        // 3. The free-standing note takes an edit that shows at once.
        stdout(run(
            &store,
            &["edit", &ids[1], "--description", "Edited note"],
        ));
        let shown = stdout(run(&store, &["doc", "show", &ids[1]]));
        assert!(shown.contains("Edited note"), "{shown}");
        // A contained mint leaves the node-local counter untouched.
        assert_eq!(std::fs::read(&counter).unwrap(), counter_before);
        assert_eq!(git(&store, &["rev-parse", "HEAD"]), head);
        ids
    };
    // 4. The host sweep commits each document under its printed ID.
    assert!(git_ops::commit_pending_store_changes_on_host(&store).unwrap());
    for (id, title) in ids.iter().zip(["Linked note", "Free note"]) {
        let path = object_store::relative_object_path(id).unwrap();
        let committed = git(&store, &["show", &format!("HEAD:{path}")]);
        let doc: aida_core::Requirement = serde_yaml::from_str(&committed).unwrap();
        assert_eq!((doc.friendly_id(), doc.title.as_str()), (id.clone(), title));
    }
    let committed = git(&store, &["show", "--name-only", "--format=", "HEAD"]);
    assert_eq!(
        committed
            .lines()
            .filter(|l| l.starts_with("objects/DOC/"))
            .count(),
        2,
        "{committed}"
    );
    // The host's next mint passes both contained allocations.
    let host = stdout(run(&store, &["doc", "add", "--title", "Host note"]));
    assert!(!ids.iter().any(|id| id == added_id(&host)), "{host}");
}

#[test]
fn bug_2910_read_only_common_git_directory_names_host_retry() {
    assert_authoritative_write_refusal(false, &[false, true]);
}

#[test]
fn bug_2910_read_only_counter_staging_names_host_retry() {
    assert_authoritative_write_refusal(true, &[true]);
}

fn assert_authoritative_write_refusal(keep_sidecar: bool, deferred_modes: &[bool]) {
    use aida_core::allocation_authority::{write_mode, AllocationRole};

    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores directory write bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (main, store, _) = linked_store_fixture(&tmp);
    write_mode(&store, AllocationRole::Root, None).unwrap();
    // Directory permissions only prevent lock creation when the sidecar is absent.
    let counter = work_binding::counter_path(&store).unwrap();
    if !keep_sidecar {
        std::fs::remove_file(counter.with_extension("lock")).unwrap();
    }
    let before = std::fs::read(&counter).unwrap();
    let head = git(&store, &["rev-parse", "HEAD"]);
    let status = git(&store, &["status", "--porcelain"]);
    for &deferred in deferred_modes {
        let _denied = if deferred {
            DeniedGit::new(&main)
        } else {
            DeniedGit::deny([main.join(".git")])
        };
        assert_eq!(git_ops::store_commit_deferred_to_host(&store), deferred);
        for args in [
            ["doc", "add", "--title", "Refused note"].as_slice(),
            ["add", "--title", "Refused spec"].as_slice(),
        ] {
            assert_allocator_refusal(&store, args, "write");
        }
    }
    assert_eq!(std::fs::read(counter).unwrap(), before);
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&store, &["status", "--porcelain"]), status);
}

#[test]
fn bug_2910_contained_counter_read_refusal_names_host_retry() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores file permission bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (main, store, _) = linked_store_fixture(&tmp);
    let counter = work_binding::counter_path(&store).unwrap();
    let before = std::fs::read(&counter).unwrap();
    let permissions = std::fs::metadata(&counter).unwrap().permissions();
    let status = git(&store, &["status", "--porcelain"]);
    let head = git(&store, &["rev-parse", "HEAD"]);
    {
        let _denied = DeniedGit::new(&main);
        assert!(git_ops::store_commit_deferred_to_host(&store));
        std::fs::set_permissions(&counter, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_allocator_refusal(&store, &["doc", "add", "--title", "Refused note"], "read");
        std::fs::set_permissions(&counter, permissions).unwrap();
    }
    assert_eq!(std::fs::read(counter).unwrap(), before);
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&store, &["status", "--porcelain"]), status);
}

fn assert_allocator_refusal(store: &Path, args: &[&str], operation: &str) {
    let out = run(store, args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("ID allocation failed"),
        "{args:?}: {out:?}"
    );
    assert!(
        err.contains(&format!("Cannot {operation} the ID allocator state here"))
            && err.contains("Permission denied")
            && err.contains("retry from the host checkout"),
        "{args:?}: {err}"
    );
}

// trace:BUG-2910 | ai:codex — a registered legacy store has no binding or
// lock sidecar yet, so the lazy bootstrap creates the first lock.
#[test]
fn bug_2910_legacy_bootstrap_lock_refusal_names_host_retry() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores directory write bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (main, store) = linked_store(&tmp);
    std::fs::create_dir_all(store.join(".aida")).unwrap();
    std::fs::write(
        store.join(".aida/node.toml"),
        "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n",
    )
    .unwrap();
    std::fs::write(
        store.join(".aida/dispenser.toml"),
        "[mode.Distributed]\nnode_id='7'\n[sequences]\nDOC=3\n",
    )
    .unwrap();
    let head = git(&store, &["rev-parse", "HEAD"]);
    {
        let _denied = DeniedGit::deny([main.join(".git")]);
        assert_allocator_refusal(&store, &["doc", "add", "--title", "Refused note"], "write");
    }
    assert!(work_binding::load(&store).unwrap().is_none());
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), head);
}

// trace:BUG-2910 | ai:codex — the lock is taken; only the counter read fails.
#[test]
fn bug_2910_authoritative_counter_read_refusal_names_a_read() {
    use aida_core::allocation_authority::{write_mode, AllocationRole};
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores file permission bits");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (_main, store, _) = linked_store_fixture(&tmp);
    write_mode(&store, AllocationRole::Root, None).unwrap();
    let counter = work_binding::counter_path(&store).unwrap();
    let permissions = std::fs::metadata(&counter).unwrap().permissions();
    std::fs::set_permissions(&counter, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_allocator_refusal(&store, &["doc", "add", "--title", "Refused note"], "read");
    std::fs::set_permissions(&counter, permissions).unwrap();
}
