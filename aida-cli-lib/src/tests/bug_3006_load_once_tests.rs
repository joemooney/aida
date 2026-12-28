// BUG-3006 slice 2: `aida human` and `aida queue list` read the store once.
// trace:BUG-3006 | ai:claude
use aida_core::Requirement;

fn req(id: &str, archived: bool, status: &str, answered: Option<Option<usize>>) -> Requirement {
    let mut r = Requirement::new(id.into(), String::new());
    (r.spec_id, r.archived) = (Some(id.into()), archived);
    r.set_status_from_str(status);
    let request = |a| serde_json::json!({"question": "q", "choices": [], "answered": a});
    r.decision_request = answered.map(|a| serde_json::from_value(request(a)).unwrap());
    r
}

fn ids<'a>(reqs: impl IntoIterator<Item = &'a Requirement>) -> Vec<&'a str> {
    reqs.into_iter()
        .filter_map(|r| r.spec_id.as_deref())
        .collect()
}

#[test]
fn bug_3006_decisions_and_review_candidates_from_the_loaded_store() {
    let mut store = aida_core::RequirementsStore::default();
    store.requirements = vec![
        req("BUG-1", false, "Approved", Some(None)),
        req("BUG-2", true, "Approved", Some(None)),
        req("BUG-3", false, "Completed", Some(Some(0))),
        req("BUG-4", false, "Rejected", None),
        req("BUG-5", false, "Done", Some(None)),
    ];
    let (pending, answered) = crate::partition_decision_requests(store.requirements.clone());
    assert_eq!(
        (ids(&pending), ids(&answered)),
        (vec!["BUG-1", "BUG-5"], vec!["BUG-3"])
    );
    assert_eq!(
        ids(crate::human::review_candidates(&store)),
        ["BUG-1", "BUG-5"]
    );
}

// The stale-base lease reader reuses the loaded store: the verdicts of a
// reader that loads its own, and still the same once the files are unreadable,
// so it read none itself. Not a read counter: that would need a child process,
// and the environment ratchet forbids the child marker.
#[cfg(unix)]
#[test]
fn bug_3006_lease_reader_reuses_the_loaded_store() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, store_dir) = (tmp.path(), tmp.path().join(".aida-store"));
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let backend = crate::test_env::home_fixture_backend(&store_dir).unwrap();
    let mut store = aida_core::RequirementsStore::default();
    store.requirements = vec![req("BUG-7", false, "Approved", None)];
    store.requirements[0].agreed_id = Some("BUG-HOME-7".into());
    aida_core::DatabaseBackend::save(&backend, &store).unwrap();
    let rule = crate::ownership::reader::LegacyRule::NonStale;
    let verdicts = |scope: &str, shared: bool| {
        let lease = format!("id='l'\nscope='{scope}'\nslug='s'\nowner='o'\nworktree_path=''\nbranch='b'\nstarted_at='2026-12-25T00:00:00Z'\nhostname='h'");
        let lease: crate::SessionLease = toml::from_str(&lease).unwrap();
        let reader = match shared {
            true => super::lease_reader_for(root, &store_dir, &store),
            false => crate::ownership::reader::LeaseReader::new(root),
        };
        format!("{:?}", reader.pickup_owner(&lease, rule))
    };
    let before: Vec<_> = ["BUG-7", "BUG-HOME-7"].map(|s| verdicts(s, false)).into();
    assert_eq!(before, ["BUG-7", "BUG-HOME-7"].map(|s| verdicts(s, true)));
    use std::os::unix::fs::PermissionsExt;
    let mode =
        |m| std::fs::set_permissions(store_dir.join("objects"), PermissionsExt::from_mode(m));
    mode(0o000).unwrap();
    let unreadable = verdicts("BUG-7", false);
    let after: Vec<_> = ["BUG-7", "BUG-HOME-7"].map(|s| verdicts(s, true)).into();
    mode(0o755).unwrap();
    assert!(unreadable.contains("unreadable"), "{unreadable}");
    assert_eq!(before, after);
}

#[test]
#[cfg(unix)]
fn bug_3006_human_compares_the_store_it_loaded() {
    use aida_core::db::DatabaseBackend;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let open = |name: &str| {
        let path = root.join(name);
        let cache = aida_core::CachedGitBackend::default_cache_path(&path);
        crate::test_env::home_fixture_cached_backend(&path, &cache).unwrap()
    };
    for name in ["own", "other"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
        aida_core::git_ops::init(&root.join(name)).unwrap();
        aida_core::git_ops::configure_user(&root.join(name), "f", "f@localhost").unwrap();
        open(name)
            .add_requirement(Requirement::new(name.into(), "d".into()))
            .unwrap();
    }
    fn point(root: &std::path::Path, config: &str) {
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(root.join(".aida/config.toml"), config).unwrap();
    }
    point(&root, "store_path = \"own\"\n");
    std::os::unix::fs::symlink(root.join("own"), root.join("link")).unwrap();
    let title = |s: &aida_core::RequirementsStore| s.requirements[0].title.clone();
    let (store, sections) = crate::human::human_stores(&root, &open("other")).unwrap();
    let want = ("own".to_string(), Some("other".to_string()));
    assert_eq!((title(&store), sections.as_ref().map(title)), want);
    // The same store through a symlink: the loaded one serves, even when the
    // project names another store after the load.
    crate::human::AFTER_LOAD.set(Some(|root| point(root, "store_path = \"other\"\n")));
    let (store, sections) = crate::human::human_stores(&root, &open("link")).unwrap();
    assert_eq!((title(&store), sections.is_none()), ("own".into(), true));
}
