use super::*;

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
        cover_trailers(root, head, "TASK-0176").expect("the agreed-ID trailer is covered");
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
