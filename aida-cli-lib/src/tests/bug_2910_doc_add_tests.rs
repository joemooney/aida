// trace:BUG-2910 | ai:codex
use aida_core::{
    git_ops, object_store, work_binding, CachedGitBackend, DatabaseBackend, GitBackend,
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Output};

fn git(root: &Path, args: &[&str]) -> String {
    let mut git = crate::test_git::git_command();
    stdout(git.current_dir(root).args(args).output().unwrap())
        .trim()
        .to_owned()
}

pub(crate) fn stdout(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn backend(root: &Path) -> CachedGitBackend {
    let cache = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
    let inner = GitBackend::new(root)
        .unwrap()
        .with_dispenser(crate::load_dispenser(root).unwrap());
    CachedGitBackend::with_inner(inner, &cache.keep().join("cache.db")).unwrap()
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    fs::create_dir(&root).unwrap();
    crate::test_git::commit_fixture(&root);
    git(&root, &["config", "user.name", "fixture"]);
    git(&root, &["config", "user.email", "fixture@localhost"]);
    work_binding::bootstrap(&root).unwrap().unwrap();
    git_ops::resolve_store_hooks_dir(&root).unwrap();
    dir
}

fn read_only(dir: &Path, enabled: bool) {
    fs::set_permissions(
        dir,
        fs::Permissions::from_mode(if enabled { 0o555 } else { 0o755 }),
    )
    .unwrap();
}

#[test]
fn bug_2910_doc_cli_child() {
    let Some(args) = std::env::args().find(|arg| arg.starts_with('[')) else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    let root = std::env::current_dir().unwrap();
    let cli = crate::TEST_CLI
        .try_parse_from(std::iter::once("aida").chain(args.iter().map(String::as_str)))
        .unwrap();
    let crate::cli::Command::Registered(invocation) = cli.command;
    let backend = backend(&root);
    invocation
        .run_store(
            crate::cmdkit::StoreCtx::Git {
                store_path: &root,
                backend: &backend,
            },
            None,
        )
        .unwrap_or_else(|err| panic!("{err:#}"));
}

pub(crate) fn run(root: &Path, args: &[&str]) -> Output {
    std::process::Command::new(crate::test_exec::current_test_runner())
        .current_dir(root)
        .env("NO_COLOR", "1")
        .env_remove("AIDA_SESSION_ROLE")
        .args([
            "--exact",
            "doc_cmd::bug_2910_doc_add_tests::bug_2910_doc_cli_child",
            "--nocapture",
        ])
        // The JSON fixture is a second exact filter that matches no test name.
        .arg(serde_json::to_string(args).unwrap())
        .output()
        .unwrap()
}

pub(crate) fn added_id(output: &str) -> &str {
    let (_, added) = output
        .split_once("Added: ")
        .unwrap_or_else(|| panic!("{output}"));
    added.split_once(" - ").unwrap().0
}

#[test]
fn bug_2910_doc_add_uses_the_shared_save_path() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = fixture();
    let root = dir.path().join("store");
    let backend = backend(&root);
    let targets = ["First spec", "Second spec"].map(|title| {
        backend
            .add_requirement(aida_core::Requirement::new(title.into(), "Fixture".into()))
            .unwrap()
    });
    let [first, second] = targets
        .each_ref()
        .map(|row| row.spec_id.as_deref().unwrap());
    let head = git(&root, &["rev-parse", "HEAD"]);
    let git_dir = root.join(".git");
    let counter = work_binding::counter_path(&root).unwrap();
    let counter_before = fs::read(&counter).unwrap();
    read_only(&git_dir, true);
    let about = format!("{first},{second}");
    let args = ["doc", "add", "--title", "Linked doc", "--about", &about];
    let (linked, standalone) = std::thread::scope(|scope| {
        let linked = scope.spawn(|| run(&root, &args));
        let standalone = run(&root, &["doc", "add", "--title", "Standalone doc"]);
        (linked.join().unwrap(), standalone)
    });
    let linked = stdout(linked);
    let standalone = stdout(standalone);
    let linked_id = added_id(&linked);
    let standalone_id = added_id(&standalone);
    assert_ne!(linked_id, standalone_id);
    assert!(linked.contains("Queued for the host to commit"), "{linked}");
    let shown = stdout(run(&root, &["doc", "show", linked_id]));
    assert!(
        shown.contains("Linked doc") && shown.contains(first) && shown.contains(second),
        "{shown}"
    );
    stdout(run(
        &root,
        &["edit", standalone_id, "--description", "Edited note"],
    ));
    assert!(stdout(run(&root, &["doc", "show", standalone_id])).contains("Edited note"));
    assert_eq!(fs::read(counter).unwrap(), counter_before);
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    read_only(&git_dir, false);
    let path = object_store::relative_object_path(linked_id).unwrap();
    let invalid = root.join("objects/DOC/000/DOC-999.yaml");
    fs::write(&invalid, "{").unwrap();
    let refusal = git_ops::commit_pending_store_changes_on_host(&root).unwrap_err();
    assert!(refusal.to_string().contains("DOC-999.yaml does not parse"));
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    fs::remove_file(invalid).unwrap();
    assert!(git_ops::commit_pending_store_changes_on_host(&root).unwrap());
    let committed = git(&root, &["show", &format!("HEAD:{path}")]);
    let linked: aida_core::Requirement = serde_yaml::from_str(&committed).unwrap();
    assert_eq!(linked.friendly_id(), linked_id);
    assert_eq!(linked.relationships.len(), 2);
    for (rel, target) in linked.relationships.iter().zip(&targets) {
        assert_eq!(rel.rel_type, aida_core::RelationshipType::References);
        assert_eq!(rel.target_id, target.id);
    }
    let head = git(&root, &["rev-parse", "HEAD"]);
    let mut args = args;
    args[3] = "Host doc";
    let host = stdout(run(&root, &args));
    let host_id = added_id(&host);
    assert_ne!(host_id, linked_id);
    assert_ne!(host_id, standalone_id);
    assert!(
        host.contains(&format!(
            "Added: {host_id} - Host doc\n  About: {first}, {second}\n"
        )),
        "{host}"
    );
    assert_eq!(
        git(&root, &["rev-list", "--count", &format!("{head}..HEAD")]),
        "1"
    );
    let oplog = root.join("oplog.yaml");
    let before = fs::read(&oplog).unwrap();
    let shard = root.join("objects/DOC/000");
    fs::create_dir_all(&shard).unwrap();
    read_only(&git_dir, true);
    read_only(&shard, true);
    let out = run(
        &root,
        &["doc", "add", "--title", "Unwritable", "--about", first],
    );
    read_only(&shard, false);
    read_only(&git_dir, false);
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("Failed to write"),
        "{out:?}"
    );
    assert_eq!(backend.load().unwrap().requirements.len(), 5);
    assert_eq!(fs::read(&oplog).unwrap(), before);
}
