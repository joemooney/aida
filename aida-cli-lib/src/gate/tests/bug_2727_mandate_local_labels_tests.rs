use super::*;
use crate::gate::review_carryover::tests::commit;

fn with_fixture(check: impl FnOnce(&Path, &str)) {
    with_unreadable_mandate_config(|root, head| {
        std::fs::remove_dir(crate::test_home::test_home().join(".aida/config.toml")).unwrap();
        check(root, head);
    });
}

fn cover_trailers(root: &Path, head: &str, trailer: &str) -> Result<String, MandateRefusal> {
    crate::with_review_pr_subject(
        crate::ReviewPrSubject {
            head_ref: "feature".into(),
            commit_subjects: vec![format!("change ({trailer})")],
        },
        || {
            crate::gate::mandate_ship::mandate_ship_cover(
                root,
                root,
                root,
                42,
                &[],
                Some("feature"),
                || Some(head.into()),
                false,
                |check| hold_cover(check).map(|mandate| mandate.id.clone()),
                false,
                None,
            )
            .map(|cover| cover.id)
        },
    )
}

#[test]
fn agreed_label_names_its_canonical_object() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    with_fixture(|root, head| {
        cover_trailers(root, head, "task-176").expect("the agreed-ID trailer is covered");
        let refusal = cover_trailers(root, head, "TASK-0176").expect_err("padded label resolved");
        assert!(matches!(refusal, MandateRefusal::SpecsUnresolved(_)));
        let store = root.join(".aida-store");
        let mut old = aida_core::Requirement::new("Former owner".into(), "fixture".into());
        old.spec_id = Some("TASK-1-153".into());
        old.agreed_id = Some("TASK-176".into());
        old.tags.insert("security".into());
        let path = store.join(aida_core::object_store::relative_object_path("TASK-1-153").unwrap());
        std::fs::write(&path, serde_yaml::to_string(&old).unwrap()).unwrap();
        commit(&store, "former label owner");
        std::fs::remove_file(path).unwrap();
        commit(&store, "delete former owner");
        let refusal = cover_trailers(root, head, "TASK-176").expect_err("historical owner ignored");
        assert!(matches!(refusal, MandateRefusal::Excluded { .. }));
        let ledger = read_exclusions(&mandate_dir().unwrap()).unwrap();
        assert!(ledger.contains_key("TASK-1-153") && ledger.contains_key("TASK-176"));
        std::fs::write(store.join("metadata.yaml"), "[").unwrap();
        let sha = commit(&store, "unreadable metadata");
        let message = cover_trailers(root, head, "TASK-405")
            .unwrap_err()
            .message(42);
        assert!(message.contains("store is unreadable") && !message.contains(&sha));
    });
}

#[test]
fn refusal_names_both_missing_trailers_and_local_store_head() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    with_fixture(|root, head| {
        let store_head = aida_core::git_ops::head_sha(&root.join(".aida-store")).unwrap();
        let message = cover_trailers(root, head, "TASK-405, TASK-406")
            .expect_err("missing trailer subjects must refuse")
            .message(42);
        assert!(
            ["TASK-405", "TASK-406", store_head.as_str(), "aida pull"]
                .iter()
                .all(|expected| message.contains(expected)),
            "{message}"
        );
    });
}
