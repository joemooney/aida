// trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
use super::*;

const NODE_A: &str = "b6b1278890774ef993d2ebc327862470";
const NODE_B: &str = "0123456789abcdef0123456789abcdef";

fn home() -> NodeAliasMap {
    let mut map = NodeAliasMap::default();
    assert!(map.set("HOME", NODE_A).unwrap());
    map
}

#[test]
fn node_alias_label_validation() {
    assert_eq!(validate_label("home").unwrap(), "HOME");
    assert_eq!(validate_label("W2").unwrap(), "W2");
    for bad in [
        "H",
        "TOOLONGLABEL",
        "2HOME",
        "HO-ME",
        "a@b",
        "a.b",
        "",
        "CAFE",
        "BEEF12",
    ] {
        assert!(validate_label(bad).is_err(), "{bad} should be refused");
    }
    for prefix in ["TASK", "BUG", "STORY", "EPIC", "FR", "ADR", "SPEC", "PR"] {
        assert!(validate_label(prefix).is_err(), "{prefix} is a type prefix");
    }
}

#[test]
fn node_alias_rebind_to_another_node_refuses_naming_both() {
    let mut map = home();
    assert!(!map.set("home", NODE_A).unwrap(), "re-set is a no-op");
    let err = map.set("HOME", NODE_B).unwrap_err();
    assert!(err.contains(NODE_A) && err.contains(NODE_B), "{err}");
    // One current label per node: a second set is a rename, not a set.
    let err = map.set("LAPTOP", NODE_A).unwrap_err();
    assert!(err.contains("rename"), "{err}");
}

#[test]
fn node_alias_rename_retires_old_label_forever() {
    let mut map = home();
    assert!(map.rename("HOME", "DESK").unwrap());
    assert_eq!(map.current_label(NODE_A), Some("DESK"));
    // The retired label still resolves for input...
    assert_eq!(map.node_for_label("HOME"), Some(NODE_A));
    assert_eq!(
        map.expand("task-home-095").as_deref(),
        Some("TASK-B6B1278890774EF993D2EBC327862470-095")
    );
    // ...is never displayed...
    assert_eq!(
        map.display("TASK-B6B1278890774EF993D2EBC327862470-095", false),
        "TASK-DESK-095"
    );
    // ...and can never be bound to another node.
    let err = map.set("HOME", NODE_B).unwrap_err();
    assert!(err.contains("retired") && err.contains(NODE_A), "{err}");
    let mut other = map.clone();
    other.set("WORKBOX", NODE_B).unwrap();
    assert!(other.rename("WORKBOX", "HOME").is_err());
    // The same node may take its retired label back.
    assert!(map.rename("DESK", "HOME").unwrap());
    assert_eq!(map.current_label(NODE_A), Some("HOME"));
    assert_eq!(map.node_for_label("DESK"), Some(NODE_A));
}

#[test]
fn node_alias_round_trip_and_case() {
    let map = home();
    let canonical = "TASK-B6B1278890774EF993D2EBC327862470-095";
    let lower = "task-b6b1278890774ef993d2ebc327862470-095";
    let shown = map.display(lower, false);
    assert_eq!(shown, "TASK-HOME-095");
    assert_eq!(map.expand(&shown).as_deref(), Some(canonical));
    // Canonical display is upper-case on every surface.
    assert_eq!(map.display(lower, true), canonical);
    // A node with no alias displays canonically (upper-cased).
    let other = format!("BUG-{NODE_B}-001");
    assert_eq!(map.display(&other, false), other.to_ascii_uppercase());
    // Short / agreed / feature IDs pass through untouched.
    for id in ["TASK-095", "FR-1-042", "BUG-JM-001", "PR-12"] {
        assert_eq!(map.display(id, false), id);
        assert_eq!(map.expand(id), None);
    }
    // Unknown label never guesses.
    assert_eq!(map.expand("TASK-NOPE-001"), None);
}

#[test]
fn node_alias_malformed_file_reads_empty_and_refuses_write() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("registry")).unwrap();
    std::fs::write(dir.path().join(NODE_ALIASES_TOML_REL), "not = [valid").unwrap();
    assert_eq!(NodeAliasMap::load(dir.path()), NodeAliasMap::default());
    assert!(NodeAliasMap::load_strict(dir.path()).is_err());

    home().save(dir.path()).unwrap();
    assert_eq!(NodeAliasMap::load(dir.path()), home());
}

#[test]
fn node_alias_registered_node_id_guard_covers_set_and_rename() {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("registry")).unwrap();
    std::fs::write(
        dir.path().join("registry/nodes.toml"),
        "[[nodes]]\nid = \"w2\"\nuser_id = 1\nhostname = \"h\"\nregistered = \"2026-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    let before = home();
    // Rename onto a registered node id refuses.
    let mut renamed = before.clone();
    renamed.rename("HOME", "W2").unwrap();
    let err = refuse_colliding_labels(dir.path(), &before, &renamed).unwrap_err();
    assert!(err.to_string().contains("W2"), "{err}");
    // Set onto a registered node id refuses.
    let mut set = NodeAliasMap::default();
    set.set("W2", NODE_B).unwrap();
    assert!(refuse_colliding_labels(dir.path(), &NodeAliasMap::default(), &set).is_err());
    // An unrelated new label passes; bindings that already existed are not re-judged.
    let mut ok = before.clone();
    ok.rename("HOME", "DESK").unwrap();
    refuse_colliding_labels(dir.path(), &before, &ok).unwrap();
    refuse_colliding_labels(dir.path(), &set, &set).unwrap();
}

#[test]
fn node_alias_stored_id_guard_covers_spec_id_and_agreed_id() {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
    let dir = tempfile::tempdir().unwrap();
    let objects = dir.path().join("objects");
    let mut literal = crate::Requirement::new("t".into(), "b".into());
    literal.spec_id = Some("BUG-JM-001".into());
    crate::object_store::write_object(&objects, &literal).unwrap();
    let mut agreed = crate::Requirement::new("t".into(), "b".into());
    agreed.spec_id = Some(format!("TASK-{NODE_B}-001").to_ascii_uppercase());
    agreed.agreed_id = Some("task-ak-007".into());
    crate::object_store::write_object(&objects, &agreed).unwrap();

    let before = home();
    for (label, example) in [("JM", "BUG-JM-001"), ("ak", "TASK-AK-007")] {
        let mut set = NodeAliasMap::default();
        set.set(label, NODE_B).unwrap();
        let err = refuse_colliding_labels(dir.path(), &NodeAliasMap::default(), &set)
            .unwrap_err()
            .to_string();
        assert!(err.contains(example), "{err}");
        let mut renamed = before.clone();
        renamed.rename("HOME", label).unwrap();
        let err = refuse_colliding_labels(dir.path(), &before, &renamed)
            .unwrap_err()
            .to_string();
        assert!(err.contains(example), "{err}");
    }
    // A label that is no stored id's middle segment passes.
    let mut ok = before.clone();
    ok.rename("HOME", "DESK").unwrap();
    refuse_colliding_labels(dir.path(), &before, &ok).unwrap();
}

#[test]
fn node_alias_node_id_registration_refuses_current_and_retired_labels() {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
    let dir = tempfile::tempdir().unwrap();
    let mut map = home();
    map.rename("HOME", "DESK").unwrap();
    map.save(dir.path()).unwrap();
    for (id, kind) in [("DESK", "the node label"), ("home", "a retired node label")] {
        let err = refuse_node_id_colliding_with_label(dir.path(), id)
            .unwrap_err()
            .to_string();
        assert!(err.contains(kind) && err.contains(NODE_A), "{err}");
    }
    refuse_node_id_colliding_with_label(dir.path(), "JM2").unwrap();
    // No map file at all: nothing to collide with.
    let empty = tempfile::tempdir().unwrap();
    refuse_node_id_colliding_with_label(empty.path(), "HOME").unwrap();
}

#[test]
fn node_alias_text_parsers_keep_a_stored_literal_id() {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
    let canonical = format!("TASK-{NODE_A}-001").to_ascii_uppercase();
    {
        let _guard = install_for_thread(home());
        assert_eq!(expand_or_keep("TASK-HOME-001"), canonical);
    }
    // A stored `TASK-HOME-001` (e.g. from a node registered as HOME) wins.
    let _guard =
        install_for_thread_with_literals(home(), |id| id.eq_ignore_ascii_case("TASK-HOME-001"));
    assert_eq!(expand_or_keep("TASK-HOME-001"), "TASK-HOME-001");
    assert_eq!(
        expand_or_keep("TASK-HOME-002"),
        canonical.replace("-001", "-002")
    );
    assert_eq!(expand_or_keep("TASK-095"), "TASK-095");
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-046.ac8d44cf | ai:claude
#[test]
fn node_alias_stored_spec_ids_cover_spec_id_and_agreed_id() {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
    let dir = tempfile::tempdir().unwrap();
    let objects = dir.path().join("objects");
    let mut req = crate::Requirement::new("t".into(), "b".into());
    req.spec_id = Some("TASK-HOME-001".into());
    req.agreed_id = Some("task-ak-007".into());
    crate::object_store::write_object(&objects, &req).unwrap();
    let ids = stored_spec_ids(&objects);
    assert!(
        // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — numeric keys.
        ids.contains("TASK-HOME-1") && ids.contains("TASK-AK-7"),
        "{ids:?}"
    );
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-036.acc7fcab | ai:claude
#[test]
fn bare_id_local_twins_ignore_leading_zeros_and_agreed_ids() {
    let local = format!("BUG-{}-030", NODE_A.to_ascii_uppercase());
    for bare in ["BUG-030", "BUG-30", "bug-030"] {
        assert!(is_local_twin(bare, &local), "{bare}");
    }
    // The agreed id itself, another type, another number and an alias form
    // are never twins.
    for other in [
        "BUG-30",
        "TASK-B6B1278890774EF993D2EBC327862470-030",
        "BUG-HOME-030",
    ] {
        assert!(!is_local_twin("BUG-30", other), "{other}");
    }
    assert!(!is_local_twin("BUG-31", &local));
    assert!(!is_local_twin("BUG-HOME-030", &local), "not a bare id");
    let known = [
        "STORY-100",
        "STORY-B6B1278890774EF993D2EBC327862470-100",
        "TASK-123",
    ];
    assert_eq!(
        local_twins("STORY-100", known),
        vec!["STORY-B6B1278890774EF993D2EBC327862470-100".to_string()]
    );
    assert!(local_twins("TASK-123", known).is_empty());
    assert_eq!(local_id_key(&local), split_bare_id("BUG-30"));
    for not_local in ["BUG-30", "BUG-HOME-030", "TASK-1-096", "$TASK-1-1"] {
        assert_eq!(local_id_key(not_local), None, "{not_local}");
    }
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-036.Rendering | ai:claude
#[test]
fn bare_id_local_twin_candidates_use_the_allocator_padding() {
    let map = home();
    assert_eq!(
        map.local_twin_candidates("TASK-123"),
        vec!["TASK-B6B1278890774EF993D2EBC327862470-123".to_string()]
    );
    assert_eq!(
        map.local_twin_candidates("bug-30"),
        vec!["BUG-B6B1278890774EF993D2EBC327862470-030".to_string()]
    );
    // Display of a twin is the alias form, never the bare number.
    assert_eq!(
        map.display(&map.local_twin_candidates("STORY-100")[0], false),
        "STORY-HOME-100"
    );
    assert!(map.local_twin_candidates("STORY-HOME-100").is_empty());
    assert!(NodeAliasMap::default()
        .local_twin_candidates("TASK-1")
        .is_empty());
    // A twin is named by its agreed id when it has one, else its alias form.
    let twin = map.local_twin_candidates("STORY-100").remove(0);
    let _guard = install_for_thread(map);
    assert_eq!(local_twin_label(&twin, None), "STORY-HOME-100");
    assert_eq!(local_twin_label(&twin, Some(" ")), "STORY-HOME-100");
    assert_eq!(local_twin_label(&twin, Some("story-4120")), "STORY-4120");
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-036 | ai:claude
#[test]
fn alias_expansion_pads_the_sequence_like_the_allocator() {
    let map = home();
    for alias in ["BUG-HOME-36", "bug-home-036", "BUG-HOME-0036"] {
        assert_eq!(
            map.expand(alias).as_deref(),
            Some("BUG-B6B1278890774EF993D2EBC327862470-036"),
            "{alias}"
        );
    }
    assert_eq!(
        map.expand("TASK-HOME-1234").as_deref(),
        Some("TASK-B6B1278890774EF993D2EBC327862470-1234")
    );
}

#[test]
fn bare_id_tokens_skip_local_alias_and_legacy_node_forms() {
    let text = "See STORY-100, BUG-030.\nnot TASK-1-096 or BUG-HOME-030 or \
                TASK-B6B1278890774EF993D2EBC327862470-123 or X-1; (task-123)";
    assert_eq!(
        bare_id_tokens(text),
        vec![
            (1, "STORY-100".to_string()),
            (1, "BUG-030".to_string()),
            (2, "TASK-123".to_string()),
        ]
    );
}

#[cfg(feature = "native")]
fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[cfg(feature = "native")]
fn store_repo(origin_url: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| run_git(dir.path(), args);
    git(&["init", "-q", "-b", "aida-store"]);
    git(&["config", "user.email", "t@t.t"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(dir.path().join("README.md"), "seed").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "seed"]);
    git(&["remote", "add", "origin", origin_url]);
    dir
}

/// An origin that cannot be reached keeps the committed label and reports
/// it, instead of failing a write that already landed locally.
// trace:BUG-B6B1278890774EF993D2EBC327862470-025 | ai:claude
#[cfg(feature = "native")]
#[test]
fn node_alias_unreachable_origin_keeps_the_commit_and_reports_it() {
    let missing = tempfile::tempdir().unwrap();
    let origin = missing.path().join("no-such-hub.git");
    let dir = store_repo(origin.to_str().unwrap());
    let outcome = mutate_cas(dir.path(), "label node test", |map| map.set("HOME", NODE_A)).unwrap();
    let MutateCasOutcome::Committed { origin, branch, .. } = &outcome else {
        panic!("expected a commit, got {outcome:?}");
    };
    assert_eq!(branch, "aida-store");
    assert!(matches!(origin, OriginPublish::Unreached(_)), "{origin:?}");
    assert_eq!(NodeAliasMap::load(dir.path()), home());
    // A re-run sees the committed label rather than writing it again.
    let again = mutate_cas(dir.path(), "label node test", |map| map.set("HOME", NODE_A)).unwrap();
    assert_eq!(again, MutateCasOutcome::Unchanged);
}

// trace:BUG-B6B1278890774EF993D2EBC327862470-025 | ai:claude
#[cfg(feature = "native")]
#[test]
fn node_alias_reachable_origin_reports_pushed() {
    let hub = tempfile::tempdir().unwrap();
    let ok = crate::test_git::git_command()
        .args(["init", "-q", "--bare"])
        .arg(hub.path())
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let dir = store_repo(hub.path().to_str().unwrap());
    let outcome = mutate_cas(dir.path(), "label node test", |map| map.set("HOME", NODE_A)).unwrap();
    assert!(
        matches!(
            outcome,
            MutateCasOutcome::Committed {
                origin: OriginPublish::Pushed,
                ..
            }
        ),
        "{outcome:?}"
    );
}

// trace:BUG-2876 | ai:codex
#[cfg(feature = "native")]
type Callback = Box<dyn FnOnce(&Path)>;

#[cfg(feature = "native")]
type TestHook = std::cell::Cell<Option<Callback>>;

#[cfg(feature = "native")]
thread_local! {
    pub(super) static BEFORE_WRITE: TestHook = const { TestHook::new(None) };
    pub(super) static BEFORE_ROLLBACK: TestHook = const { TestHook::new(None) };
    pub(super) static AFTER_ROLLBACK: TestHook = const { TestHook::new(None) };
}

#[cfg(feature = "native")]
pub(super) fn run_hook(hook: &'static std::thread::LocalKey<TestHook>, repo: &Path) {
    if let Some(run) = hook.with(TestHook::take) {
        run(repo);
    }
}

#[cfg(feature = "native")]
fn set_hook(
    hook: &'static std::thread::LocalKey<TestHook>,
    callback: impl FnOnce(&Path) + 'static,
) {
    hook.with(|slot| slot.set(Some(Box::new(callback))));
}

/// c. A local pre-push hook that quotes a whole moved-ref table, edits a
/// tracked store file and refuses: the write is not rolled back, the edit
/// stays, and the push is reported as not reached.
// trace:BUG-3079 | ai:claude
#[cfg(all(feature = "native", unix))]
#[test]
fn bug_3079_refusing_hook_quoting_a_table_keeps_commit_and_edit() {
    use std::os::unix::fs::PermissionsExt;
    let hub = tempfile::tempdir().unwrap();
    run_git(hub.path(), &["init", "-q", "--bare", "-b", "aida-store"]);
    let store = store_repo(hub.path().to_str().unwrap());
    let repo = store.path();
    run_git(repo, &["push", "-q", "origin", "aida-store"]);
    let hook = repo.join(".git/hooks/pre-push");
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'uncommitted edit' >> README.md\necho 'To origin' >&2\necho ' ! [remote rejected] aida-store -> aida-store (incorrect old value provided)' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let outcome = mutate_cas(repo, "label node test", |map| map.set("HOME", NODE_A)).unwrap();
    let MutateCasOutcome::Committed { sha, origin, .. } = &outcome else {
        panic!("expected a commit, got {outcome:?}");
    };
    assert!(matches!(origin, OriginPublish::Unreached(_)), "{origin:?}");
    assert_eq!(&run_git(repo, &["rev-parse", "HEAD"]), sha);
    let readme = std::fs::read_to_string(repo.join("README.md")).unwrap();
    assert_eq!(readme, "seeduncommitted edit\n");
}

/// Installs a pre-push hook that appends `line` to `file` and passes, in a
/// store whose origin has really moved on (a true non-fast-forward race).
// trace:BUG-3079 | ai:claude
#[cfg(all(feature = "native", unix))]
fn bug_3079_passing_hook_on_moved_origin(
    file: &str,
    line: &str,
) -> (tempfile::TempDir, tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt;
    let (hub, store) = bug_2876_diverged_origin();
    let repo = store.path();
    let seed = run_git(repo, &["rev-parse", "HEAD"]);
    let hook = repo.join(".git/hooks/pre-push");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\nprintf '%s\\n' '{line}' >> '{file}'\nexit 0\n"),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    (hub, store, seed)
}

/// A passing pre-push hook edits another tracked file while the remote ref
/// really moved: our commit is taken back, the edit is kept byte for byte, and
/// the retry stops at the pending-changes refusal instead of dropping it.
// trace:BUG-3079 | ai:claude
#[cfg(all(feature = "native", unix))]
#[test]
fn bug_3079_passing_hook_editing_another_file_keeps_the_edit_on_a_real_race() {
    let (_hub, store, seed) = bug_3079_passing_hook_on_moved_origin("README.md", "hook edit");
    let repo = store.path();
    let err = mutate_cas(repo, "label node test", |map| map.set("HOME", NODE_A)).unwrap_err();
    assert!(crate::git_ops::is_dirty_store_refusal(&err), "{err:#}");
    let msg = err.to_string();
    assert!(msg.contains("pending store changes"), "{msg}");
    assert!(
        msg.ends_with(
            "Review and commit the pending store changes on the host, then retry the command"
        ),
        "{msg}"
    );
    assert_eq!(run_git(repo, &["rev-parse", "HEAD"]), seed);
    assert_eq!(NodeAliasMap::load(repo), NodeAliasMap::default());
    let readme = std::fs::read(repo.join("README.md")).unwrap();
    assert_eq!(readme, b"seedhook edit\n");
}

/// A passing pre-push hook edits the alias file itself while the remote ref
/// really moved: taking the commit back would lose that edit, so both the
/// commit and the edit stay, and the retry stops at the pending-changes refusal.
// trace:BUG-3079 | ai:claude
#[cfg(all(feature = "native", unix))]
#[test]
fn bug_3079_passing_hook_editing_the_alias_file_keeps_commit_and_edit() {
    let (_hub, store, seed) =
        bug_3079_passing_hook_on_moved_origin(NODE_ALIASES_TOML_REL, "# hook edit");
    let repo = store.path();
    let err = mutate_cas(repo, "label node test", |map| map.set("HOME", NODE_A)).unwrap_err();
    assert!(crate::git_ops::is_dirty_store_refusal(&err), "{err:#}");
    let msg = err.to_string();
    let head = run_git(repo, &["rev-parse", "HEAD"]);
    assert_ne!(head, seed, "our commit must stay");
    assert_eq!(run_git(repo, &["rev-parse", "HEAD~1"]), seed);
    assert!(msg.contains("pending store changes"), "{msg}");
    assert!(
        msg.ends_with(
            "Review and commit the pending store changes on the host, then retry the command"
        ),
        "{msg}"
    );
    assert!(run_git(repo, &["show", &format!("HEAD:{NODE_ALIASES_TOML_REL}")]).contains(NODE_A));
    let alias = std::fs::read_to_string(repo.join(NODE_ALIASES_TOML_REL)).unwrap();
    assert!(alias.ends_with("# hook edit\n"), "{alias}");
}

#[cfg(feature = "native")]
fn bug_2876_diverged_origin() -> (tempfile::TempDir, tempfile::TempDir) {
    let hub = tempfile::tempdir().unwrap();
    run_git(hub.path(), &["init", "-q", "--bare", "-b", "aida-store"]);
    let store = store_repo(hub.path().to_str().unwrap());
    let repo = store.path();
    run_git(repo, &["commit", "-qm", "origin advanced", "--allow-empty"]);
    run_git(repo, &["push", "origin", "aida-store"]);
    run_git(repo, &["reset", "--hard", "HEAD^"]);
    (hub, store)
}

#[cfg(feature = "native")]
fn bug_2876_failed_refresh(conflict: bool) {
    use crate::git_ops;
    let (hub, store) = bug_2876_diverged_origin();
    let repo = store.path();
    set_hook(&BEFORE_ROLLBACK, move |peer| {
        crate::db::with_store_write_lock(peer, || {
            if conflict {
                let mut map = NodeAliasMap::load_strict(peer)?;
                assert!(map.set("AWAY", NODE_B).unwrap());
                map.save(peer)?;
                run_git(peer, &["add", NODE_ALIASES_TOML_REL]);
            } else {
                std::fs::write(peer.join("README.md"), "peer change")?;
                run_git(peer, &["add", "README.md"]);
            }
            run_git(peer, &["commit", "-qm", "peer change"]);
            Ok(())
        })
        .unwrap();
        run_git(
            peer,
            &[
                "config",
                "remote.origin.uploadpack",
                "echo fetch offline >&2; exit 1",
            ],
        );
    });
    let set = |map: &mut NodeAliasMap| map.set("HOME", NODE_A);
    let err = mutate_cas(repo, "label node test", set).unwrap_err();
    let msg = err.to_string();
    for detail in [
        "non-fast-forward",
        "fetch offline",
        "mirrors were left unchanged",
    ] {
        assert!(msg.contains(detail), "{msg}");
    }
    assert_eq!(run_git(repo, &["log", "-1", "--format=%s"]), "peer change");
    run_git(repo, &["config", "--unset", "remote.origin.uploadpack"]);
    if conflict {
        assert!(
            msg.contains("saved locally") && msg.contains("aida db sync --pull --push"),
            "{msg}"
        );
        git_ops::pull_rebase_auto_merge(repo, "origin", "aida-store").unwrap();
        let sha = git_ops::head_sha(repo).unwrap();
        assert!(git_ops::push_exact(repo, "origin", &sha, "aida-store").unwrap());
    } else {
        assert!(
            msg.contains("label was not saved") && msg.contains("Run the same command again"),
            "{msg}"
        );
        assert!(!msg.contains("aida db sync"), "{msg}");
        assert_eq!(NodeAliasMap::load(repo), NodeAliasMap::default());
        assert_eq!(run_git(repo, &["show", "HEAD:README.md"]), "peer change");
        assert!(mutate_cas(repo, "label node test", set).unwrap().changed());
    }
    let alias_ref = format!("aida-store:{NODE_ALIASES_TOML_REL}");
    assert!(run_git(hub.path(), &["show", &alias_ref]).contains("HOME"));
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_conflicting_descendant_recovers_by_sync() {
    bug_2876_failed_refresh(true);
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_replayed_descendant_recovers_by_rerunning() {
    bug_2876_failed_refresh(false);
}

#[cfg(feature = "native")]
fn bug_2876_disable_fetch(repo: &Path) {
    run_git(repo, &["config", "remote.origin.uploadpack", "exit 1"]);
}

#[cfg(feature = "native")]
fn bug_2876_kept_label_recovers_by_sync(rename: bool) {
    use crate::git_ops;
    let (hub, store) = bug_2876_diverged_origin();
    let repo = store.path();
    if rename {
        home().save(repo).unwrap();
        run_git(repo, &["add", NODE_ALIASES_TOML_REL]);
        run_git(repo, &["commit", "-qm", "seed HOME"]);
    }
    set_hook(&BEFORE_ROLLBACK, |peer| {
        crate::db::with_store_write_lock(peer, || {
            let rejected = git_ops::head_sha(peer)?;
            git_ops::pull_rebase_auto_merge(peer, "origin", "aida-store")?;
            assert_ne!(git_ops::head_sha(peer)?, rejected);
            bug_2876_disable_fetch(peer);
            Ok(())
        })
        .unwrap();
    });
    let msg = mutate_cas(repo, "label node test", |map| {
        if rename {
            map.rename("HOME", "FJORD")
        } else {
            map.set("HOME", NODE_A)
        }
    })
    .unwrap_err()
    .to_string();
    assert!(msg.contains("saved locally but not published"), "{msg}");
    assert!(msg.contains("aida db sync --pull --push"), "{msg}");
    assert!(!msg.contains("label was not saved"), "{msg}");

    run_git(repo, &["config", "--unset", "remote.origin.uploadpack"]);
    git_ops::pull_rebase_auto_merge(repo, "origin", "aida-store").unwrap();
    let sha = git_ops::head_sha(repo).unwrap();
    assert!(git_ops::push_exact(repo, "origin", &sha, "aida-store").unwrap());
    let alias_ref = format!("aida-store:{NODE_ALIASES_TOML_REL}");
    let published: NodeAliasMap =
        toml::from_str(&run_git(hub.path(), &["show", &alias_ref])).unwrap();
    let current = if rename { "FJORD" } else { "HOME" };
    assert_eq!(published.current_label(NODE_A), Some(current));
    assert_eq!(published.binding("HOME").unwrap().retired, rename);
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_kept_set_recovers_by_sync() {
    bug_2876_kept_label_recovers_by_sync(false);
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_kept_rename_recovers_by_sync() {
    bug_2876_kept_label_recovers_by_sync(true);
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_kept_label_state_unknown_when_map_is_malformed() {
    let (_hub, store) = bug_2876_diverged_origin();
    set_hook(&AFTER_ROLLBACK, |peer| {
        crate::db::with_store_write_lock(peer, || {
            let path = NodeAliasMap::path(peer);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, "[malformed")?;
            run_git(peer, &["add", NODE_ALIASES_TOML_REL]);
            run_git(peer, &["commit", "-qm", "peer wrote malformed map"]);
            bug_2876_disable_fetch(peer);
            Ok(())
        })
        .unwrap();
    });
    let msg = mutate_cas(store.path(), "label node test", |map| {
        map.set("HOME", NODE_A)
    })
    .unwrap_err()
    .to_string();
    assert!(msg.contains("saved locally is unknown"), "{msg}");
    assert!(msg.contains("aida node alias list"), "{msg}");
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_detached_head_reports_local_refusal() {
    let (_hub, store) = bug_2876_diverged_origin();
    let repo = store.path();
    run_git(repo, &["checkout", "--detach", "HEAD"]);
    // Reattach after branch capture so the write guard permits the commit.
    // The push still has to refuse the captured detached branch.
    set_hook(&BEFORE_WRITE, |peer| {
        run_git(peer, &["checkout", "aida-store"]);
    });
    let msg = mutate_cas(repo, "label node test", |map| map.set("HOME", NODE_A))
        .unwrap_err()
        .to_string();
    for detail in [
        "checkout is detached",
        "committed in this clone",
        "was not pushed",
        "mirrors were left unchanged",
    ] {
        assert!(msg.contains(detail), "{msg}");
    }
    assert!(
        !msg.contains("may already have") && !msg.contains("aida db sync"),
        "{msg}"
    );
    assert_eq!(NodeAliasMap::load(repo), home());
}

#[cfg(feature = "native")]
#[test]
fn bug_2876_dirty_retry_preserves_refusal_and_index() {
    let (_hub, store) = bug_2876_diverged_origin();
    let repo = store.path();
    set_hook(&AFTER_ROLLBACK, |peer| {
        crate::db::with_store_write_lock(peer, || {
            std::fs::write(peer.join("README.md"), "pending peer change")?;
            run_git(peer, &["add", "README.md"]);
            Ok(())
        })
        .unwrap();
    });
    let seed = run_git(repo, &["rev-parse", "HEAD"]);
    let err = mutate_cas(repo, "label node test", |map| map.set("HOME", NODE_A)).unwrap_err();
    assert!(crate::git_ops::is_dirty_store_refusal(&err), "{err:#}");
    let msg = err.to_string();
    let instruction =
        "Review and commit the pending store changes on the host, then retry the command";
    assert!(msg.ends_with(instruction), "{msg}");
    assert!(!msg.contains("Run the same command again"), "{msg}");
    assert!(!msg.contains("aida db sync"), "{msg}");
    assert_eq!(
        run_git(repo, &["show", ":README.md"]),
        "pending peer change"
    );
    assert_eq!(run_git(repo, &["rev-parse", "HEAD"]), seed);
}
