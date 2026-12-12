//! BUG-2826: opening a PR warns when its title names a spec its branch skips.
// trace:BUG-2826 | ai:claude
use super::title_coverage_warning as warning;
use aida_core::{Relationship, RelationshipType, Requirement, RequirementsStore};

const BRANCH: &str = "bug-1-seat";

/// A git root holding a store with BUG-1 and BUG-2.
fn root(edit: impl FnOnce(&mut RequirementsStore)) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    crate::test_git::git_command()
        .args(["init", "-q"])
        .arg(tmp.path())
        .status()
        .unwrap();
    let mut store = RequirementsStore::new();
    for id in ["BUG-1", "BUG-2"] {
        let mut r = Requirement::new(format!("{id} title"), String::new());
        r.spec_id = Some(id.into());
        store.requirements.push(r);
    }
    edit(&mut store);
    aida_core::Storage::new(tmp.path().join("requirements.yaml"))
        .save(&store)
        .unwrap();
    tmp
}

fn assert_names_b(text: Option<String>) {
    let text = text.expect("a warning");
    assert!(text.contains("names BUG-2, which"), "{text}");
    assert!(text.contains("claims BUG-1"), "{text}");
    assert!(text.contains("cannot be recorded"), "{text}");
    assert!(text.contains("branch whose name contains BUG-2"), "{text}");
}

#[test]
fn bug_2826_title_naming_another_spec_warns() {
    let tmp = root(|_| {});
    assert_names_b(warning(tmp.path(), BRANCH, "fix: x (BUG-2)"));
    assert_names_b(warning(tmp.path(), BRANCH, "fix: x (Refs BUG-2)"));
}

#[test]
fn bug_2826_title_with_the_branch_spec_and_another_names_only_the_other() {
    let tmp = root(|_| {});
    let text = warning(tmp.path(), BRANCH, "fix: x (BUG-1 BUG-2)").expect("a warning");
    assert!(text.contains("names BUG-2, which"), "{text}");
    assert!(!text.contains("names BUG-1"), "{text}");
}

#[test]
fn bug_2826_no_warning_when_covered_or_unknown() {
    let tmp = root(|_| {});
    assert_eq!(warning(tmp.path(), BRANCH, "fix: x (BUG-1)"), None);
    assert_eq!(warning(tmp.path(), "seat-feat", "fix: x (BUG-2)"), None);
    assert_eq!(warning(tmp.path(), BRANCH, "fix: x (BUG-404)"), None);
    let bare = tempfile::tempdir().unwrap();
    assert_eq!(warning(bare.path(), BRANCH, "fix: x (BUG-2)"), None);
    let superseding = root(|store| {
        let a = store.requirements[0].id;
        store.requirements[1].relationships.push(Relationship {
            rel_type: RelationshipType::Supersedes,
            target_id: a,
            created_at: None,
            created_by: None,
        });
    });
    assert_eq!(warning(superseding.path(), BRANCH, "fix: x (BUG-2)"), None);
    let leased = root(|_| {});
    let path = crate::lease_path(leased.path(), "c0ffee282600");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            "id = \"c0ffee282600\"\nscope = \"BUG-2\"\nslug = \"bug-2\"\nowner = \"test\"\n\
             worktree_path = {}\nbranch = \"{BRANCH}\"\nstarted_at = \"2026-12-11T00:00:00Z\"\n\
             hostname = \"h\"\n",
            aida_core::toml_quote::toml_string(&leased.path().display().to_string())
        ),
    )
    .unwrap();
    assert_eq!(warning(leased.path(), BRANCH, "fix: x (BUG-2)"), None);
}
